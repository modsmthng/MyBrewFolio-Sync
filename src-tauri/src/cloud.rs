// SPDX-License-Identifier: GPL-3.0-or-later

use std::{sync::Arc, time::Duration};

use reqwest::{redirect::Policy, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::Mutex;
use url::Url;

mod auth;
mod installation_approval;

pub(crate) use auth::DesktopOAuthCallback;

use crate::{
    credentials::CredentialStore,
    model::{DeviceRegistration, SyncObject, SyncProgress},
};

#[derive(Debug, Error)]
pub enum CloudError {
    #[error("MyBrewFolio Sync OAuth is not configured in this build")]
    NotConfigured,
    #[error("The MyBrewFolio connection could not be completed")]
    OAuth,
    #[error("The device authorization was rejected or has expired. Run auth begin again.")]
    DeviceAuthorizationRejected,
    #[error("The device authorization completed, but the OAuth code exchange failed. Run auth begin again.")]
    DeviceAuthorizationExchangeFailed,
    #[error("This Sync installation is no longer authorized")]
    Revoked,
    #[error("This Sync installation was disconnected. A new installation must be registered.")]
    InstallationRotated,
    #[error("Approve this Sync installation in your MyBrewFolio browser session")]
    InstallationApprovalRequired,
    #[error("Your MyBrewFolio connection needs to be renewed")]
    ReauthRequired,
    #[error("MyBrewFolio could not verify this Sync installation")]
    AuthenticationRejected,
    #[error("MyBrewFolio could not be reached. Sync will retry automatically when the connection is available.")]
    Unreachable,
    #[error("MyBrewFolio rejected the synchronized data")]
    Rejected,
}

#[derive(Clone)]
pub struct CloudConfig {
    pub api_url: String,
    pub client_id: String,
    pub authorize_url: String,
    pub token_url: String,
    pub redirect_uri: String,
    pub device_redirect_uri: String,
}

impl CloudConfig {
    pub fn bundled() -> Self {
        Self {
            api_url: option_env!("MYBREWFOLIO_SYNC_API_URL")
                .unwrap_or("https://mybrewfolio.com")
                .trim_end_matches('/')
                .to_string(),
            client_id: option_env!("MYBREWFOLIO_SYNC_OAUTH_CLIENT_ID")
                .unwrap_or("")
                .to_string(),
            authorize_url: option_env!("MYBREWFOLIO_SYNC_AUTHORIZE_URL")
                .unwrap_or("https://clerk.mybrewfolio.com/oauth/authorize")
                .to_string(),
            token_url: option_env!("MYBREWFOLIO_SYNC_TOKEN_URL")
                .unwrap_or("https://clerk.mybrewfolio.com/oauth/token")
                .to_string(),
            redirect_uri: option_env!("MYBREWFOLIO_SYNC_REDIRECT_URI")
                .unwrap_or("mybrewfolio-sync://oauth/callback")
                .to_string(),
            device_redirect_uri: option_env!("MYBREWFOLIO_SYNC_DEVICE_CALLBACK_URL")
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "{}/v1/sync/device-auth/callback",
                        option_env!("MYBREWFOLIO_SYNC_API_URL")
                            .unwrap_or("https://mybrewfolio.com")
                            .trim_end_matches('/')
                    )
                }),
        }
    }
}

const CLOUD_JSON_BODY_LIMIT: usize = 8 * 1024 * 1024;
const CLOUD_ERROR_BODY_LIMIT: usize = 4 * 1024;

pub(crate) fn validate_path_segment<'a>(value: &'a str) -> Result<&'a str, CloudError> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(CloudError::Rejected);
    }
    Ok(value)
}

pub(super) async fn read_bounded_bytes(
    mut response: Response,
    limit: usize,
) -> Result<Vec<u8>, CloudError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| CloudError::Unreachable)?
    {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(CloudError::Rejected);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) async fn read_bounded_json<T: serde::de::DeserializeOwned>(
    response: Response,
    error: CloudError,
) -> Result<T, CloudError> {
    let Ok(bytes) = read_bounded_bytes(response, CLOUD_JSON_BODY_LIMIT).await else {
        return Err(error);
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(value),
        Err(_) => Err(error),
    }
}

/// Every non-2xx response collapses into a deliberately vague user-facing
/// error. Record the HTTP status and a bounded server detail on stderr for
/// diagnostics; only failure bodies are logged, and they are truncated.
async fn log_http_failure(context: &str, response: Response) {
    let status = response.status();
    let bytes = read_bounded_bytes(response, CLOUD_ERROR_BODY_LIMIT)
        .await
        .unwrap_or_default();
    let detail: String = String::from_utf8_lossy(&bytes)
        .trim()
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(200)
        .collect();
    eprintln!("{context}: HTTP {status} {detail}");
}

fn companion_capabilities() -> Value {
    json!({
        "machineMaintenance": 1,
        "profileStoreBridge": 3,
        "profileStoreImages": 1,
        "canonicalNotesHash": 1,
        "twoWayNotesProtocol": 2,
        "syncControl": 1,
        "syncSchedule": 1,
        "initialNotesActivation": 1,
        "separateInitialSync": 1,
        "syncRuntime": if cfg!(feature = "headless-web") { "home_assistant" }
            else if cfg!(feature = "headless") { "headless" } else { "desktop" },
        "syncProgress": 1,
        "multiMachine": 1,
    })
}

#[derive(Clone, Serialize, Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub struct PendingOAuth {
    pub verifier: String,
    pub state: String,
    #[serde(default)]
    pub created_at: Option<i64>,
}

#[derive(Clone, Serialize, Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub struct PendingDeviceAuthorization {
    pub oauth: PendingOAuth,
    pub request_id: String,
    pub poll_token: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAuthorizationInfo {
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceAuthorizationStart {
    request_id: String,
    user_code: String,
    verification_uri: String,
    poll_token: String,
    expires_in: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceAuthorizationPoll {
    status: String,
    authorization_code: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

pub struct CloudClient {
    pub config: CloudConfig,
    http: reqwest::Client,
    credentials: Arc<dyn CredentialStore>,
    refresh_lock: Mutex<()>,
    installation_approval: Mutex<Option<installation_approval::InstallationApproval>>,
    // Every engine belonging to one installation shares this client. Keep the
    // limit here so control actions and direct UI syncs count too.
    full_sync_slots: tokio::sync::Semaphore,
}

impl CloudClient {
    pub fn new(credentials: Arc<dyn CredentialStore>) -> Result<Self, CloudError> {
        let http = reqwest::Client::builder()
            .https_only(!cfg!(any(test, debug_assertions)))
            .redirect(Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| CloudError::Unreachable)?;
        Ok(Self {
            config: CloudConfig::bundled(),
            http,
            credentials,
            refresh_lock: Mutex::new(()),
            installation_approval: Mutex::new(None),
            full_sync_slots: tokio::sync::Semaphore::new(2),
        })
    }

    pub(crate) async fn full_sync_slot(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.full_sync_slots
            .acquire()
            .await
            .expect("sync slots stay open")
    }

    pub async fn register_device(
        &self,
        installation_id: &str,
        name: &str,
        platform: &str,
        app_version: &str,
    ) -> Result<DeviceRegistration, CloudError> {
        let response = self
            .send_installation_registration(
                installation_id,
                "/v1/sync/devices",
                json!({
                    "installationId": installation_id,
                    "name": name,
                    "platform": platform,
                    "appVersion": app_version,
                    "capabilities": companion_capabilities()
                }),
            )
            .await?;
        let body: Value = read_bounded_json(response, CloudError::Rejected).await?;
        let device = body.get("device").ok_or(CloudError::Rejected)?;
        Ok(DeviceRegistration {
            id: device
                .get("id")
                .and_then(Value::as_str)
                .ok_or(CloudError::Rejected)?
                .to_string(),
            source_id: device
                .get("sourceId")
                .or_else(|| device.get("source_id"))
                .and_then(Value::as_str)
                .ok_or(CloudError::Rejected)?
                .to_string(),
        })
    }

    pub async fn register_installation(&self, installation_id: &str) -> Result<(), CloudError> {
        self.send_installation_registration(
            installation_id,
            "/v1/sync/installations",
            json!({
                "installationId": installation_id,
                "name": crate::engine::installation_name(),
                "platform": crate::engine::platform(),
                "appVersion": env!("CARGO_PKG_VERSION"),
                "capabilities": companion_capabilities(),
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn list_machines(&self, installation_id: &str) -> Result<Vec<Value>, CloudError> {
        let mut url = Url::parse(&format!("{}/v1/sync/machines", self.config.api_url))
            .map_err(|_| CloudError::NotConfigured)?;
        url.query_pairs_mut()
            .append_pair("installationId", installation_id);
        let path_and_query = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        };
        let request = self
            .authorized(reqwest::Method::GET, &path_and_query)
            .await?;
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            log_http_failure("machine list", response).await;
            return Err(CloudError::Rejected);
        }
        let body: Value = read_bounded_json(response, CloudError::Rejected).await?;
        body.get("machines")
            .and_then(Value::as_array)
            .cloned()
            .ok_or(CloudError::Rejected)
    }

    pub async fn create_machine(
        &self,
        machine_id: &str,
        machine_name: &str,
        installation_id: &str,
    ) -> Result<(DeviceRegistration, bool), CloudError> {
        let request = self
            .authorized(reqwest::Method::POST, "/v1/sync/machines")
            .await?
            .json(&json!({
                "machineId": machine_id,
                "machineName": machine_name,
                "installationId": installation_id,
                "name": crate::engine::installation_name(),
                "platform": crate::engine::platform(),
                "appVersion": env!("CARGO_PKG_VERSION"),
                "capabilities": companion_capabilities(),
            }));
        let (device, body) = self
            .machine_device_response("create machine", request)
            .await?;
        let legacy_default = body
            .pointer("/machine/legacyDefault")
            .and_then(Value::as_bool)
            .ok_or(CloudError::Rejected)?;
        Ok((device, legacy_default))
    }

    pub async fn attach_machine(
        &self,
        machine_id: &str,
        installation_id: &str,
    ) -> Result<DeviceRegistration, CloudError> {
        let machine_id = validate_path_segment(machine_id)?;
        let request = self
            .authorized(
                reqwest::Method::POST,
                &format!("/v1/sync/machines/{machine_id}/attach"),
            )
            .await?
            .json(&json!({
                "installationId": installation_id,
                "name": crate::engine::installation_name(),
                "platform": crate::engine::platform(),
                "appVersion": env!("CARGO_PKG_VERSION"),
                "capabilities": companion_capabilities(),
            }));
        self.machine_device_response("attach machine", request)
            .await
            .map(|(device, _)| device)
    }

    async fn machine_device_response(
        &self,
        context: &str,
        request: RequestBuilder,
    ) -> Result<(DeviceRegistration, Value), CloudError> {
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            log_http_failure(context, response).await;
            return Err(CloudError::Rejected);
        }
        let body: Value = read_bounded_json(response, CloudError::Rejected).await?;
        let device = body.get("device").ok_or(CloudError::Rejected)?;
        let registration = DeviceRegistration {
            id: device
                .get("id")
                .and_then(Value::as_str)
                .ok_or(CloudError::Rejected)?
                .to_string(),
            source_id: device
                .get("sourceId")
                .and_then(Value::as_str)
                .ok_or(CloudError::Rejected)?
                .to_string(),
        };
        Ok((registration, body))
    }

    pub async fn rename_machine(
        &self,
        machine_id: &str,
        installation_id: &str,
        name: &str,
    ) -> Result<(), CloudError> {
        let machine_id = validate_path_segment(machine_id)?;
        let request = self
            .authorized(
                reqwest::Method::PATCH,
                &format!("/v1/sync/machines/{machine_id}"),
            )
            .await?
            .json(&json!({"installationId": installation_id, "name": name}));
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            log_http_failure("rename machine", response).await;
            return Err(CloudError::Rejected);
        }
        Ok(())
    }

    pub async fn detach_machine(
        &self,
        machine_id: &str,
        installation_id: &str,
    ) -> Result<(), CloudError> {
        let machine_id = validate_path_segment(machine_id)?;
        let installation_id = validate_path_segment(installation_id)?;
        let request = self
            .authorized(
                reqwest::Method::DELETE,
                &format!("/v1/sync/machines/{machine_id}/attachments/{installation_id}"),
            )
            .await?;
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            log_http_failure("detach machine", response).await;
            return Err(CloudError::Rejected);
        }
        Ok(())
    }

    pub async fn state(&self, device_id: &str) -> Result<Value, CloudError> {
        let request = self
            .authorized(reqwest::Method::GET, "/v1/sync/state")
            .await?
            .header("X-MyBrewFolio-Sync-Device", device_id);
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            return Err(CloudError::Rejected);
        }
        read_bounded_json(response, CloudError::Rejected).await
    }

    pub async fn batch(&self, device_id: &str, items: &[SyncObject]) -> Result<Value, CloudError> {
        let request = self
            .authorized(reqwest::Method::POST, "/v1/sync/batches")
            .await?
            .header("X-MyBrewFolio-Sync-Device", device_id)
            .json(&json!({ "items": items }));
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            log_http_failure("sync batch", response).await;
            return Err(CloudError::Rejected);
        }
        read_bounded_json(response, CloudError::Rejected).await
    }

    async fn device_json(
        &self,
        method: reqwest::Method,
        path: &str,
        device_id: &str,
        body: Value,
    ) -> Result<Value, CloudError> {
        let request = self
            .authorized(method, path)
            .await?
            .header("X-MyBrewFolio-Sync-Device", device_id)
            .json(&body);
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            return Err(CloudError::Rejected);
        }
        read_bounded_json(response, CloudError::Rejected).await
    }

    async fn device_get_json(&self, path: &str, device_id: &str) -> Result<Value, CloudError> {
        let request = self
            .authorized(reqwest::Method::GET, path)
            .await?
            .header("X-MyBrewFolio-Sync-Device", device_id);
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            return Err(CloudError::Rejected);
        }
        read_bounded_json(response, CloudError::Rejected).await
    }

    async fn device_empty(
        &self,
        method: reqwest::Method,
        path: &str,
        device_id: &str,
    ) -> Result<(), CloudError> {
        let request = self
            .authorized(method, path)
            .await?
            .header("X-MyBrewFolio-Sync-Device", device_id);
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            return Err(CloudError::Rejected);
        }
        Ok(())
    }

    pub async fn request_two_way_notes(&self, device_id: &str) -> Result<Value, CloudError> {
        self.device_json(
            reqwest::Method::POST,
            "/v1/sync/notes/two-way/request",
            device_id,
            json!({}),
        )
        .await
    }

    pub async fn disable_two_way_notes(&self, device_id: &str) -> Result<(), CloudError> {
        self.device_empty(reqwest::Method::DELETE, "/v1/sync/notes/two-way", device_id)
            .await
    }

    pub async fn create_notes_activation_from_import(
        &self,
        device_id: &str,
    ) -> Result<Value, CloudError> {
        self.device_json(
            reqwest::Method::POST,
            "/v1/sync/notes/activation-from-import",
            device_id,
            json!({}),
        )
        .await
    }

    pub async fn begin_notes_backup(
        &self,
        device_id: &str,
        slot: &str,
    ) -> Result<Value, CloudError> {
        self.device_json(
            reqwest::Method::POST,
            "/v1/sync/notes/backups",
            device_id,
            json!({ "slot": slot }),
        )
        .await
    }

    pub async fn add_notes_backup_items(
        &self,
        device_id: &str,
        backup_id: &str,
        items: &[Value],
    ) -> Result<Value, CloudError> {
        let backup_id = validate_path_segment(backup_id)?;
        self.device_json(
            reqwest::Method::POST,
            &format!("/v1/sync/notes/backups/{backup_id}/items"),
            device_id,
            json!({ "items": items }),
        )
        .await
    }

    pub async fn finalize_notes_backup(
        &self,
        device_id: &str,
        backup_id: &str,
        inventory_hash: &str,
    ) -> Result<Value, CloudError> {
        let backup_id = validate_path_segment(backup_id)?;
        self.device_json(
            reqwest::Method::POST,
            &format!("/v1/sync/notes/backups/{backup_id}/finalize"),
            device_id,
            json!({ "inventoryHash": inventory_hash }),
        )
        .await
    }

    pub async fn notes_activation_preview(
        &self,
        device_id: &str,
        backup_id: &str,
    ) -> Result<Value, CloudError> {
        let backup_id = validate_path_segment(backup_id)?;
        self.device_get_json(
            &format!("/v1/sync/notes/activation-preview/{backup_id}"),
            device_id,
        )
        .await
    }

    pub async fn activate_two_way_notes(
        &self,
        device_id: &str,
        backup_id: &str,
        decisions: Value,
    ) -> Result<Value, CloudError> {
        self.device_json(
            reqwest::Method::POST,
            "/v1/sync/notes/two-way/activate",
            device_id,
            json!({ "backupId": backup_id, "decisions": decisions }),
        )
        .await
    }

    pub async fn claim_outbound_notes(&self, device_id: &str) -> Result<Value, CloudError> {
        self.device_json(
            reqwest::Method::POST,
            "/v1/sync/notes/outbound/claim",
            device_id,
            json!({}),
        )
        .await
    }

    pub async fn complete_outbound_note(
        &self,
        device_id: &str,
        operation_id: &str,
        result: Value,
    ) -> Result<Value, CloudError> {
        let operation_id = validate_path_segment(operation_id)?;
        self.device_json(
            reqwest::Method::POST,
            &format!("/v1/sync/notes/outbound/{operation_id}/result"),
            device_id,
            result,
        )
        .await
    }

    pub async fn notes_backup_items(
        &self,
        device_id: &str,
        backup_id: &str,
    ) -> Result<Value, CloudError> {
        let backup_id = validate_path_segment(backup_id)?;
        self.device_get_json(
            &format!("/v1/sync/notes/backups/{backup_id}/items"),
            device_id,
        )
        .await
    }

    pub async fn apply_notes_restore_results(
        &self,
        device_id: &str,
        backup_id: &str,
        items: Value,
    ) -> Result<Value, CloudError> {
        let backup_id = validate_path_segment(backup_id)?;
        self.device_json(
            reqwest::Method::POST,
            &format!("/v1/sync/notes/backups/{backup_id}/restore-results"),
            device_id,
            json!({ "items": items }),
        )
        .await
    }

    pub async fn save_settings(
        &self,
        device_id: &str,
        duplicate_policy: &str,
    ) -> Result<Value, CloudError> {
        self.device_json(
            reqwest::Method::PUT,
            "/v1/sync/settings",
            device_id,
            json!({ "duplicatePolicy": duplicate_policy }),
        )
        .await
    }

    pub async fn resync_preview(
        &self,
        device_id: &str,
        inventory: Value,
    ) -> Result<Value, CloudError> {
        self.device_json(
            reqwest::Method::POST,
            "/v1/sync/resync/preview",
            device_id,
            json!({ "items": inventory }),
        )
        .await
    }

    pub async fn resync_apply(
        &self,
        device_id: &str,
        decisions: Value,
    ) -> Result<Value, CloudError> {
        self.device_json(
            reqwest::Method::POST,
            "/v1/sync/resync/apply",
            device_id,
            decisions,
        )
        .await
    }

    pub async fn report_maintenance(
        &self,
        device_id: &str,
        snapshot: Value,
    ) -> Result<(), CloudError> {
        self.device_json(
            reqwest::Method::PUT,
            "/v1/sync/maintenance",
            device_id,
            snapshot,
        )
        .await?;
        Ok(())
    }

    pub async fn heartbeat(
        &self,
        device_id: &str,
        machine_reachable: bool,
        last_sync_at: Option<&str>,
        error: Option<&str>,
        sync_progress: Option<&SyncProgress>,
    ) -> Result<(), CloudError> {
        let request = self
            .authorized(reqwest::Method::POST, "/v1/sync/heartbeat")
            .await?
            .header("X-MyBrewFolio-Sync-Device", device_id)
            .json(&json!({
                "appVersion": env!("CARGO_PKG_VERSION"), "machineReachable": machine_reachable,
                "lastSyncAt": last_sync_at, "lastErrorCode": error,
                "syncProgress": sync_progress,
                "capabilities": companion_capabilities()
            }));
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            return Err(CloudError::Rejected);
        }
        Ok(())
    }

    pub async fn claim_profile_store_operations(
        &self,
        device_id: &str,
        wait_seconds: u8,
    ) -> Result<Value, CloudError> {
        self.device_json(
            reqwest::Method::POST,
            "/v1/sync/profile-store/operations/claim",
            device_id,
            json!({ "waitSeconds": wait_seconds.min(25) }),
        )
        .await
    }

    pub async fn complete_profile_store_operation(
        &self,
        device_id: &str,
        operation_id: &str,
        result: Value,
    ) -> Result<Value, CloudError> {
        let response = self
            .profile_store_response(device_id, operation_id, "complete", result)
            .await?;
        if response.status() == StatusCode::CONFLICT {
            let body: Value = read_bounded_json(response, CloudError::Rejected).await?;
            let replaced = body.pointer("/details/code").and_then(Value::as_str)
                == Some("PROFILE_STORE_LEASE_REPLACED");
            return Ok(json!({"leaseReplaced": replaced}));
        }
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(json!({"discarded": true}));
        }
        if !response.status().is_success() {
            return Err(CloudError::Rejected);
        }
        read_bounded_json(response, CloudError::Rejected).await
    }

    pub(crate) async fn renew_profile_store_installation(
        &self,
        device_id: &str,
        operation_id: &str,
        lease_token: &str,
    ) -> Result<bool, CloudError> {
        let response = self
            .profile_store_response(
                device_id,
                operation_id,
                "renew",
                json!({"leaseToken": lease_token}),
            )
            .await?;
        match response.status() {
            StatusCode::NO_CONTENT => Ok(true),
            StatusCode::NOT_FOUND | StatusCode::CONFLICT => Ok(false),
            status if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS => {
                Err(CloudError::Unreachable)
            }
            _ => Err(CloudError::Rejected),
        }
    }

    async fn profile_store_response(
        &self,
        device_id: &str,
        operation_id: &str,
        action: &str,
        body: Value,
    ) -> Result<Response, CloudError> {
        let operation_id = validate_path_segment(operation_id)?;
        let action = validate_path_segment(action)?;
        let request = self
            .authorized(
                reqwest::Method::POST,
                &format!("/v1/sync/profile-store/operations/{operation_id}/{action}"),
            )
            .await?
            .header("X-MyBrewFolio-Sync-Device", device_id)
            .json(&body);
        self.send_authorized(request).await
    }

    pub async fn control_request(
        &self,
        device_id: &str,
        path: &str,
        body: Value,
    ) -> Result<Value, CloudError> {
        if path.is_empty()
            || path
                .split('/')
                .any(|segment| validate_path_segment(segment).is_err())
        {
            return Err(CloudError::Rejected);
        }
        let request = self
            .authorized(reqwest::Method::POST, &format!("/v1/sync/control/{path}"))
            .await?
            .header("X-MyBrewFolio-Sync-Device", device_id)
            .json(&body);
        let response = self.send_authorized(request).await?;
        // A dismissed or expired operation no longer needs a saved acknowledgement.
        if path.ends_with("/complete")
            && matches!(
                response.status(),
                StatusCode::NOT_FOUND | StatusCode::CONFLICT
            )
        {
            return Ok(json!({"discarded":true}));
        }
        if !response.status().is_success() {
            return Err(CloudError::Rejected);
        }
        read_bounded_json(response, CloudError::Rejected).await
    }

    pub async fn revoke(&self, device_id: &str) -> Result<(), CloudError> {
        let device_id = validate_path_segment(device_id)?;
        let request = self
            .authorized(
                reqwest::Method::DELETE,
                &format!("/v1/sync/devices/{device_id}"),
            )
            .await?
            .header("X-MyBrewFolio-Sync-Device", device_id);
        match self.send_authorized(request).await {
            Ok(response) if response.status().is_success() => Ok(()),
            Err(CloudError::Revoked) => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(CloudError::Rejected),
        }
    }
}

#[cfg(test)]
mod tests;
