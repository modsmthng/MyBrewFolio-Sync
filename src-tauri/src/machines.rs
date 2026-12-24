// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};

use futures_util::future::join_all;
use serde_json::{json, Value};
use tokio::{
    sync::{Mutex, RwLock},
    task::{AbortHandle, JoinHandle},
};
use uuid::Uuid;

mod account;

#[cfg(feature = "headless")]
pub use account::HeadlessPairingState;

use crate::{
    cloud::{CloudClient, CloudError},
    credentials::CredentialStore,
    engine::{EngineError, SyncAttempt, SyncEngine},
    local::normalize_host,
    store::{AppStore, MachineRecord, StoreError},
};

#[derive(Debug, thiserror::Error)]
pub enum MachineSyncError {
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Engine(#[from] EngineError),
}

/// One account session, with a private queue and scan state for each machine.
/// The original sync.sqlite remains the default machine's database.
pub struct MachineManager {
    root: PathBuf,
    registry: Arc<AppStore>,
    primary: Arc<SyncEngine>,
    cloud: Arc<CloudClient>,
    credentials: Arc<dyn CredentialStore>,
    engines: RwLock<HashMap<String, Arc<SyncEngine>>>,
    run_gates: RwLock<HashMap<String, Arc<Mutex<()>>>>,
    /// Serializes changes to server attachments and their local pending-detach state.
    attachment_gate: Mutex<()>,
    account_gate: RwLock<()>,
    next_machine: AtomicUsize,
    auth_loss_handled: AtomicBool,
    worker_aborts: Mutex<HashMap<String, Vec<AbortHandle>>>,
}

impl MachineManager {
    pub fn open(
        root: &Path,
        registry: Arc<AppStore>,
        credentials: Arc<dyn CredentialStore>,
    ) -> Result<Self, EngineError> {
        let cloud = Arc::new(CloudClient::new(credentials.clone())?);
        Self::open_with_cloud(root, registry, credentials, cloud)
    }

    pub fn open_with_cloud(
        root: &Path,
        registry: Arc<AppStore>,
        credentials: Arc<dyn CredentialStore>,
        cloud: Arc<CloudClient>,
    ) -> Result<Self, EngineError> {
        let primary = Arc::new(SyncEngine::open_with_cloud(
            registry.clone(),
            credentials.clone(),
            cloud.clone(),
        )?);
        let mut engines = HashMap::new();
        let mut run_gates = HashMap::new();
        for machine in registry.machines()? {
            let engine = if machine.legacy_default {
                primary.clone()
            } else {
                Self::open_extra_engine(root, &machine, &registry, &credentials, &cloud)?
            };
            run_gates.insert(machine.id.clone(), Arc::new(Mutex::new(())));
            engines.insert(machine.id, engine);
        }
        Ok(Self {
            root: root.to_path_buf(),
            registry,
            primary,
            cloud,
            credentials,
            engines: RwLock::new(engines),
            run_gates: RwLock::new(run_gates),
            attachment_gate: Mutex::new(()),
            account_gate: RwLock::new(()),
            next_machine: AtomicUsize::new(0),
            auth_loss_handled: AtomicBool::new(false),
            worker_aborts: Mutex::new(HashMap::new()),
        })
    }

    fn open_extra_engine(
        root: &Path,
        machine: &MachineRecord,
        registry: &AppStore,
        credentials: &Arc<dyn CredentialStore>,
        cloud: &Arc<CloudClient>,
    ) -> Result<Arc<SyncEngine>, EngineError> {
        // UUID syntax is enforced before constructing a path from an API ID.
        let id = Uuid::parse_str(&machine.id).map_err(|_| StoreError::InvalidCredentials)?;
        let path = root.join(format!("machine-{id}.sqlite"));
        let store = Arc::new(AppStore::open(&path)?);
        if let Some(installation_id) = registry.setting("installation_id")? {
            store.set_setting("installation_id", &installation_id)?;
        }
        if let Some(device_id) = &machine.device_id {
            store.set_setting("device_id", device_id)?;
            store.set_setting("source_id", &machine.id)?;
        }
        Ok(Arc::new(SyncEngine::open_with_cloud(
            store,
            credentials.clone(),
            cloud.clone(),
        )?))
    }

    pub(crate) fn account_reconcile_pending(&self) -> bool {
        self.registry
            .setting("account_reconcile_pending")
            .ok()
            .flatten()
            .as_deref()
            == Some("1")
    }

    pub(crate) fn remove_extra_machine_files(&self, machine_id: &str) {
        let Ok(id) = Uuid::parse_str(machine_id) else {
            return;
        };
        for suffix in ["", "-wal", "-shm"] {
            let path = self.root.join(format!("machine-{id}.sqlite{suffix}"));
            let _ = std::fs::remove_file(path);
        }
    }

    pub async fn checkpoint_all_wals(&self) {
        let _ = self.registry.checkpoint_wal();
        let engines = self.engines.read().await;
        for engine in self.known_engines(&engines) {
            engine.checkpoint_wal();
        }
    }

    pub fn primary(&self) -> Arc<SyncEngine> {
        self.primary.clone()
    }

    pub fn registry(&self) -> &Arc<AppStore> {
        &self.registry
    }

    /// Hold this while a UI or CLI command uses a machine engine directly.
    /// Release it before calling another manager operation or emitting status.
    pub async fn account_operation(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.account_gate.read().await
    }

    fn installation_id(&self) -> Result<String, StoreError> {
        if let Some(id) = self.registry.setting("installation_id")? {
            return Ok(id);
        }
        let id = Uuid::new_v4().to_string();
        self.registry.set_setting("installation_id", &id)?;
        Ok(id)
    }

    pub fn validate_name(name: &str) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 24 {
            return Err("Machine name must contain 1–24 characters".into());
        }
        Ok(name.to_owned())
    }

    fn local_name_available(&self, name: &str, except_id: Option<&str>) -> Result<(), String> {
        let folded = name.to_lowercase();
        if self
            .registry
            .machines()
            .map_err(|error| error.to_string())?
            .iter()
            .any(|machine| {
                machine.device_id.is_some()
                    && Some(machine.id.as_str()) != except_id
                    && machine.name.to_lowercase() == folded
            })
        {
            return Err("A machine with this name already exists".into());
        }
        Ok(())
    }

    pub async fn list_account_machines(&self) -> Result<Vec<Value>, String> {
        let _account = self.account_gate.read().await;
        let _attachment = self.attachment_gate.lock().await;
        let installation_id = self.installation_id().map_err(|error| error.to_string())?;
        let local = self
            .registry
            .machines()
            .map_err(|error| error.to_string())?;
        let mut remote = self
            .cloud
            .list_machines(&installation_id)
            .await
            .map_err(|error| error.to_string())?;
        for machine in &mut remote {
            if let Some(id) = machine.get("id").and_then(Value::as_str).map(str::to_owned) {
                if let (Some(mut saved), Some(name)) = (
                    local.iter().find(|item| item.id == id).cloned(),
                    machine.get("name").and_then(Value::as_str),
                ) {
                    if saved.name != name {
                        saved.name = name.to_owned();
                        self.registry
                            .save_machine(&saved)
                            .map_err(|error| error.to_string())?;
                    }
                }
                if let Some(object) = machine.as_object_mut() {
                    object.insert("machineId".into(), Value::String(id.clone()));
                    object.insert(
                        "connected".into(),
                        Value::Bool(local.iter().any(|item| item.id == id && item.active)),
                    );
                }
            }
        }
        Ok(remote)
    }

    pub async fn add_machine(&self, name: &str, host: &str) -> Result<String, String> {
        let _account = self.account_gate.read().await;
        self.add_machine_inner(name, host).await
    }

    async fn add_machine_inner(&self, name: &str, host: &str) -> Result<String, String> {
        let _attachment = self.attachment_gate.lock().await;
        let name = Self::validate_name(name)?;
        let host = normalize_host(host).map_err(|error| error.to_string())?;
        let retry = self
            .registry
            .machines()
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|machine| {
                machine.name.to_lowercase() == name.to_lowercase() && machine.device_id.is_none()
            });
        if retry.is_none() {
            self.local_name_available(&name, None)?;
        }
        let id = retry
            .as_ref()
            .map(|machine| machine.id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        self.registry
            .save_machine(&MachineRecord {
                id: id.clone(),
                name: name.clone(),
                device_id: None,
                active: false,
                pending_detach: false,
                legacy_default: false,
            })
            .map_err(|error| error.to_string())?;
        let installation_id = self.installation_id().map_err(|error| error.to_string())?;
        let (device, legacy_default) = self
            .cloud
            .create_machine(&id, &name, &installation_id)
            .await
            .map_err(|error| error.to_string())?;
        if device.source_id != id {
            return Err("MyBrewFolio returned a different machine ID".into());
        }
        self.finish_attach(&id, &name, &host, &device.id, legacy_default)
            .await?;
        Ok(id)
    }

    pub async fn connect_machine(&self, machine_id: &str, host: &str) -> Result<(), String> {
        let _account = self.account_gate.read().await;
        let _attachment = self.attachment_gate.lock().await;
        Uuid::parse_str(machine_id).map_err(|_| "Invalid machine ID")?;
        let host = normalize_host(host).map_err(|error| error.to_string())?;
        let installation_id = self.installation_id().map_err(|error| error.to_string())?;
        let remote = self
            .cloud
            .list_machines(&installation_id)
            .await
            .map_err(|error| error.to_string())?;
        let selected = remote
            .iter()
            .find(|machine| machine.get("id").and_then(Value::as_str) == Some(machine_id))
            .ok_or("Machine is not available in this account")?;
        let name = selected
            .get("name")
            .and_then(Value::as_str)
            .ok_or("Machine is not available in this account")?;
        let device = self
            .cloud
            .attach_machine(machine_id, &installation_id)
            .await
            .map_err(|error| error.to_string())?;
        if device.source_id != machine_id {
            return Err("MyBrewFolio returned a different machine ID".into());
        }
        let legacy = selected.get("legacyDefault").and_then(Value::as_bool) == Some(true);
        self.finish_attach(machine_id, name, &host, &device.id, legacy)
            .await
    }

    async fn finish_attach(
        &self,
        machine_id: &str,
        name: &str,
        host: &str,
        device_id: &str,
        legacy_default: bool,
    ) -> Result<(), String> {
        let engine = if legacy_default {
            self.primary.clone()
        } else if let Some(engine) = self.engines.read().await.get(machine_id).cloned() {
            engine
        } else {
            let record = MachineRecord {
                id: machine_id.to_owned(),
                name: name.to_owned(),
                device_id: Some(device_id.to_owned()),
                active: true,
                pending_detach: false,
                legacy_default: false,
            };
            Self::open_extra_engine(
                &self.root,
                &record,
                &self.registry,
                &self.credentials,
                &self.cloud,
            )
            .map_err(|error| error.to_string())?
        };
        engine
            .set_machine_attachment(machine_id, device_id)
            .await
            .map_err(|error| error.to_string())?;
        engine
            .set_host(host)
            .await
            .map_err(|error| error.to_string())?;
        self.registry
            .save_machine(&MachineRecord {
                id: machine_id.to_owned(),
                name: name.to_owned(),
                device_id: Some(device_id.to_owned()),
                active: true,
                pending_detach: false,
                legacy_default,
            })
            .map_err(|error| error.to_string())?;
        self.engines
            .write()
            .await
            .insert(machine_id.to_owned(), engine);
        self.run_gates
            .write()
            .await
            .entry(machine_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())));
        Ok(())
    }

    pub async fn rename_machine(&self, machine_id: &str, name: &str) -> Result<(), String> {
        let _account = self.account_gate.read().await;
        let _attachment = self.attachment_gate.lock().await;
        let name = Self::validate_name(name)?;
        self.local_name_available(&name, Some(machine_id))?;
        let mut machine = self
            .registry
            .machines()
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|machine| machine.id == machine_id)
            .ok_or("Machine is not connected to this installation")?;
        let installation_id = self.installation_id().map_err(|error| error.to_string())?;
        self.cloud
            .rename_machine(machine_id, &installation_id, &name)
            .await
            .map_err(|error| error.to_string())?;
        machine.name = name;
        self.registry
            .save_machine(&machine)
            .map_err(|error| error.to_string())
    }

    pub async fn remove_machine(self: &Arc<Self>, machine_id: &str) -> Result<(), String> {
        let account = self.account_gate.read().await;
        let attachment = self.attachment_gate.lock().await;
        let mut machine = self
            .registry
            .machines()
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|machine| machine.id == machine_id && machine.active)
            .ok_or("Machine is not connected to this installation")?;
        let engine = self.engine(machine_id).await?;
        let gate = self
            .run_gates
            .read()
            .await
            .get(machine_id)
            .cloned()
            .ok_or("Machine is not available locally")?;
        machine.active = false;
        machine.pending_detach = true;
        self.registry
            .save_machine(&machine)
            .map_err(|error| error.to_string())?;
        // Abort the scheduled worker before waiting for the run gate. It may
        // otherwise be sleeping between retries while holding that gate.
        self.stop_workers(machine_id).await;
        let _run = gate.lock().await;
        let _ = engine.clear_local_account_data().await;
        if !machine.legacy_default {
            self.engines.write().await.remove(machine_id);
            self.run_gates.write().await.remove(machine_id);
            drop(_run);
            drop(engine);
            self.remove_extra_machine_files(machine_id);
        } else {
            drop(_run);
        }
        drop(attachment);
        drop(account);
        // Local removal takes effect immediately. Keep the server request alive
        // after returning so a cancelled timeout cannot detach a later reconnect.
        // The periodic cycle retries failures while the pending flag remains set.
        let manager = self.clone();
        tokio::spawn(async move {
            let _ = manager.flush_pending_detaches().await;
        });
        Ok(())
    }

    pub async fn flush_pending_detaches(&self) -> Result<(), String> {
        let _account = self.account_gate.read().await;
        let _attachment = self.attachment_gate.lock().await;
        let installation_id = self.installation_id().map_err(|error| error.to_string())?;
        for mut machine in self
            .registry
            .machines()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|machine| machine.pending_detach)
        {
            match self
                .cloud
                .detach_machine(&machine.id, &installation_id)
                .await
            {
                Ok(()) | Err(CloudError::Revoked) => {
                    machine.pending_detach = false;
                    machine.device_id = None;
                    self.registry
                        .save_machine(&machine)
                        .map_err(|error| error.to_string())?;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(())
    }

    pub async fn engine(&self, machine_id: &str) -> Result<Arc<SyncEngine>, String> {
        let active = self
            .registry
            .machines()
            .map_err(|error| error.to_string())?
            .iter()
            .any(|machine| machine.id == machine_id && machine.active);
        if !active {
            return Err("Machine is not connected to this installation".into());
        }
        self.engines
            .read()
            .await
            .get(machine_id)
            .cloned()
            .ok_or("Machine is not available locally".into())
    }

    pub async fn active_engines(&self) -> Vec<(String, Arc<SyncEngine>)> {
        if self.account_reconcile_pending() {
            return Vec::new();
        }
        let mut result = Vec::new();
        if let Ok(records) = self.registry.machines() {
            let engines = self.engines.read().await;
            for machine in records.into_iter().filter(|machine| machine.active) {
                if let Some(engine) = engines.get(&machine.id) {
                    result.push((machine.id, engine.clone()));
                }
            }
        }
        result
    }

    pub async fn register_worker<T>(&self, machine_id: &str, handle: &JoinHandle<T>) -> bool {
        let _account = self.account_gate.read().await;
        let mut workers = self.worker_aborts.lock().await;
        let active = !self.account_reconcile_pending()
            && self
                .registry
                .machines()
                .map(|records| {
                    records
                        .iter()
                        .any(|machine| machine.id == machine_id && machine.active)
                })
                .unwrap_or(false);
        if !active {
            handle.abort();
            return false;
        }
        workers
            .entry(machine_id.to_owned())
            .or_default()
            .push(handle.abort_handle());
        true
    }

    pub async fn stop_workers(&self, machine_id: &str) {
        if let Some(handles) = self.worker_aborts.lock().await.remove(machine_id) {
            for handle in handles {
                handle.abort();
            }
        }
    }

    pub async fn selected_engine(
        &self,
        machine_id: Option<&str>,
    ) -> Result<Arc<SyncEngine>, String> {
        if let Some(machine_id) = machine_id {
            return self.engine(machine_id).await;
        }
        let active: Vec<_> = self
            .registry
            .machines()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|machine| machine.active)
            .collect();
        if active.len() > 1 {
            return Err("Select a machine first".into());
        }
        if let Some(machine) = active.first() {
            return self.engine(&machine.id).await;
        }
        if self
            .credentials
            .tokens()
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Err("Connect a machine to this installation first".into());
        }
        // Before account authorization, Setup can still save the first LAN
        // address in the original store for a brand-new account.
        Ok(self.primary.clone())
    }

    async fn collect_active_machine_statuses(&self, tokens_present: bool) -> (Vec<Value>, bool) {
        let mut machines = Vec::new();
        let mut primary_active = false;
        let Ok(records) = self.registry.machines() else {
            return (machines, primary_active);
        };
        for machine in records.into_iter().filter(|machine| machine.active) {
            primary_active |= machine.legacy_default;
            let Some(engine) = self.engines.read().await.get(&machine.id).cloned() else {
                continue;
            };
            let mut value =
                serde_json::to_value(engine.status().await).unwrap_or_else(|_| json!({}));
            if let Some(object) = value.as_object_mut() {
                object.insert("machineId".into(), Value::String(machine.id));
                object.insert("name".into(), Value::String(machine.name));
                if !tokens_present {
                    object.insert("connected".into(), Value::Bool(false));
                }
            }
            machines.push(value);
        }
        (machines, primary_active)
    }

    fn apply_connection_status(
        &self,
        object: &mut serde_json::Map<String, Value>,
        tokens_present: bool,
        primary_active: bool,
    ) {
        if tokens_present {
            object.insert("connected".into(), Value::Bool(true));
            if !primary_active {
                object.insert("lastError".into(), Value::Null);
                object.insert("lastErrorCode".into(), Value::Null);
            }
            return;
        }
        object.insert("connected".into(), Value::Bool(false));
        if let Ok(Some(code)) = self.registry.setting("reconnect_required_reason") {
            object.insert("lastErrorCode".into(), Value::String(code.clone()));
            let message = if code == "SYNC_DEVICE_REVOKED" {
                "This Sync installation is no longer authorized"
            } else {
                "Your MyBrewFolio connection needs to be renewed"
            };
            object.insert("lastError".into(), Value::String(message.into()));
        }
    }

    pub async fn status_json(&self) -> Value {
        let mut status =
            serde_json::to_value(self.primary.status().await).unwrap_or_else(|_| json!({}));
        let reconcile_pending = self.account_reconcile_pending();
        let tokens_present =
            !reconcile_pending && self.credentials.tokens().ok().flatten().is_some();
        let (machines, primary_active) = if reconcile_pending {
            (Vec::new(), false)
        } else {
            self.collect_active_machine_statuses(tokens_present).await
        };
        if let Some(object) = status.as_object_mut() {
            object.insert("machines".into(), Value::Array(machines));
            self.apply_connection_status(object, tokens_present, primary_active);
        }
        status
    }

    pub async fn reconcile_auth_loss(&self) -> Result<(), String> {
        let _account = self.account_gate.write().await;
        if self
            .credentials
            .tokens()
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Ok(());
        }
        let mut reason = None;
        for (_, engine) in self.active_engines().await {
            let code = engine.status().await.last_error_code;
            if matches!(
                code.as_deref(),
                Some("SYNC_REAUTH_REQUIRED" | "SYNC_DEVICE_REVOKED")
            ) {
                reason = code;
                break;
            }
        }
        let Some(reason) = reason else {
            return Ok(());
        };
        if self.auth_loss_handled.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.stop_all_workers().await;
        self.primary.clear_pending_oauth().await;
        let _ = self.registry.remove_setting("account_reconcile_pending");
        let engines = {
            let map = self.engines.read().await;
            self.known_engines(&map)
        };
        for engine in engines {
            engine
                .clear_local_account_data()
                .await
                .map_err(|error| error.to_string())?;
        }
        self.registry
            .set_setting("reconnect_required_reason", &reason)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub async fn sync_machine_detailed(&self, machine_id: &str) -> Result<(), MachineSyncError> {
        let mut deferred_device_id = None;
        loop {
            let recheck_at = {
                let _account = self.account_gate.read().await;
                let gate = self
                    .run_gates
                    .read()
                    .await
                    .get(machine_id)
                    .cloned()
                    .ok_or_else(|| {
                        MachineSyncError::Unavailable("Machine is not available locally".into())
                    })?;
                let _run = gate.lock().await;
                let engine = self
                    .engine(machine_id)
                    .await
                    .map_err(MachineSyncError::Unavailable)?;
                if let Some(device_id) = &deferred_device_id {
                    if device_id != &engine.device_id()? {
                        return Err(MachineSyncError::Unavailable(
                            "The machine connection changed while Sync was waiting".into(),
                        ));
                    }
                }
                match engine
                    .sync_until_deferred(deferred_device_id.is_some())
                    .await?
                {
                    SyncAttempt::Complete => return Ok(()),
                    SyncAttempt::WaitingForBrew(recheck_at) => {
                        deferred_device_id = Some(engine.device_id()?);
                        recheck_at
                    }
                }
            };
            // Account changes and machine removal can proceed while a brew is active.
            tokio::time::sleep_until(recheck_at).await;
        }
    }

    pub async fn sync_machine(&self, machine_id: &str) -> Result<(), String> {
        self.sync_machine_detailed(machine_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn sync_selected(&self, machine_id: Option<&str>) -> Result<(), String> {
        if let Some(machine_id) = machine_id {
            return self.sync_machine(machine_id).await;
        }
        let active: Vec<_> = self
            .registry
            .machines()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|machine| machine.active)
            .collect();
        match active.as_slice() {
            [machine] => self.sync_machine(&machine.id).await,
            [] => Err("Connect a machine first".into()),
            _ => Err("Select a machine first".into()),
        }
    }

    pub async fn sync_all(&self) -> Vec<(String, Result<(), String>)> {
        if self.account_reconcile_pending() {
            return Vec::new();
        }
        let mut records: Vec<_> = self
            .registry
            .machines()
            .unwrap_or_default()
            .into_iter()
            .filter(|machine| machine.active)
            .collect();
        if records.is_empty() {
            return Vec::new();
        }
        let offset = self.next_machine.fetch_add(1, Ordering::Relaxed) % records.len();
        records.rotate_left(offset);
        join_all(records.iter().map(|machine| async move {
            (machine.id.clone(), self.sync_machine(&machine.id).await)
        }))
        .await
    }

    pub async fn sync_all_checked(&self) -> Result<(), String> {
        let outcomes = self.sync_all().await;
        if outcomes.is_empty() {
            return Err("Connect a machine first".into());
        }
        let failures: Vec<_> = outcomes
            .into_iter()
            .filter_map(|(id, result)| result.err().map(|error| format!("{id}: {error}")))
            .collect();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "One or more machines could not synchronize: {}",
                failures.join("; ")
            ))
        }
    }

    pub async fn disconnect_all(&self) -> Result<Value, String> {
        let _account = self.account_gate.write().await;
        self.stop_all_workers().await;
        let records = self
            .registry
            .machines()
            .map_err(|error| error.to_string())?;
        let installation_id = self.installation_id().map_err(|error| error.to_string())?;
        let mut all_server_revoked = true;
        for machine in records.iter().filter(|machine| !machine.legacy_default) {
            if let Some(engine) = self.engines.read().await.get(&machine.id).cloned() {
                engine
                    .clear_local_account_data()
                    .await
                    .map_err(|error| error.to_string())?;
            }
            if machine.device_id.is_some()
                && self
                    .cloud
                    .detach_machine(&machine.id, &installation_id)
                    .await
                    .is_err()
            {
                all_server_revoked = false;
            }
        }
        let mut result = self
            .primary
            .disconnect()
            .await
            .map_err(|error| error.to_string())?;
        if let Some(object) = result.as_object_mut() {
            let previous = object
                .get("serverRevoked")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            object.insert(
                "serverRevoked".into(),
                Value::Bool(previous && all_server_revoked),
            );
        }
        self.registry
            .clear_machines()
            .map_err(|error| error.to_string())?;
        let _ = self.registry.remove_setting("account_reconcile_pending");
        self.primary.clear_pending_oauth().await;
        self.engines.write().await.clear();
        self.run_gates.write().await.clear();
        for machine in records.iter().filter(|machine| !machine.legacy_default) {
            self.remove_extra_machine_files(&machine.id);
        }
        self.auth_loss_handled.store(false, Ordering::SeqCst);
        Ok(result)
    }
}

#[cfg(test)]
#[path = "machines_tests.rs"]
mod tests;
