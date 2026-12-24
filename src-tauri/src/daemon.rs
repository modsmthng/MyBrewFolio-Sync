// SPDX-License-Identifier: GPL-3.0-or-later

use std::{env, fs, path::PathBuf, process::ExitCode, sync::Arc, time::Duration};

use chrono::{SecondsFormat, Utc};
use mybrewfolio_sync_lib::{
    credentials::{CredentialStore, EncryptedFileCredentialStore},
    engine::{EngineError, SyncEngine, DOCKER_HOST_GUIDANCE},
    local::{uses_local_hostname, LocalError},
    machines::{HeadlessPairingState, MachineManager, MachineSyncError},
    model::SyncIssue,
    store::AppStore,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

#[path = "daemon/data.rs"]
mod data;
mod notes_wizard;
#[path = "daemon/runtime.rs"]
mod runtime;
#[cfg(feature = "headless-web")]
#[path = "daemon/web.rs"]
mod web;

const FIRST_SYNCHRONIZATION_MESSAGE: &str =
    "Your first sync may take a while, depending on your history. You can leave this page and come back later. Keep the Sync app or Docker container running.";

fn first_sync_notice_due(
    announced: bool,
    connected: bool,
    initial_sync_configured: bool,
    last_sync_at: Option<&str>,
    last_error: Option<&str>,
) -> bool {
    !announced
        && connected
        && initial_sync_configured
        && last_sync_at.is_none()
        && last_error.is_none()
}

fn should_log_sync_error(error: &EngineError) -> bool {
    !matches!(error, EngineError::Busy)
}

fn timestamped_log_line(timestamp: &str, message: &str) -> String {
    format!("{timestamp} {message}")
}

fn daemon_error(message: &str) {
    let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    eprintln!("{}", timestamped_log_line(&timestamp, message));
}

fn sync_attempt_message(error: &EngineError, machine_host: &str) -> String {
    match error {
        EngineError::Local(LocalError::Unreachable) if uses_local_hostname(machine_host) => {
            format!("Sync attempt failed after its automatic retries: GaggiMate could not be reached. Sync will resume on the selected interval. Docker/NAS: .local hostnames may not resolve inside containers. {DOCKER_HOST_GUIDANCE}")
        }
        EngineError::Local(LocalError::Unreachable) => {
            "Sync attempt failed after its automatic retries: GaggiMate could not be reached through the configured private LAN address. Sync will resume on the selected interval. Check that GaggiMate is online and reachable from the Docker or NAS network.".into()
        }
        EngineError::Local(LocalError::InvalidHost) => format!(
            "Sync configuration needs attention: {error}. {DOCKER_HOST_GUIDANCE}"
        ),
        EngineError::Local(LocalError::UnsupportedShotFormat(_)) => format!(
            "Sync needs an update: {error}. Update MyBrewFolio Sync before retrying this shot."
        ),
        _ => format!(
            "Sync attempt failed after its automatic retries: {error}. Sync will resume on the selected interval."
        ),
    }
}

fn sync_issue_message(issue: &SyncIssue, machine_host: &str) -> String {
    let reason = issue.reason.trim_end();
    let punctuation = if reason.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    let retry = if issue.reason.contains("retry automatically") {
        String::new()
    } else {
        " Retrying automatically.".into()
    };
    let docker_advice = if uses_local_hostname(machine_host)
        && issue.reason.contains("could not be reached")
    {
        format!(" Docker/NAS: .local hostnames may not resolve inside containers. {DOCKER_HOST_GUIDANCE}")
    } else {
        String::new()
    };
    format!(
        "Sync item needs another attempt: {}{}{}{}",
        reason, punctuation, retry, docker_advice
    )
}

fn data_dir() -> PathBuf {
    env::var_os("MYBREWFOLIO_SYNC_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/data"))
}

fn key_path() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("MYBREWFOLIO_SYNC_CREDENTIAL_KEY_FILE") {
        return Ok(PathBuf::from(path));
    }
    EncryptedFileCredentialStore::initialize_key(&data_dir()).map_err(|_| {
        "Cannot initialize the private state key. Check /data permissions. Existing credentials require their original key; mount it with MYBREWFOLIO_SYNC_CREDENTIAL_KEY_FILE.".into()
    })
}

fn usage() -> &'static str {
    "Usage: mybrewfolio-syncd <command> [arguments]\n\
     Run 'mybrewfolio-syncd help' to list commands. Successful data commands write JSON to stdout."
}

fn help_text(args: &[String]) -> &'static str {
    let topic = match args {
        [first, topic, ..] if first == "help" => Some(topic.as_str()),
        [topic, flag, ..] if flag == "help" || flag == "--help" || flag == "-h" => {
            Some(topic.as_str())
        }
        _ => None,
    };
    match topic {
        Some("auth") => {
            "Usage: mybrewfolio-syncd auth <begin|wait>\n\n\
             auth begin  Create a short-lived browser pairing request.\n\
             auth wait   Wait for that request to be approved."
        }
        Some("host") => "Usage: mybrewfolio-syncd host set <hostname-or-ip>",
        Some("machines") => {
            "Usage: mybrewfolio-syncd machines <list|add <name> <host>|add --existing <id> <host>|rename <id> <name>|remove <id>>\n\n\
             Machine names contain 1–24 characters. Removing a machine disconnects only this installation; its MyBrewFolio history remains."
        }
        Some("configure") => {
            "Usage: mybrewfolio-syncd configure <reuse-matching|import-all>\n\n\
             reuse-matching protects matching library entries from duplicate import."
        }
        Some("notes") => {
            "Usage: mybrewfolio-syncd notes <enable|backup|activate-preview|activate|disable|restore-preview|restore>\n\n\
             notes enable  Interactively back up, review, and enable two-way Notes Sync.\n\
             notes activate <backup-id> <decisions.json> --confirm  Apply reviewed custom choices.\n\
             Other writing actions require their preview JSON and --confirm."
        }
        Some("resync") => {
            "Usage: mybrewfolio-syncd resync <preview|apply decisions.json --confirm>\n\n\
             Preview first. Apply accepts only an explicit decisions JSON file and --confirm."
        }
        _ => {
            "MyBrewFolio Sync daemon\n\n\
             Usage: mybrewfolio-syncd <command> [arguments]\n\n\
             Everyday commands:\n\
               help, --help, -h       Show this help without starting the daemon\n\
               status                  Show the current synchronization status as JSON\n\
               machines list           List machines in this account\n\
               diagnose                Show read-only JSON diagnostics and next steps\n\
               sync-once               Run one synchronization cycle\n\
               health                  Report container health\n\n\
             Setup and maintenance:\n\
               auth begin|wait         Pair this installation in a browser\n\
               machines add <name> <host>  Add a new named GaggiMate machine\n\
               machines add --existing <id> <host>  Connect an existing machine\n\
               machines rename|remove <id> ...  Manage a connected machine\n\
               host set <host>         Set the GaggiMate hostname, IP, or host:port\n\
               configure <policy>      Set reuse-matching or import-all\n\
               retry                   Retry failed local items\n\
               disconnect              Remove this installation's connection\n\n\
             Recovery (preview before writing):\n\
               notes enable            Interactive two-way Notes Sync setup\n\
               notes <subcommand>      Back up, restore, or disable Notes Sync\n\
               resync preview|apply    Review suppressed items; apply needs JSON and --confirm\n\n\
             Service:\n\
               daemon                  Run the continuous local synchronization service\n\
               daemon --home-assistant  Serve the administrator-only HA ingress UI (headless-web build)\n\n\
             Successful data commands write JSON to stdout. Logs and errors use stderr.\n\
             Use --machine <id> for machine-specific commands when several are connected.\n\
             sync-once without --machine synchronizes all connected machines.\n\
             Configure MYBREWFOLIO_SYNC_DATA_DIR and MYBREWFOLIO_SYNC_CREDENTIAL_KEY_FILE."
        }
    }
}

fn is_help_request(args: &[String]) -> bool {
    args.is_empty()
        || matches!(
            args.first().map(String::as_str),
            Some("help" | "--help" | "-h")
        )
        || matches!(
            args.get(1).map(String::as_str),
            Some("help" | "--help" | "-h")
        )
}

fn print_json(value: serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string(&value).expect("JSON serialization")
    );
}

#[derive(Serialize, Deserialize)]
struct ControlRequest {
    command: String,
    args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decisions: Option<Value>,
}

#[derive(Serialize, Deserialize)]
struct ControlResponse {
    ok: bool,
    value: Option<Value>,
    error: Option<String>,
}

const MAX_CONTROL_MESSAGE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CONTROL_JSON_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CONTROL_CONCURRENCY: usize = 16;

fn json_file(path: Option<String>) -> Result<serde_json::Value, String> {
    let path = path.ok_or_else(|| "a JSON file path is required".to_string())?;
    let meta = fs::metadata(&path).map_err(|error| error.to_string())?;
    if !meta.is_file() {
        return Err("JSON input must be a regular file".into());
    }
    if meta.len() > MAX_CONTROL_JSON_FILE_BYTES {
        return Err("JSON file exceeds the maximum allowed size".into());
    }
    let contents = fs::read_to_string(path).map_err(|error| error.to_string())?;
    serde_json::from_str(&contents).map_err(|error| format!("invalid JSON: {error}"))
}

fn confirmed(value: Option<String>) -> Result<(), String> {
    if value.as_deref() == Some("--confirm") {
        Ok(())
    } else {
        Err("this operation requires --confirm".into())
    }
}

async fn open_manager() -> Result<Arc<MachineManager>, String> {
    let data = data_dir();
    data::prepare_data_directory(&data)?;
    let store =
        Arc::new(AppStore::open(&data.join("sync.sqlite")).map_err(|error| error.to_string())?);
    if let Some(host) = env::var_os("MYBREWFOLIO_SYNC_GAGGIMATE_HOST") {
        store
            .set_setting("machine_host", &host.to_string_lossy())
            .map_err(|error| error.to_string())?;
    }
    let credentials: Arc<dyn CredentialStore> = Arc::new(
        EncryptedFileCredentialStore::from_key_file(data.join("credentials.enc"), &key_path()?)
            .map_err(|error| error.to_string())?,
    );
    Ok(Arc::new(
        MachineManager::open(&data, store, credentials).map_err(|error| error.to_string())?,
    ))
}

async fn execute_auth(
    engine: &SyncEngine,
    mut args: impl Iterator<Item = String>,
) -> Result<Value, String> {
    match args.next().as_deref() {
        Some("begin") => {
            let info = engine
                .begin_device_oauth()
                .await
                .map_err(|error| error.to_string())?;
            serde_json::to_value(info).map_err(|error| error.to_string())
        }
        Some("wait") => {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
            loop {
                match engine.poll_device_oauth_session().await {
                    Ok(true) => break Ok(json!({"ok": true, "connected": true})),
                    Ok(false) if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_secs(5)).await
                    }
                    Ok(false) => {
                        break Err("Device authorization timed out; run auth begin again".into())
                    }
                    Err(error) => break Err(error.to_string()),
                }
            }
        }
        _ => Err("Usage: mybrewfolio-syncd auth <begin|wait>".into()),
    }
}

async fn execute_auth_multi(
    manager: &MachineManager,
    mut args: impl Iterator<Item = String>,
) -> Result<Value, String> {
    match args.next().as_deref() {
        Some("begin") => {
            let _account = manager.account_operation().await;
            let info = manager
                .primary()
                .begin_device_oauth()
                .await
                .map_err(|error| error.to_string())?;
            serde_json::to_value(info).map_err(|error| error.to_string())
        }
        Some("wait") => {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
            let mut shown_approval = None;
            loop {
                match manager
                    .poll_device_oauth_and_authorize(Some("GaggiMate".into()))
                    .await
                {
                    Ok(true) => break Ok(json!({"ok": true, "connected": true})),
                    Ok(false) if tokio::time::Instant::now() < deadline => {
                        if let Some(url) = manager.installation_approval_url().await {
                            if shown_approval.as_ref() != Some(&url) {
                                eprintln!("Approve the Sync installation in your MyBrewFolio browser session: {url}");
                                shown_approval = Some(url);
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(5)).await
                    }
                    Ok(false) => {
                        break Err("Device authorization timed out; run auth begin again".into())
                    }
                    Err(error) => break Err(error),
                }
            }
        }
        _ => Err("Usage: mybrewfolio-syncd auth <begin|wait>".into()),
    }
}

async fn execute_host(
    engine: &SyncEngine,
    mut args: impl Iterator<Item = String>,
) -> Result<Value, String> {
    match (args.next().as_deref(), args.next()) {
        (Some("set"), Some(host)) => engine
            .set_host(&host)
            .await
            .map(|_| json!({"ok": true, "host": host}))
            .map_err(|error| error.to_string()),
        _ => Err("Usage: mybrewfolio-syncd host set <host>".into()),
    }
}

async fn execute_configure(
    engine: &SyncEngine,
    mut args: impl Iterator<Item = String>,
) -> Result<Value, String> {
    match args.next().as_deref() {
        Some("reuse-matching") => engine
            .configure_sync(true)
            .await
            .map(|_| json!({"ok": true, "duplicatePolicy": "reuse_matching"}))
            .map_err(|error| error.to_string()),
        Some("import-all") => engine
            .configure_sync(false)
            .await
            .map(|_| json!({"ok": true, "duplicatePolicy": "import_all"}))
            .map_err(|error| error.to_string()),
        _ => Err("Usage: mybrewfolio-syncd configure <reuse-matching|import-all>".into()),
    }
}

async fn execute_notes(
    engine: &SyncEngine,
    mut args: impl Iterator<Item = String>,
) -> Result<Value, String> {
    match args.next().as_deref() {
        Some("backup") => engine
            .create_latest_notes_backup()
            .await
            .map(|backup_id| json!({"backupId": backup_id}))
            .map_err(|error| error.to_string()),
        Some("activate-preview") => engine
            .begin_two_way_notes_activation()
            .await
            .map_err(|error| error.to_string()),
        Some("activate") => {
            let backup_id = args.next().ok_or_else(|| {
                "notes activate requires <backup-id> <decisions.json> --confirm".to_string()
            })?;
            let decisions = json_file(args.next())?;
            confirmed(args.next())?;
            engine
                .activate_two_way_notes(&backup_id, decisions)
                .await
                .map_err(|error| error.to_string())
        }
        Some("disable") => {
            confirmed(args.next())?;
            engine
                .disable_two_way_notes()
                .await
                .map(|_| json!({"ok": true}))
                .map_err(|error| error.to_string())
        }
        Some("restore-preview") => {
            let backup_id = args
                .next()
                .ok_or_else(|| "notes restore-preview requires <backup-id>".to_string())?;
            engine
                .preview_notes_restore(&backup_id)
                .await
                .map_err(|error| error.to_string())
        }
        Some("restore") => {
            let backup_id = args.next().ok_or_else(|| {
                "notes restore requires <backup-id> <source-keys.json> --confirm".to_string()
            })?;
            let source_keys: Vec<String> = serde_json::from_value(json_file(args.next())?)
                .map_err(|error| format!("source keys must be a JSON array of strings: {error}"))?;
            confirmed(args.next())?;
            engine
                .restore_notes_backup(&backup_id, &source_keys)
                .await
                .map_err(|error| error.to_string())
        }
        _ => Err(
            "Usage: notes <backup|activate-preview|activate|disable|restore-preview|restore>"
                .into(),
        ),
    }
}

async fn execute_resync(
    engine: &SyncEngine,
    mut args: impl Iterator<Item = String>,
) -> Result<Value, String> {
    match args.next().as_deref() {
        Some("preview") => engine
            .resync_preview()
            .await
            .map_err(|error| error.to_string()),
        Some("apply") => {
            let decisions = json_file(args.next())?;
            confirmed(args.next())?;
            engine
                .apply_resync(decisions)
                .await
                .map_err(|error| error.to_string())
        }
        _ => Err("Usage: resync <preview|apply decisions.json --confirm>".into()),
    }
}

async fn execute(
    engine: &SyncEngine,
    command: &str,
    arguments: Vec<String>,
) -> Result<Value, String> {
    match command {
        "status" => Ok(serde_json::to_value(engine.status().await).expect("status JSON")),
        "diagnose" => engine.diagnose().await.map_err(|error| error.to_string()),
        "health" => Ok(json!({"ok": true})),
        "auth" => execute_auth(engine, arguments.into_iter()).await,
        "sync-once" => engine
            .sync_with_retries()
            .await
            .map(|_| json!({"ok": true}))
            .map_err(|error| error.to_string()),
        "host" => execute_host(engine, arguments.into_iter()).await,
        "configure" => execute_configure(engine, arguments.into_iter()).await,
        "notes" => execute_notes(engine, arguments.into_iter()).await,
        "resync" => execute_resync(engine, arguments.into_iter()).await,
        "retry" => engine
            .retry_failures()
            .await
            .map(|_| json!({"ok": true}))
            .map_err(|error| error.to_string()),
        "disconnect" => engine.disconnect().await.map_err(|error| error.to_string()),
        _ => Err(usage().into()),
    }
}

fn take_machine_selector(arguments: Vec<String>) -> Result<(Vec<String>, Option<String>), String> {
    let mut args = Vec::new();
    let mut selected = None;
    let mut iter = arguments.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--machine" {
            if selected.is_some() {
                return Err("--machine may be specified only once".into());
            }
            selected = Some(iter.next().ok_or("--machine requires a machine ID")?);
        } else {
            args.push(arg);
        }
    }
    Ok((args, selected))
}

async fn execute_multi(
    manager: &Arc<MachineManager>,
    command: &str,
    arguments: Vec<String>,
) -> Result<Value, String> {
    let (arguments, machine_id) = take_machine_selector(arguments)?;
    match command {
        "status" if machine_id.is_none() => Ok(manager.status_json().await),
        "machines" => {
            if machine_id.is_some() {
                return Err("Use the machine ID as an argument to machines".into());
            }
            execute_machine_command(manager, &arguments).await
        }
        "auth" => execute_auth_multi(manager, arguments.into_iter()).await,
        "disconnect" => manager.disconnect_all().await,
        "sync-once" if machine_id.is_none() => sync_all_machines(manager).await,
        "sync-once" => {
            manager.sync_selected(machine_id.as_deref()).await?;
            Ok(json!({"ok": true}))
        }
        "health" => Ok(json!({"ok": true})),
        _ => {
            let _account = manager.account_operation().await;
            let engine = manager.selected_engine(machine_id.as_deref()).await?;
            execute(&engine, command, arguments).await
        }
    }
}

async fn execute_machine_command(
    manager: &Arc<MachineManager>,
    arguments: &[String],
) -> Result<Value, String> {
    match arguments {
        [action] if action == "list" => {
            Ok(json!({"machines": manager.list_account_machines().await?}))
        }
        [action, name, host] if action == "add" => {
            let id = manager.add_machine(name, host).await?;
            Ok(json!({"ok": true, "machineId": id}))
        }
        [action, flag, id, host] if action == "add" && flag == "--existing" => {
            manager.connect_machine(id, host).await?;
            Ok(json!({"ok": true, "machineId": id}))
        }
        [action, id, name] if action == "rename" => {
            manager.rename_machine(id, name).await?;
            Ok(json!({"ok": true, "machineId": id, "name": name}))
        }
        [action, id] if action == "remove" => {
            manager.remove_machine(id).await?;
            Ok(json!({"ok": true, "machineId": id}))
        }
        _ => Err("Usage: machines <list|add <name> <host>|add --existing <id> <host>|rename <id> <name>|remove <id>>".into()),
    }
}

async fn sync_all_machines(manager: &Arc<MachineManager>) -> Result<Value, String> {
    let failed: Vec<_> = manager
        .sync_all()
        .await
        .into_iter()
        .filter_map(|(id, result)| {
            result
                .err()
                .map(|error| json!({"machineId": id, "error": error}))
        })
        .collect();
    if failed.is_empty() {
        Ok(json!({"ok": true}))
    } else {
        Err(format!(
            "One or more machines could not synchronize: {}",
            Value::Array(failed)
        ))
    }
}

async fn poll_auth_step(manager: &MachineManager) -> Result<Value, String> {
    if manager
        .poll_device_oauth_and_authorize(Some("GaggiMate".into()))
        .await?
    {
        return Ok(json!({"ok": true, "connected": true}));
    }
    let mut response = json!({"ok": true, "connected": false});
    if let Some(url) = manager.installation_approval_url().await {
        response["approvalUrl"] = Value::String(url.into());
    }
    Ok(response)
}

async fn execute_control_multi(
    manager: &Arc<MachineManager>,
    mut request: ControlRequest,
) -> Result<Value, String> {
    let (arguments, machine_id) = take_machine_selector(request.args)?;
    request.args = arguments;
    if request.command == "auth" && request.args == ["poll"] {
        return poll_auth_step(manager).await;
    }
    if let Some(decisions) = request.decisions {
        if request.command != "notes"
            || request.args.len() != 3
            || request.args[0] != "activate"
            || request.args[2] != "--confirm"
        {
            return Err("Inline decisions require notes activate <backup-id> --confirm.".into());
        }
        notes_wizard::validate_decisions(&decisions)?;
        let _account = manager.account_operation().await;
        let engine = manager.selected_engine(machine_id.as_deref()).await?;
        return engine
            .activate_headless_notes(&request.args[1], decisions)
            .await;
    }
    if request.command == "notes" && request.args == ["enable-preview"] {
        let _account = manager.account_operation().await;
        let engine = manager.selected_engine(machine_id.as_deref()).await?;
        return engine.prepare_headless_notes_activation().await;
    }
    let mut args = request.args;
    if let Some(machine_id) = machine_id {
        args.push("--machine".into());
        args.push(machine_id);
    }
    execute_multi(manager, &request.command, args).await
}

async fn execute_control(engine: &SyncEngine, request: ControlRequest) -> Result<Value, String> {
    if let Some(decisions) = request.decisions {
        if request.command != "notes"
            || request.args.len() != 3
            || request.args[0] != "activate"
            || request.args[2] != "--confirm"
        {
            return Err("Inline decisions require notes activate <backup-id> --confirm.".into());
        }
        notes_wizard::validate_decisions(&decisions)?;
        return engine
            .activate_headless_notes(&request.args[1], decisions)
            .await;
    }
    if request.command == "notes" && request.args == ["enable-preview"] {
        return engine.prepare_headless_notes_activation().await;
    }
    execute(engine, &request.command, request.args).await
}

#[cfg(unix)]
async fn serve_control(engine: Arc<SyncEngine>, socket: PathBuf) -> Result<(), String> {
    if socket.exists() {
        if UnixStream::connect(&socket).await.is_ok() {
            return Err("another MyBrewFolio Sync daemon is already running".into());
        }
        let stale_socket = socket.clone();
        tokio::task::spawn_blocking(move || fs::remove_file(stale_socket))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
    }
    let listener = UnixListener::bind(&socket).map_err(|error| error.to_string())?;
    loop {
        let (mut stream, _) = listener.accept().await.map_err(|error| error.to_string())?;
        let engine = engine.clone();
        tokio::spawn(async move {
            let mut input = Vec::new();
            let _ = stream.read_to_end(&mut input).await;
            let response = match serde_json::from_slice::<ControlRequest>(&input) {
                Ok(request) if request.command != "daemon" => {
                    match execute_control(&engine, request).await {
                        Ok(value) => ControlResponse {
                            ok: true,
                            value: Some(value),
                            error: None,
                        },
                        Err(error) => ControlResponse {
                            ok: false,
                            value: None,
                            error: Some(error),
                        },
                    }
                }
                Ok(_) => ControlResponse {
                    ok: false,
                    value: None,
                    error: Some("daemon cannot be nested".into()),
                },
                Err(_) => ControlResponse {
                    ok: false,
                    value: None,
                    error: Some("invalid local control request".into()),
                },
            };
            let _ = stream
                .write_all(&serde_json::to_vec(&response).expect("control JSON"))
                .await;
        });
    }
}

#[cfg(unix)]
fn acquire_daemon_lock(data: &std::path::Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let lock_path = data.join(".daemon.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|error| format!("cannot open daemon lock file: {error}"))?;
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if locked != 0 {
        return Err("another MyBrewFolio Sync daemon is already running".into());
    }
    Ok(file)
}

#[cfg(unix)]
async fn bind_control_socket(socket: &PathBuf) -> Result<UnixListener, String> {
    use std::os::unix::fs::PermissionsExt;
    if socket.exists() {
        if UnixStream::connect(socket).await.is_ok() {
            return Err("another MyBrewFolio Sync daemon is already running".into());
        }
        let stale_socket = socket.clone();
        tokio::task::spawn_blocking(move || fs::remove_file(stale_socket))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
    }
    let listener = UnixListener::bind(socket).map_err(|error| error.to_string())?;
    tokio::fs::set_permissions(socket, fs::Permissions::from_mode(0o600))
        .await
        .map_err(|error| error.to_string())?;
    Ok(listener)
}

#[cfg(unix)]
async fn serve_control_listener(
    manager: Arc<MachineManager>,
    listener: UnixListener,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONTROL_CONCURRENCY));
    loop {
        let (mut stream, _) = tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => accepted.map_err(|error| error.to_string())?,
        };
        let peer_uid = match stream.peer_cred() {
            Ok(cred) => cred.uid(),
            Err(_) => continue,
        };
        let euid = unsafe { libc::geteuid() };
        if peer_uid != euid && peer_uid != 0 {
            continue;
        }
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let manager = manager.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let mut input = Vec::new();
            let read_result = tokio::time::timeout(
                Duration::from_secs(10),
                (&mut stream)
                    .take(MAX_CONTROL_MESSAGE_BYTES + 1)
                    .read_to_end(&mut input),
            )
            .await;
            let response = if read_result.is_err() || input.len() as u64 > MAX_CONTROL_MESSAGE_BYTES
            {
                ControlResponse {
                    ok: false,
                    value: None,
                    error: Some("local control request exceeded limits".into()),
                }
            } else {
                match serde_json::from_slice::<ControlRequest>(&input) {
                    Ok(request) if request.command != "daemon" => {
                        match execute_control_multi(&manager, request).await {
                            Ok(value) => ControlResponse {
                                ok: true,
                                value: Some(value),
                                error: None,
                            },
                            Err(error) => ControlResponse {
                                ok: false,
                                value: None,
                                error: Some(error),
                            },
                        }
                    }
                    Ok(_) => ControlResponse {
                        ok: false,
                        value: None,
                        error: Some("daemon cannot be nested".into()),
                    },
                    Err(_) => ControlResponse {
                        ok: false,
                        value: None,
                        error: Some("invalid local control request".into()),
                    },
                }
            };
            let _ = stream
                .write_all(&serde_json::to_vec(&response).expect("control JSON"))
                .await;
        });
    }
    Ok(())
}

#[cfg(unix)]
#[allow(dead_code)]
async fn serve_control_multi(manager: Arc<MachineManager>, socket: PathBuf) -> Result<(), String> {
    let listener = bind_control_socket(&socket).await?;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    serve_control_listener(manager, listener, rx).await
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(unix)]
async fn proxy_control(
    socket: &PathBuf,
    request: &ControlRequest,
) -> Result<Option<Value>, String> {
    let mut stream = match UnixStream::connect(socket).await {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    stream
        .write_all(&serde_json::to_vec(request).expect("control JSON"))
        .await
        .map_err(|error| error.to_string())?;
    stream.shutdown().await.map_err(|error| error.to_string())?;
    let mut output = Vec::new();
    stream
        .read_to_end(&mut output)
        .await
        .map_err(|error| error.to_string())?;
    let response: ControlResponse = serde_json::from_slice(&output)
        .map_err(|_| "invalid local control response".to_string())?;
    if response.ok {
        Ok(response.value)
    } else {
        Err(response
            .error
            .unwrap_or_else(|| "local control failed".into()))
    }
}

async fn run_notes_wizard(command: &str, args: &[String], socket: &PathBuf) -> Option<ExitCode> {
    if command == "notes" && args.first().map(String::as_str) == Some("enable") {
        let (selected_args, machine_id) = match take_machine_selector(args.to_vec()) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("{error}");
                return Some(ExitCode::from(64));
            }
        };
        if selected_args != ["enable"] {
            eprintln!("Usage: mybrewfolio-syncd notes enable [--machine <id>]");
            return Some(ExitCode::from(64));
        }
        return Some(
            match notes_wizard::run(socket, machine_id.as_deref()).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::from(1)
                }
            },
        );
    }
    None
}

#[cfg(unix)]
async fn proxy_auth_wait_with<F>(
    socket: &PathBuf,
    poll_interval: Duration,
    timeout: Duration,
    mut on_approval: F,
) -> Result<Option<Value>, String>
where
    F: FnMut(&str),
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut shown_approval = None;
    let mut connected_to_daemon = false;
    let request = ControlRequest {
        command: "auth".into(),
        args: vec!["poll".into()],
        decisions: None,
    };
    loop {
        let Some(value) = proxy_control(socket, &request).await? else {
            return if connected_to_daemon {
                Err("MyBrewFolio Sync daemon stopped while waiting for authorization".into())
            } else {
                Ok(None)
            };
        };
        connected_to_daemon = true;
        if value.get("connected").and_then(Value::as_bool) == Some(true) {
            return Ok(Some(json!({"ok": true, "connected": true})));
        }
        if let Some(url) = value.get("approvalUrl").and_then(Value::as_str) {
            if shown_approval.as_deref() != Some(url) {
                on_approval(url);
                shown_approval = Some(url.to_owned());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Device authorization timed out; run auth begin again".into());
        }
        tokio::time::sleep(poll_interval).await;
    }
}

#[cfg(unix)]
async fn proxy_active_daemon(socket: &PathBuf, command: &str, args: &[String]) -> Option<ExitCode> {
    if command == "auth"
        && take_machine_selector(args.to_vec()).is_ok_and(|(selected, _)| selected == ["wait"])
    {
        return match proxy_auth_wait_with(
            socket,
            Duration::from_secs(5),
            Duration::from_secs(600),
            |url| {
                eprintln!(
                    "Approve the Sync installation in your MyBrewFolio browser session: {url}"
                );
            },
        )
        .await
        {
            Ok(Some(value)) => {
                print_json(value);
                Some(ExitCode::SUCCESS)
            }
            Ok(None) => None,
            Err(error) => {
                eprintln!("{error}");
                Some(ExitCode::from(1))
            }
        };
    }
    match proxy_control(
        socket,
        &ControlRequest {
            command: command.to_string(),
            args: args.to_vec(),
            decisions: None,
        },
    )
    .await
    {
        Ok(Some(value)) => {
            print_json(value);
            Some(ExitCode::SUCCESS)
        }
        Ok(None) => None,
        Err(error) => {
            eprintln!("{error}");
            Some(ExitCode::from(1))
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    #[cfg(unix)]
    unsafe {
        libc::umask(0o077);
    }
    let all_args: Vec<String> = env::args().skip(1).collect();
    if is_help_request(&all_args) {
        println!("{}", help_text(&all_args));
        return ExitCode::SUCCESS;
    }
    let Some((command, args)) = all_args.split_first() else {
        unreachable!("an empty command was handled as a help request");
    };
    let home_assistant = command == "daemon" && args == ["--home-assistant"];
    if command == "daemon" && !args.is_empty() && !home_assistant {
        eprintln!("Usage: mybrewfolio-syncd daemon [--home-assistant]");
        return ExitCode::from(2);
    }
    #[cfg(not(feature = "headless-web"))]
    if home_assistant {
        eprintln!("This binary was built without the headless-web feature");
        return ExitCode::from(2);
    }
    let socket = data_dir().join("control.sock");
    if let Some(exit_code) = run_notes_wizard(command, args, &socket).await {
        return exit_code;
    }
    if command != "daemon" {
        #[cfg(unix)]
        if let Some(exit_code) = proxy_active_daemon(&socket, command, args).await {
            return exit_code;
        }
        #[cfg(unix)]
        if command == "health" {
            eprintln!("MyBrewFolio Sync daemon is not running");
            return ExitCode::from(1);
        }
    }
    let manager = match open_manager().await {
        Ok(engine) => engine,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::from(78);
        }
    };
    if command == "daemon" {
        #[cfg(unix)]
        let _daemon_lock = match acquire_daemon_lock(&data_dir()) {
            Ok(lock) => lock,
            Err(error) => {
                daemon_error(&error);
                return ExitCode::from(75);
            }
        };
        #[cfg(unix)]
        let control_listener = match bind_control_socket(&socket).await {
            Ok(listener) => listener,
            Err(error) => {
                daemon_error(&format!("Cannot bind control socket: {error}"));
                return ExitCode::from(75);
            }
        };
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let signal_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            let _ = signal_tx.send(true);
        });
        #[cfg(feature = "headless-web")]
        if home_assistant {
            let (setup, snapshot) = tokio::sync::watch::channel(json!({"state": "starting"}));
            let listener = match tokio::net::TcpListener::bind("0.0.0.0:8099").await {
                Ok(listener) => listener,
                Err(error) => {
                    let _ = tokio::fs::remove_file(&socket).await;
                    daemon_error(&format!("Cannot start Home Assistant ingress: {error}"));
                    return ExitCode::from(78);
                }
            };
            let root = env::var_os("MYBREWFOLIO_SYNC_WEB_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/usr/share/mybrewfolio-sync/web"));
            if !tokio::fs::metadata(root.join("index.html"))
                .await
                .map(|meta| meta.is_file())
                .unwrap_or(false)
            {
                let _ = tokio::fs::remove_file(&socket).await;
                daemon_error("Home Assistant web assets are missing");
                return ExitCode::from(78);
            }
            let mut web_shutdown = shutdown_rx.clone();
            let web_future = web::serve(listener, manager.clone(), snapshot, root, async move {
                let _ = web_shutdown.wait_for(|shutting_down| *shutting_down).await;
            });
            let daemon_future = runtime::run_daemon_with_setup(
                manager.clone(),
                #[cfg(unix)]
                control_listener,
                socket.clone(),
                None,
                setup,
                shutdown_rx.clone(),
            );
            let exit_code = tokio::select! {
                _ = daemon_future => ExitCode::SUCCESS,
                result = web_future => {
                    let _ = shutdown_tx.send(true);
                    if let Err(error) = result {
                        daemon_error(&format!("Home Assistant ingress stopped: {error}"));
                        ExitCode::from(1)
                    } else {
                        ExitCode::SUCCESS
                    }
                }
            };
            manager.stop_all_workers().await;
            manager.checkpoint_all_wals().await;
            let _ = tokio::fs::remove_file(&socket).await;
            return exit_code;
        }
        runtime::run_daemon(
            manager.clone(),
            #[cfg(unix)]
            control_listener,
            socket.clone(),
            shutdown_rx,
        )
        .await;
        manager.stop_all_workers().await;
        manager.checkpoint_all_wals().await;
        let _ = tokio::fs::remove_file(&socket).await;
        return ExitCode::SUCCESS;
    }
    match execute_multi(&manager, command, args.to_vec()).await {
        Ok(value) => {
            print_json(value);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
#[path = "daemon/tests.rs"]
mod tests;
