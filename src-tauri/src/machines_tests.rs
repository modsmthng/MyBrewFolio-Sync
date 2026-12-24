// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::{Arc, Mutex as StdMutex};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
    time::{timeout, Duration},
};

use super::MachineManager;
use crate::{
    cloud::CloudClient,
    credentials::CredentialStore,
    model::OAuthTokens,
    store::{AppStore, MachineRecord, StoreError},
};

struct TestCredentials(StdMutex<Option<OAuthTokens>>);

impl CredentialStore for TestCredentials {
    fn save_tokens(&self, tokens: &OAuthTokens) -> Result<(), StoreError> {
        *self.0.lock().expect("credentials lock") = Some(tokens.clone());
        Ok(())
    }

    fn tokens(&self) -> Result<Option<OAuthTokens>, StoreError> {
        Ok(self.0.lock().expect("credentials lock").clone())
    }

    fn delete_tokens(&self) -> Result<(), StoreError> {
        *self.0.lock().expect("credentials lock") = None;
        Ok(())
    }

    fn save_pending_device_authorization(&self, _value: &str) -> Result<(), StoreError> {
        Ok(())
    }

    fn pending_device_authorization(&self) -> Result<Option<String>, StoreError> {
        Ok(None)
    }

    fn delete_pending_device_authorization(&self) -> Result<(), StoreError> {
        Ok(())
    }
}

async fn login_without_implicit_machine(has_existing_machine: bool) {
    let installation_id = "22222222-2222-4222-8222-222222222222";
    let remote_machine = "11111111-1111-4111-8111-111111111111";
    let directory = tempfile::tempdir().expect("temporary directory");
    let registry = Arc::new(AppStore::open(&directory.path().join("sync.sqlite")).expect("store"));
    registry
        .set_setting("installation_id", installation_id)
        .expect("installation ID");
    registry
        .set_setting("machine_host", "192.168.1.45")
        .expect("local address");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener");
    let url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let requests = Arc::new(StdMutex::new(Vec::new()));
    let observed = requests.clone();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.expect("request accepted");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 4096];
                let count = stream.read(&mut chunk).await.expect("request read");
                assert!(count > 0, "request ended before headers");
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|part| part == b"\r\n\r\n") {
                    break;
                }
            }
            let first_line = String::from_utf8_lossy(&request)
                .lines()
                .next()
                .expect("request line")
                .to_owned();
            observed
                .lock()
                .expect("request log")
                .push(first_line.clone());
            let body = if first_line.starts_with("GET ") {
                if has_existing_machine {
                    format!("{{\"machines\":[{{\"id\":\"{remote_machine}\",\"name\":\"Existing\",\"legacyDefault\":true}}]}}")
                } else {
                    "{\"machines\":[]}".into()
                }
            } else {
                format!("{{\"installationId\":\"{installation_id}\",\"capabilities\":{{\"multiMachine\":1}}}}")
            };
            let response = format!("HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream
                .write_all(response.as_bytes())
                .await
                .expect("response written");
        }
    });
    let credentials: Arc<dyn CredentialStore> =
        Arc::new(TestCredentials(StdMutex::new(Some(OAuthTokens {
            access_token: "valid".into(),
            refresh_token: Some("refresh".into()),
            expires_at: i64::MAX,
        }))));
    let mut cloud = CloudClient::new(credentials.clone()).expect("cloud client");
    cloud.config.api_url = url;
    let manager = MachineManager::open_with_cloud(
        directory.path(),
        registry.clone(),
        credentials,
        Arc::new(cloud),
    )
    .expect("machine manager");
    manager
        .after_oauth_authorized(has_existing_machine.then(|| "New Gaggia".into()))
        .await
        .expect("account authorized");
    timeout(Duration::from_secs(5), server)
        .await
        .expect("server finished")
        .expect("server task");
    assert!(registry.machines().expect("machine registry").is_empty());
    assert!(registry.setting("source_id").expect("source ID").is_none());
    let status = manager.status_json().await;
    assert_eq!(status["connected"], true);
    assert_eq!(status["machines"].as_array().map(Vec::len), Some(0));
    let lines = requests.lock().expect("request log");
    assert!(lines[0].starts_with("POST "));
    assert!(lines[1].starts_with("GET "));
}

#[tokio::test]
async fn new_installation_does_not_bind_an_existing_account_machine_during_login() {
    login_without_implicit_machine(true).await;
}

#[tokio::test]
async fn empty_account_with_explicit_selection_does_not_create_first_machine_during_login() {
    login_without_implicit_machine(false).await;
}

#[cfg(feature = "headless")]
#[tokio::test]
async fn headless_registration_retry_then_explicit_attachment_survive_restart() {
    let installation_id = "22222222-2222-4222-8222-222222222222";
    let machine_id = "11111111-1111-4111-8111-111111111111";
    let directory = tempfile::tempdir().unwrap();
    let registry = Arc::new(AppStore::open(&directory.path().join("sync.sqlite")).unwrap());
    registry
        .set_setting("installation_id", installation_id)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let machines = format!(
        r#"{{"machines":[{{"id":"{machine_id}","name":"Existing","legacyDefault":true}}]}}"#
    );
    let device = format!(r#"{{"device":{{"id":"device-1","sourceId":"{machine_id}"}}}}"#);
    let responses = vec![
        (
            "POST /v1/sync/installations ".to_owned(),
            "503 Service Unavailable",
            "{}".to_owned(),
        ),
        (
            "POST /v1/sync/installations ".to_owned(),
            "201 Created",
            "{}".to_owned(),
        ),
        (
            "GET /v1/sync/machines?".to_owned(),
            "200 OK",
            machines.clone(),
        ),
        (
            "GET /v1/sync/machines?".to_owned(),
            "200 OK",
            machines.clone(),
        ),
        (
            format!("POST /v1/sync/machines/{machine_id}/attach "),
            "201 Created",
            device.clone(),
        ),
        (
            "POST /v1/sync/installations ".to_owned(),
            "201 Created",
            "{}".to_owned(),
        ),
        ("GET /v1/sync/machines?".to_owned(), "200 OK", machines),
        (
            format!("POST /v1/sync/machines/{machine_id}/attach "),
            "201 Created",
            device,
        ),
    ];
    let server = tokio::spawn(async move {
        for (path, status, body) in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut input = [0_u8; 8192];
            let count = stream.read(&mut input).await.unwrap();
            assert!(String::from_utf8_lossy(&input[..count]).starts_with(&path));
            let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let credentials: Arc<dyn CredentialStore> =
        Arc::new(TestCredentials(StdMutex::new(Some(OAuthTokens {
            access_token: "valid".into(),
            refresh_token: Some("refresh".into()),
            expires_at: i64::MAX,
        }))));
    let mut cloud = CloudClient::new(credentials.clone()).unwrap();
    cloud.config.api_url = url;
    let cloud = Arc::new(cloud);
    let manager = MachineManager::open_with_cloud(
        directory.path(),
        registry.clone(),
        credentials.clone(),
        cloud.clone(),
    )
    .unwrap();
    assert!(manager
        .headless_pairing_and_authorize(Some("GaggiMate".into()), false)
        .await
        .is_err());
    assert!(manager.active_engines().await.is_empty());
    // Saved OAuth credentials alone must not count as completed initialization.
    assert_eq!(
        manager
            .headless_pairing_and_authorize(Some("GaggiMate".into()), false)
            .await
            .unwrap(),
        super::HeadlessPairingState::Connected
    );
    assert!(manager.active_engines().await.is_empty());
    assert_eq!(
        manager.status_json().await["machines"],
        serde_json::json!([])
    );
    manager
        .connect_machine(machine_id, "192.168.1.45")
        .await
        .unwrap();
    assert_eq!(
        manager
            .headless_pairing_and_authorize(Some("GaggiMate".into()), true)
            .await
            .unwrap(),
        super::HeadlessPairingState::Connected
    );
    assert_eq!(
        manager.status_json().await["machines"][0]["machineId"],
        machine_id
    );
    drop(manager);

    let reopened =
        MachineManager::open_with_cloud(directory.path(), registry, credentials, cloud).unwrap();
    assert_eq!(
        reopened
            .headless_pairing_and_authorize(Some("GaggiMate".into()), false)
            .await
            .unwrap(),
        super::HeadlessPairingState::Connected
    );
    let status = reopened.status_json().await;
    assert_eq!(status["connected"], true);
    assert_eq!(status["machines"].as_array().unwrap().len(), 1);
    assert_eq!(status["machines"][0]["machineHost"], "192.168.1.45");
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[cfg(feature = "headless")]
#[tokio::test]
async fn headless_installation_approval_returns_approval_state_until_confirmed() {
    let installation_id = "22222222-2222-4222-8222-222222222222";
    let directory = tempfile::tempdir().unwrap();
    let registry = Arc::new(AppStore::open(&directory.path().join("sync.sqlite")).unwrap());
    registry
        .set_setting("installation_id", installation_id)
        .unwrap();
    registry
        .set_setting("account_reconcile_pending", "1")
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}", listener.local_addr().unwrap());
    let approval_url = format!(
        "{api_url}/account/sync/installations#approval={}",
        "a".repeat(48)
    );
    let approval_body = serde_json::json!({
        "approvalUrl": approval_url,
        "token": "b".repeat(64),
    })
    .to_string();
    let responses = vec![
        (
            "POST /v1/sync/installations ".to_owned(),
            "409 Conflict",
            r#"{"details":{"code":"SYNC_INSTALLATION_APPROVAL_REQUIRED"}}"#.to_owned(),
        ),
        (
            "POST /v1/sync/installation-approvals ".to_owned(),
            "201 Created",
            approval_body,
        ),
        (
            "POST /v1/sync/installation-approvals/status ".to_owned(),
            "200 OK",
            r#"{"approved":false}"#.to_owned(),
        ),
        (
            "POST /v1/sync/installation-approvals/status ".to_owned(),
            "200 OK",
            r#"{"approved":true}"#.to_owned(),
        ),
        (
            "POST /v1/sync/installations ".to_owned(),
            "201 Created",
            "{}".to_owned(),
        ),
        (
            "GET /v1/sync/machines?".to_owned(),
            "200 OK",
            r#"{"machines":[]}"#.to_owned(),
        ),
    ];
    let server = tokio::spawn(async move {
        for (path, status, body) in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut input = [0_u8; 8192];
            let count = stream.read(&mut input).await.unwrap();
            assert!(String::from_utf8_lossy(&input[..count]).starts_with(&path));
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let credentials: Arc<dyn CredentialStore> =
        Arc::new(TestCredentials(StdMutex::new(Some(OAuthTokens {
            access_token: "valid".into(),
            refresh_token: Some("refresh".into()),
            expires_at: i64::MAX,
        }))));
    let mut cloud = CloudClient::new(credentials.clone()).unwrap();
    cloud.config.api_url = api_url;
    let manager =
        MachineManager::open_with_cloud(directory.path(), registry, credentials, Arc::new(cloud))
            .unwrap();
    assert_eq!(
        manager
            .headless_pairing_and_authorize(None, false)
            .await
            .unwrap(),
        super::HeadlessPairingState::InstallationApproval(approval_url.clone())
    );
    assert_eq!(manager.status_json().await["connected"], false);
    assert_eq!(
        manager
            .headless_pairing_and_authorize(None, false)
            .await
            .unwrap(),
        super::HeadlessPairingState::InstallationApproval(approval_url)
    );
    assert_eq!(
        manager
            .headless_pairing_and_authorize(None, false)
            .await
            .unwrap(),
        super::HeadlessPairingState::Connected
    );
    assert_eq!(manager.status_json().await["connected"], true);
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn reconnect_waits_for_pending_detach_and_preserves_new_attachment() {
    let machine_id = "11111111-1111-4111-8111-111111111111";
    let installation_id = "22222222-2222-4222-8222-222222222222";
    let directory = tempfile::tempdir().expect("temporary directory");
    let registry = Arc::new(AppStore::open(&directory.path().join("sync.sqlite")).expect("store"));
    registry
        .set_setting("installation_id", installation_id)
        .expect("installation ID");
    registry
        .save_machine(&MachineRecord {
            id: machine_id.into(),
            name: "Office".into(),
            device_id: Some("old-device".into()),
            active: false,
            pending_detach: true,
            legacy_default: true,
        })
        .expect("pending removal");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener");
    let url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let (detach_started, detach_started_rx) = oneshot::channel();
    let (release_detach, release_detach_rx) = oneshot::channel();
    let observed = Arc::new(StdMutex::new(Vec::new()));
    let observed_server = observed.clone();
    let machine_id_server = machine_id.to_owned();
    let server = tokio::spawn(async move {
        let mut started = Some(detach_started);
        let mut release = Some(release_detach_rx);
        let mut handlers = Vec::new();
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().await.expect("request accepted");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 4096];
                let count = stream.read(&mut chunk).await.expect("request read");
                assert!(count > 0, "request ended before headers");
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|part| part == b"\r\n\r\n") {
                    break;
                }
            }
            let first_line = String::from_utf8_lossy(&request)
                .lines()
                .next()
                .expect("request line")
                .to_owned();
            observed_server
                .lock()
                .expect("request log")
                .push(first_line.clone());
            let machine_id = machine_id_server.clone();
            let wait_for_release = if first_line.starts_with("DELETE ") {
                started
                    .take()
                    .expect("one detach")
                    .send(())
                    .expect("detach signal");
                release.take()
            } else {
                None
            };
            handlers.push(tokio::spawn(async move {
                if let Some(wait_for_release) = wait_for_release {
                    wait_for_release.await.expect("detach released");
                }
                let (status, body) = if first_line.starts_with("DELETE ") {
                    ("204 No Content", String::new())
                } else if first_line.starts_with("GET ") {
                    (
                        "200 OK",
                        format!("{{\"machines\":[{{\"id\":\"{machine_id}\",\"name\":\"Office\",\"legacyDefault\":true}}]}}"),
                    )
                } else {
                    (
                        "200 OK",
                        format!("{{\"device\":{{\"id\":\"new-device\",\"sourceId\":\"{machine_id}\"}}}}"),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.expect("response written");
            }));
        }
        for handler in handlers {
            handler.await.expect("response task");
        }
    });

    let credentials: Arc<dyn CredentialStore> =
        Arc::new(TestCredentials(StdMutex::new(Some(OAuthTokens {
            access_token: "valid".into(),
            refresh_token: Some("refresh".into()),
            expires_at: i64::MAX,
        }))));
    let mut cloud = CloudClient::new(credentials.clone()).expect("cloud client");
    cloud.config.api_url = url;
    let manager = Arc::new(
        MachineManager::open_with_cloud(
            directory.path(),
            registry.clone(),
            credentials,
            Arc::new(cloud),
        )
        .expect("machine manager"),
    );

    let flush_manager = manager.clone();
    let flush = tokio::spawn(async move { flush_manager.flush_pending_detaches().await });
    timeout(Duration::from_secs(5), detach_started_rx)
        .await
        .expect("detach requested")
        .expect("detach signal");
    let connect_manager = manager.clone();
    let mut connect = tokio::spawn(async move {
        connect_manager
            .connect_machine(machine_id, "gaggimate.local")
            .await
    });
    assert!(
        timeout(Duration::from_millis(500), &mut connect)
            .await
            .is_err(),
        "reconnect must wait until the old server attachment is detached"
    );
    release_detach.send(()).expect("release detach");
    timeout(Duration::from_secs(5), flush)
        .await
        .expect("detach completed")
        .expect("detach task")
        .expect("detach succeeded");
    timeout(Duration::from_secs(5), connect)
        .await
        .expect("reconnect completed")
        .expect("reconnect task")
        .expect("reconnect succeeded");
    timeout(Duration::from_secs(5), server)
        .await
        .expect("server completed")
        .expect("server task");

    let machine = registry.machines().expect("machine registry").remove(0);
    assert!(machine.active);
    assert!(!machine.pending_detach);
    assert_eq!(machine.device_id.as_deref(), Some("new-device"));
    let requests = observed.lock().expect("request log");
    assert!(requests[0].starts_with("DELETE "));
    assert!(requests[1].starts_with("GET "));
    assert!(requests[2].starts_with("POST "));
}

#[tokio::test]
async fn account_disconnect_waits_for_in_flight_machine_work() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let registry = Arc::new(AppStore::open(&directory.path().join("sync.sqlite")).expect("store"));
    let credentials: Arc<dyn CredentialStore> =
        Arc::new(TestCredentials(StdMutex::new(Some(OAuthTokens {
            access_token: "valid".into(),
            refresh_token: Some("refresh".into()),
            expires_at: i64::MAX,
        }))));
    let manager = Arc::new(
        MachineManager::open(directory.path(), registry, credentials.clone()).expect("manager"),
    );
    let in_flight = manager.account_gate.read().await;
    let disconnect_manager = manager.clone();
    let mut disconnect = tokio::spawn(async move { disconnect_manager.disconnect_all().await });
    assert!(timeout(Duration::from_millis(20), &mut disconnect)
        .await
        .is_err());
    assert!(credentials.tokens().expect("tokens").is_some());
    drop(in_flight);
    let result = timeout(Duration::from_secs(1), disconnect)
        .await
        .expect("disconnect finished")
        .expect("disconnect task")
        .expect("disconnect succeeded");
    assert_eq!(result["credentialsRemoved"], true);
    assert!(credentials.tokens().expect("tokens").is_none());
}

#[tokio::test]
async fn each_machine_receives_and_persists_the_account_schedule() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let registry = Arc::new(AppStore::open(&directory.path().join("sync.sqlite")).expect("store"));
    let first_id = "11111111-1111-4111-8111-111111111111";
    let second_id = "22222222-2222-4222-8222-222222222222";
    registry
        .set_setting("device_id", "first-device")
        .expect("first device");
    for (id, name, device_id, legacy_default) in [
        (first_id, "Kitchen", "first-device", true),
        (second_id, "Office", "second-device", false),
    ] {
        registry
            .save_machine(&MachineRecord {
                id: id.into(),
                name: name.into(),
                device_id: Some(device_id.into()),
                active: true,
                pending_detach: false,
                legacy_default,
            })
            .expect("machine saved");
    }
    let credentials: Arc<dyn CredentialStore> =
        Arc::new(TestCredentials(StdMutex::new(Some(OAuthTokens {
            access_token: "valid".into(),
            refresh_token: Some("refresh".into()),
            expires_at: i64::MAX,
        }))));
    let manager = MachineManager::open(directory.path(), registry.clone(), credentials.clone())
        .expect("machine manager");
    let first = manager.engine(first_id).await.expect("first machine");
    let second = manager.engine(second_id).await.expect("second machine");
    first
        .apply_sync_interval_from_control_response(&serde_json::json!({
            "syncIntervalSeconds": 1200
        }))
        .expect("first schedule update");
    assert_eq!(first.sync_interval_seconds(), 1200);
    assert_eq!(second.sync_interval_seconds(), 30);
    second
        .apply_sync_interval_from_state(&serde_json::json!({
            "source": { "sync_interval_seconds": 1200 }
        }))
        .expect("second schedule update");
    assert_eq!(second.sync_interval_seconds(), 1200);

    drop(manager);
    let reopened = MachineManager::open(directory.path(), registry, credentials)
        .expect("reopened machine manager");
    assert_eq!(
        reopened
            .engine(first_id)
            .await
            .expect("first machine")
            .sync_interval_seconds(),
        1200
    );
    assert_eq!(
        reopened
            .engine(second_id)
            .await
            .expect("second machine")
            .sync_interval_seconds(),
        1200
    );
}

#[tokio::test]
async fn removing_a_machine_aborts_a_background_retry_holding_its_run_gate() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let registry = Arc::new(AppStore::open(&directory.path().join("sync.sqlite")).expect("store"));
    let machine_id = "11111111-1111-4111-8111-111111111111";
    registry
        .set_setting("device_id", "first-device")
        .expect("first device");
    registry
        .save_machine(&MachineRecord {
            id: machine_id.into(),
            name: "Kitchen".into(),
            device_id: Some("first-device".into()),
            active: true,
            pending_detach: false,
            legacy_default: true,
        })
        .expect("machine saved");
    let credentials: Arc<dyn CredentialStore> =
        Arc::new(TestCredentials(StdMutex::new(Some(OAuthTokens {
            access_token: "valid".into(),
            refresh_token: Some("refresh".into()),
            expires_at: i64::MAX,
        }))));
    let manager = Arc::new(
        MachineManager::open(directory.path(), registry.clone(), credentials).expect("manager"),
    );
    let gate = manager
        .run_gates
        .read()
        .await
        .get(machine_id)
        .cloned()
        .expect("machine run gate");
    let (started, running) = oneshot::channel::<()>();
    let (_keep_pending, pending) = oneshot::channel::<()>();
    let worker = tokio::spawn(async move {
        let _run = gate.lock().await;
        let _ = started.send(());
        let _ = pending.await;
    });
    assert!(manager.register_worker(machine_id, &worker).await);
    running.await.expect("background retry holds run gate");
    timeout(Duration::from_secs(1), manager.remove_machine(machine_id))
        .await
        .expect("removal does not wait for the retry delay")
        .expect("local removal");
    let outcome = timeout(Duration::from_secs(1), worker)
        .await
        .expect("worker stopped")
        .expect_err("worker must be aborted");
    assert!(outcome.is_cancelled());
    let machine = registry.machines().expect("machines").remove(0);
    assert!(!machine.active);
    assert!(machine.pending_detach);
}
