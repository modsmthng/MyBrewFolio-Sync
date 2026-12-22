use super::super::hash_value;
use super::{
    cloud_server, cloud_server_with_statuses, configure_test_cloud, connect_test_engine,
    gaggimate_server, gaggimate_server_with_history, gaggimate_server_with_statuses, sync_object,
    test_engine,
};
use crate::{local::GaggiMateClient, model::OAuthTokens};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

async fn one_cloud_response(status: &str, body: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("cloud listener");
    let address = listener.local_addr().expect("cloud address");
    let status = status.to_string();
    let body = body.to_string();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("cloud request");
        let mut request = [0_u8; 8_192];
        let _ = stream.read(&mut request).await.expect("cloud request read");
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("cloud response");
    });
    format!("http://{address}")
}

#[tokio::test]
async fn confirmed_auth_loss_clears_account_data_and_records_reconnect_reason() {
    for (response, expired, refresh_token, expected_code) in [
        (
            Some((
                "401 Unauthorized",
                r#"{"details":{"code":"SYNC_DEVICE_REVOKED"}}"#,
            )),
            false,
            Some("refresh"),
            "SYNC_DEVICE_REVOKED",
        ),
        (
            Some(("400 Bad Request", r#"{"error":"invalid_grant"}"#)),
            true,
            Some("refresh"),
            "SYNC_REAUTH_REQUIRED",
        ),
        (None, true, None, "SYNC_REAUTH_REQUIRED"),
    ] {
        let (mut engine, _directory) = test_engine();
        connect_test_engine(&engine);
        engine.status.write().await.connected = true;
        engine
            .store
            .queue(&sync_object("pending", 10))
            .expect("queued item");
        if let Some((status, body)) = response {
            let url = one_cloud_response(status, body).await;
            configure_test_cloud(&mut engine, &url);
        }
        if expired {
            engine
                .credentials
                .save_tokens(&OAuthTokens {
                    access_token: "expired".into(),
                    refresh_token: refresh_token.map(str::to_string),
                    expires_at: 0,
                })
                .expect("expired credentials");
        }

        assert!(engine.sync_once().await.is_err());
        assert_eq!(
            engine.status().await.last_error_code.as_deref(),
            Some(expected_code)
        );
        assert!(!engine.status().await.connected);
        assert_eq!(engine.store.pending_count().expect("queue count"), 0);
        assert!(engine.credentials.tokens().expect("tokens read").is_none());
        assert_eq!(
            engine
                .store
                .setting("reconnect_required_reason")
                .expect("reason read")
                .as_deref(),
            Some(expected_code)
        );
        let reopened =
            super::super::SyncEngine::open(engine.store.clone(), engine.credentials.clone())
                .expect("engine reopens");
        assert_eq!(
            reopened.status().await.last_error_code.as_deref(),
            Some(expected_code)
        );
    }
}

#[tokio::test]
async fn temporary_cloud_failure_keeps_account_data_and_credentials() {
    let (mut engine, _directory) = test_engine();
    connect_test_engine(&engine);
    engine.status.write().await.connected = true;
    engine
        .store
        .queue(&sync_object("pending", 10))
        .expect("queued item");
    let url = one_cloud_response(
        "503 Service Unavailable",
        r#"{"error":"temporarily unavailable"}"#,
    )
    .await;
    configure_test_cloud(&mut engine, &url);

    assert!(engine.sync_once().await.is_err());
    assert!(engine.status().await.connected);
    assert_eq!(engine.store.pending_count().expect("queue count"), 1);
    assert!(engine.credentials.tokens().expect("tokens read").is_some());
    assert!(engine
        .store
        .setting("reconnect_required_reason")
        .expect("reason read")
        .is_none());
}

#[tokio::test]
async fn initial_shot_queue_resumes_in_batches_after_a_temporary_upload_failure() {
    let (mut engine, _directory) = test_engine();
    connect_test_engine(&engine);
    let batch_size = super::super::MAX_SYNC_BATCH_ITEMS;
    let total_shots = 2 * batch_size + 3;
    let total_items = total_shots + 1; // One profile and no Notes to upload.
    let accepted = |count| {
        let results: Vec<_> = (0..count)
            .map(|index| json!({"index": index, "status": "created"}))
            .collect();
        json!({"results": results}).to_string()
    };
    let full_batch = accepted(batch_size);
    let last_batch = accepted(total_items % batch_size);
    let api_url = cloud_server_with_statuses(vec![
        ("200 OK", &full_batch),
        ("503 Service Unavailable", "{}"),
        ("200 OK", &full_batch),
        ("200 OK", &last_batch),
    ])
    .await;
    configure_test_cloud(&mut engine, &api_url);
    let (host, _requests) =
        gaggimate_server_with_history(json!({}), vec![], total_shots as u32).await;
    let local = GaggiMateClient::new(&host).expect("local client");
    let skipped = engine
        .queue_local_changes(&local, &json!({"items": []}))
        .await
        .unwrap();
    assert!(skipped.is_empty());
    let queued = engine.store.pending(total_items + 1).unwrap();
    assert_eq!(queued.len(), total_items);
    assert_eq!(
        queued.iter().filter(|item| item.kind == "shot").count(),
        total_shots
    );

    assert!(engine
        .flush_queue_with_progress("device-1", None)
        .await
        .is_err());
    assert_eq!(
        engine.store.pending_count().unwrap(),
        total_items - batch_size
    );
    assert_eq!(
        engine
            .flush_queue_with_progress("device-1", None)
            .await
            .unwrap(),
        (0, total_items - batch_size)
    );
    assert_eq!(engine.store.pending_count().unwrap(), 0);
}

#[tokio::test]
async fn missing_tokens_on_restart_require_reconnection_without_retaining_old_queue() {
    let (engine, _directory) = test_engine();
    connect_test_engine(&engine);
    engine
        .store
        .queue(&sync_object("pending", 10))
        .expect("queued item");
    engine.credentials.delete_tokens().expect("tokens removed");

    let reopened = super::super::SyncEngine::open(engine.store.clone(), engine.credentials.clone())
        .expect("engine reopens");
    assert!(!reopened.status().await.connected);
    assert_eq!(
        reopened.status().await.last_error_code.as_deref(),
        Some("SYNC_REAUTH_REQUIRED")
    );
    assert_eq!(engine.store.pending_count().expect("queue count"), 0);
    assert!(engine
        .store
        .setting("device_id")
        .expect("device read")
        .is_none());
}

#[tokio::test]
async fn updates_status_counts_and_notes_metadata_from_cloud_state() {
    let (engine, _directory) = test_engine();
    engine
            .update_from_cloud_state(&json!({
                "source": {
                    "initialSyncConfiguredAt": "2026-08-20T10:00:00Z",
                    "duplicatePolicy": "import_all",
                    "notesSyncStatus": "two_way",
                    "notesSyncTargetDeviceId": "target",
                    "notesSyncWriterDeviceId": "writer",
                    "lastSyncAt": "2026-08-20T11:00:00Z"
                },
                "items": [
                    { "kind": "profile", "present": true },
                    { "kind": "shot", "present": true },
                    { "kind": "notes", "present": true },
                    { "kind": "shot", "present": false, "conflict": true },
                    { "kind": "shot", "suppressed": true }
                ],
                "noteBackups": [
                    { "id": "backup", "slot": "latest", "itemCount": 2, "createdAt": "2026-08-20T09:00:00Z", "finalizedAt": null },
                    { "slot": "invalid" }
                ]
            }))
            .await;

    let status = engine.status().await;
    assert_eq!(status.profiles, 1);
    assert_eq!(status.shots, 1);
    assert_eq!(status.notes, 1);
    assert_eq!(status.conflicts, 1);
    assert_eq!(status.suppressed, 1);
    assert!(status.initial_sync_configured);
    assert_eq!(status.duplicate_policy, "import_all");
    assert_eq!(status.notes_sync_status, "two_way");
    assert_eq!(status.note_backups.len(), 1);
    assert_eq!(status.last_sync_at.as_deref(), Some("2026-08-20T11:00:00Z"));
}

#[tokio::test]
async fn changing_the_attachment_resets_only_its_prior_import_and_notes_status() {
    let (engine, _directory) = test_engine();
    engine.set_host("kitchen.local").await.unwrap();
    engine
        .set_machine_attachment("kitchen", "original")
        .await
        .unwrap();
    let state = json!({
        "source": { "initial_sync_configured_at": "2026-08-20T10:00:00Z",
                    "last_sync_at": "2026-08-20T11:00:00Z",
                    "notes_sync_status": "two_way", "notes_sync_writer_device_id": "original" },
        "items": [{ "kind": "shot" }]
    });
    engine.update_from_cloud_state(&state).await;
    engine
        .set_machine_attachment("kitchen", "original")
        .await
        .unwrap();
    assert!(engine.status().await.last_sync_at.is_some());
    engine
        .set_machine_attachment("kitchen", "rotated")
        .await
        .unwrap();
    let rotated = engine.status().await;
    assert_eq!(rotated.this_device_id.as_deref(), Some("rotated"));
    assert!(rotated.last_sync_at.is_none());
    assert_eq!(rotated.notes_sync_status, "one_way");

    engine.update_from_cloud_state(&state).await;
    engine.clear_local_account_data().await.unwrap();
    engine
        .set_machine_attachment("new-account-machine", "new")
        .await
        .unwrap();
    let fresh = engine.status().await;
    assert!(fresh.connected);
    assert_eq!(fresh.machine_host, "kitchen.local");
    assert_eq!(fresh.shots, 0);
    assert!(!fresh.initial_sync_configured);
    assert!(fresh.last_sync_at.is_none());
    assert!(fresh.notes_sync_writer_device_id.is_none());
}

#[tokio::test]
async fn diagnose_reports_queue_counts_and_actionable_guidance() {
    let (engine, _directory) = test_engine();
    engine
        .store
        .set_setting("device_id", "device")
        .expect("device saved");
    engine
        .store
        .queue(&sync_object("pending", 10))
        .expect("pending queued");
    engine
        .store
        .record_failure(None, "shot", "failed", "read", "not available")
        .expect("failure recorded");

    let report = engine.diagnose().await.expect("diagnostics");

    assert_eq!(report["queue"]["pending"], 1);
    assert_eq!(report["queue"]["failures"], 1);
    assert_eq!(report["issues"][0]["sourceKey"], "failed");
    assert_eq!(report["issues"][0]["reason"], "not available");
    let codes = report["guidance"]
        .as_array()
        .expect("guidance list")
        .iter()
        .filter_map(|item| item["code"].as_str())
        .collect::<Vec<_>>();
    assert!(codes.contains(&"ACCOUNT_NOT_CONNECTED"));
    assert!(codes.contains(&"PENDING_UPLOADS"));
    assert!(codes.contains(&"SYNC_FAILURES"));
}

#[tokio::test]
async fn diagnose_reports_the_latest_local_error_without_sensitive_data() {
    let (engine, _directory) = test_engine();
    {
        let mut status = engine.status.write().await;
        status.connected = true;
        status.machine_reachable = true;
        status.last_error =
            Some("The GaggiMate returned invalid data while reading Notes for shot 123".into());
        status.last_error_code = Some("GAGGIMATE_DATA_INVALID".into());
        status.last_error_at = Some("2026-09-18T14:30:00Z".into());
    }

    let report = engine.diagnose().await.expect("diagnostics");

    assert_eq!(
        report["connection"]["lastError"],
        "The GaggiMate returned invalid data while reading Notes for shot 123"
    );
    assert_eq!(
        report["connection"]["lastErrorCode"],
        "GAGGIMATE_DATA_INVALID"
    );
    assert_eq!(report["connection"]["lastErrorAt"], "2026-09-18T14:30:00Z");
    assert!(report["connection"]["machineReachable"]
        .as_bool()
        .expect("machine reachability"));
}

#[tokio::test]
async fn host_and_local_preferences_round_trip_without_network_access() {
    let (engine, _directory) = test_engine();
    engine.set_host("127.0.0.1:8088").await.expect("host saved");
    assert_eq!(engine.status().await.machine_host, "127.0.0.1:8088");
    engine
        .set_host("GaggiMate-Kitchen.local")
        .await
        .expect("custom hostname saved");
    assert!(engine.set_host("https://public.example").await.is_err());
    assert_eq!(
        engine.status().await.machine_host,
        "gaggimate-kitchen.local"
    );
    assert!(!engine.hide_app_icon().expect("default icon setting"));
    engine.set_hide_app_icon(true).expect("icon hidden");
    assert!(engine.hide_app_icon().expect("icon setting"));
    engine
        .dismiss_notes_sync_intro()
        .await
        .expect("intro dismissed");
    assert!(engine.status().await.notes_sync_intro_seen);
}

#[tokio::test]
async fn sync_once_reads_gaggimate_queues_all_item_kinds_and_flushes_the_batch() {
    let (mut engine, _directory) = test_engine();
    let api_url = cloud_server(vec![
            r#"{"source":{"initialSyncConfiguredAt":"2026-08-01T00:00:00Z"},"items":[]}"#,
            r#"{"operations":[]}"#,
            "{}", // Optional maintenance snapshot, including unsupported firmware.
            "{}",
            "{}",
            "{}",
            "{}",
            r#"{"results":[{"index":0,"status":"created"},{"index":1,"status":"created"},{"index":2,"status":"created"}]}"#,
            "{}",
            r#"{"operations":[]}"#,
            "{}",
            r#"{"source":{"initialSyncConfiguredAt":"2026-08-01T00:00:00Z","duplicatePolicy":"reuse_matching"},"items":[{"kind":"profile"},{"kind":"shot"},{"kind":"notes"}]}"#,
        ])
        .await;
    configure_test_cloud(&mut engine, &api_url);
    connect_test_engine(&engine);
    let host = gaggimate_server().await;
    let local = GaggiMateClient::new(&host).expect("local client");
    let v8_shot = local.shot(1).await.expect("v8 shot reads");
    assert_eq!(v8_shot["samples"][0]["t"], 300.0);
    assert_eq!(v8_shot["samples"][0]["ct"], 92.5);
    assert_eq!(v8_shot["samples"][0]["wp"], 12.3);

    engine
        .store
        .set_setting("machine_host", &host)
        .expect("host saved");
    {
        let mut status = engine.status.write().await;
        status.last_error = Some("An earlier local error".into());
        status.last_error_code = Some("GAGGIMATE_DATA_INVALID".into());
        status.last_error_at = Some("2026-09-18T14:30:00Z".into());
    }

    let skipped = engine
        .queue_local_changes(&local, &json!({ "items": [] }))
        .await
        .expect("v8 shot queues");
    assert!(skipped.is_empty());
    let queued = engine.store.pending(25).expect("queue reads");
    let queued_shot = queued
        .iter()
        .find(|object| object.kind == "shot")
        .expect("shot is queued");
    assert_eq!(queued_shot.data["samples"][0]["wp"], 12.3);
    assert_eq!(queued_shot.data["version"], 8);
    assert_eq!(
        queued_shot.data["samples"][0]["systemInfo"]["activeScaleConnected"],
        true
    );
    assert_eq!(
        queued_shot.data["samples"][0]["systemInfo"]["bluetoothScaleConnected"],
        false
    );
    assert_eq!(
        queued_shot.data["samples"][0]["systemInfo"]["phaseHasVolumetric"],
        true
    );

    engine.sync_once().await.expect("sync succeeds");

    let status = engine.status().await;
    assert!(status.machine_reachable);
    assert!(status.last_sync_at.is_some());
    assert!(status.last_error.is_none());
    assert!(status.last_error_code.is_none());
    assert!(status.last_error_at.is_none());
    assert_eq!((status.profiles, status.shots, status.notes), (1, 1, 1));
    assert_eq!(engine.store.pending_count().expect("empty queue"), 0);
    assert_eq!(engine.store.failure_count().expect("no failures"), 0);
}

#[tokio::test(start_paused = true)]
async fn brewing_defers_machine_reads_until_a_status_check_after_thirty_seconds() {
    // Keep virtual time under explicit control while the fixtures do real socket I/O.
    let clock = tokio::spawn(async {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
        }
    });
    let (mut engine, _directory) = test_engine();
    let (mut other, _other_directory) = test_engine();
    let response = r#"{"firstSyncPhases":1,"source":{"initialSyncConfiguredAt":"2026-08-01T00:00:00Z"},"items":[],"operations":[],"results":[{"index":0,"status":"created"},{"index":1,"status":"created"},{"index":2,"status":"created"}]}"#;
    let api_url = cloud_server(vec![response; 40]).await;
    configure_test_cloud(&mut engine, &api_url);
    connect_test_engine(&engine);
    connect_test_engine(&other);
    other.cloud = engine.cloud.clone();

    let (host, mut machine_requests) = gaggimate_server_with_statuses(
        json!({"text":"brew note"}),
        vec![
            Some(json!({"a":1,"s":"infusion"})),
            Some(json!({"a":1,"s":"brew"})),
            None,
            Some(json!({"a":0,"s":"brew"})),
        ],
    )
    .await;
    engine.set_host(&host).await.expect("brew machine host");
    let (other_host, mut other_requests) =
        gaggimate_server_with_statuses(json!({"text":"other note"}), vec![None]).await;
    other
        .set_host(&other_host)
        .await
        .expect("other machine host");

    // Reserve one of the two shared slots. The other machine can sync only if
    // the brewing machine releases the remaining slot while it waits.
    let _occupied_slot = engine.cloud.full_sync_slot().await;
    let sync = engine.sync_with_retries();
    let scenario = async {
        assert_eq!(machine_requests.recv().await.as_deref(), Some("status"));
        // Account operations can take the machine locks during the wait, and
        // a second sync request shares the existing deadline.
        drop(engine.pause_operations().await);
        assert!(matches!(
            engine.sync_until_deferred(false).await.expect("pending sync"),
            super::super::SyncAttempt::WaitingForBrew(at)
                if at == tokio::time::Instant::now() + Duration::from_secs(30)
        ));
        assert_eq!(
            engine.status().await.sync_progress.unwrap().phase,
            crate::model::SyncProgressPhase::WaitingForBrew
        );
        tokio::time::advance(Duration::from_secs(29)).await;
        other
            .sync_once()
            .await
            .expect("other machine syncs without live status");
        assert!(std::iter::from_fn(|| other_requests.try_recv().ok())
            .any(|path| path == "/api/history/index.bin"));
        assert!(other.status().await.last_sync_at.is_some());
        assert!(machine_requests.try_recv().is_err());
        let status = engine.status().await;
        assert!(status.machine_reachable);
        assert!(status.last_sync_at.is_none());
        assert!(status.last_error.is_none());

        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..2 {
            assert_eq!(machine_requests.recv().await.as_deref(), Some("status"));
            drop(engine.pause_operations().await);
            tokio::time::advance(Duration::from_secs(29)).await;
            assert!(machine_requests.try_recv().is_err());
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert_eq!(machine_requests.recv().await.as_deref(), Some("status"));
        while let Some(path) = machine_requests.recv().await {
            if path == "/api/history/index.bin" {
                break;
            }
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(95), async {
        tokio::join!(sync, scenario)
    })
    .await
    .expect("brew wait and both syncs complete within the simulated time");
    result.expect("original sync resumes after brewing");
    assert!(engine.status().await.last_sync_at.is_some());
    clock.abort();
}

#[tokio::test]
async fn browser_and_device_pairing_register_the_same_connected_installation() {
    let (mut engine, _directory) = test_engine();
    engine
        .store
        .set_setting("reconnect_required_reason", "SYNC_REAUTH_REQUIRED")
        .expect("reconnect reason saved");
    let api_url = cloud_server(vec![
            r#"{"access_token":"browser-access","refresh_token":"browser-refresh","expires_in":3600}"#,
            r#"{"device":{"id":"desktop-device","sourceId":"desktop-source"}}"#,
            r#"{"requestId":"request-1","userCode":"ABCD-1234","verificationUri":"https://example.test/pair","pollToken":"poll-token","expiresIn":600}"#,
            r#"{"status":"authorized","authorizationCode":"device-code"}"#,
            r#"{"access_token":"device-access","refresh_token":"device-refresh","expires_in":3600}"#,
            r#"{"device":{"id":"headless-device","sourceId":"headless-source"}}"#,
        ])
        .await;
    configure_test_cloud(&mut engine, &api_url);

    let browser_url = engine.begin_oauth().await.expect("browser OAuth starts");
    let state = browser_url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .expect("OAuth state");
    engine
        .complete_oauth(&format!(
            "mybrewfolio-sync://oauth/callback?code=browser-code&state={state}"
        ))
        .await
        .expect("browser OAuth completes");
    assert_eq!(
        engine.status().await.this_device_id.as_deref(),
        Some("desktop-device")
    );
    assert!(engine
        .store
        .setting("reconnect_required_reason")
        .expect("reason read")
        .is_none());

    let pairing = engine.begin_device_oauth().await.expect("pairing starts");
    assert_eq!(pairing.user_code, "ABCD-1234");
    assert!(engine.poll_device_oauth().await.expect("pairing completes"));
    assert_eq!(
        engine.status().await.this_device_id.as_deref(),
        Some("headless-device")
    );
    assert!(engine
        .credentials
        .pending_device_authorization()
        .expect("pairing state read")
        .is_none());
}

#[tokio::test]
async fn session_only_oauth_leaves_machine_selection_to_the_manager() {
    let (mut browser, _browser_directory) = test_engine();
    let browser_url = cloud_server(vec![
        r#"{"access_token":"browser-access","refresh_token":"browser-refresh","expires_in":3600}"#,
    ])
    .await;
    configure_test_cloud(&mut browser, &browser_url);
    let previous_login = browser.begin_oauth().await.expect("previous login starts");
    let previous_state = previous_login
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .expect("previous OAuth state");
    let login_url = browser.begin_oauth().await.expect("browser OAuth starts");
    let state = login_url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .expect("OAuth state");
    let previous_callback =
        format!("mybrewfolio-sync://oauth/callback?code=previous-code&state={previous_state}");
    assert!(
        !browser
            .matches_pending_oauth_callback(&previous_callback)
            .await
    );
    assert!(browser
        .claim_oauth_callback(&previous_callback)
        .await
        .unwrap()
        .is_none());

    browser
        .complete_oauth_session(&format!(
            "mybrewfolio-sync://oauth/callback?code=browser-code&state={state}"
        ))
        .await
        .expect("browser account authorization completes");
    assert!(browser.credentials.tokens().expect("tokens read").is_some());
    assert!(browser
        .store
        .setting("source_id")
        .expect("source read")
        .is_none());
    assert!(browser
        .store
        .setting("device_id")
        .expect("device read")
        .is_none());
    assert!(!browser.status().await.connected);

    let (mut headless, _headless_directory) = test_engine();
    let headless_url = cloud_server(vec![
        r#"{"requestId":"request-1","userCode":"ABCD-1234","verificationUri":"https://example.test/pair","pollToken":"poll-token","expiresIn":600}"#,
        r#"{"status":"authorized","authorizationCode":"device-code"}"#,
        r#"{"access_token":"device-access","refresh_token":"device-refresh","expires_in":3600}"#,
    ]).await;
    configure_test_cloud(&mut headless, &headless_url);
    headless
        .begin_device_oauth()
        .await
        .expect("device OAuth starts");
    assert!(headless
        .poll_device_oauth_session()
        .await
        .expect("account authorization completes"));
    assert!(headless
        .credentials
        .tokens()
        .expect("tokens read")
        .is_some());
    assert!(headless
        .store
        .setting("source_id")
        .expect("source read")
        .is_none());
    assert!(headless
        .store
        .setting("device_id")
        .expect("device read")
        .is_none());
    assert!(!headless.status().await.connected);
}

#[tokio::test]
async fn oauth_registration_clears_old_account_uploads_but_preserves_same_account_uploads() {
    for (registered_source, expected_pending) in [("account-b-source", 0), ("account-a-source", 1)]
    {
        let (mut engine, _directory) = test_engine();
        let api_url = cloud_server(vec![
            r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#,
            &format!(r#"{{"device":{{"id":"new-device","sourceId":"{registered_source}"}}}}"#),
        ])
        .await;
        configure_test_cloud(&mut engine, &api_url);
        engine
            .store
            .set_setting("installation_id", "existing-installation")
            .expect("installation ID saved");
        engine
            .store
            .set_setting("source_id", "account-a-source")
            .expect("previous account source saved");
        engine
            .store
            .set_setting("device_id", "old-device")
            .expect("previous device saved");
        engine
            .store
            .set_setting("machine_host", "gaggimate.local")
            .expect("local host saved");
        engine
            .store
            .set_setting("last_profile_scan", "old-scan")
            .expect("old scan state saved");
        let old_upload = sync_object("old-account-shot", 10);
        engine.store.queue(&old_upload).expect("old upload queued");
        engine
            .store
            .record_failure(
                Some(&old_upload),
                "shot",
                "old-account-shot",
                "upload",
                "offline",
            )
            .expect("old retry saved");

        let browser_url = engine.begin_oauth().await.expect("OAuth starts");
        let state = browser_url
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.into_owned())
            .expect("OAuth state");
        engine
            .complete_oauth(&format!(
                "mybrewfolio-sync://oauth/callback?code=new-code&state={state}"
            ))
            .await
            .expect("new OAuth registration completes");

        // These checks run before any sync call. Account B must never receive
        // account A's queued shot or retry metadata.
        assert_eq!(
            engine.store.pending_count().expect("queue count"),
            expected_pending
        );
        assert_eq!(
            engine.store.failure_count().expect("retry count"),
            expected_pending
        );
        assert_eq!(
            engine
                .store
                .setting("last_profile_scan")
                .expect("scan state read")
                .as_deref(),
            (expected_pending == 1).then_some("old-scan")
        );
        assert_eq!(
            engine
                .store
                .setting("source_id")
                .expect("source read")
                .as_deref(),
            Some(registered_source)
        );
        assert_eq!(
            engine
                .store
                .setting("device_id")
                .expect("device read")
                .as_deref(),
            Some("new-device")
        );
        assert_eq!(
            engine
                .store
                .setting("installation_id")
                .expect("installation read")
                .as_deref(),
            Some("existing-installation")
        );
        assert_eq!(
            engine
                .store
                .setting("machine_host")
                .expect("local host read")
                .as_deref(),
            Some("gaggimate.local")
        );
        assert_eq!(
            engine
                .credentials
                .tokens()
                .expect("new account tokens read")
                .expect("new account tokens present")
                .access_token,
            "new-access"
        );
    }
}

#[tokio::test]
async fn settings_and_resync_refresh_cloud_state_and_reset_stale_queue_data() {
    let (mut engine, _directory) = test_engine();
    let api_url = cloud_server(vec![
            "{}",
            r#"{"source":{"initialSyncConfiguredAt":"2026-08-01T00:00:00Z","duplicatePolicy":"import_all"},"items":[]}"#,
            r#"{"restored":1,"merged":0}"#,
            r#"{"source":{"initialSyncConfiguredAt":"2026-08-01T00:00:00Z"},"items":[]}"#,
        ])
        .await;
    configure_test_cloud(&mut engine, &api_url);
    connect_test_engine(&engine);
    engine
        .store
        .set_setting("shot_fingerprint_v2:1:2", "old")
        .expect("fingerprint saved");
    engine
        .store
        .queue(&sync_object("pending", 10))
        .expect("pending queued");

    engine.configure_sync(false).await.expect("settings saved");
    assert_eq!(engine.status().await.duplicate_policy, "import_all");
    let applied = engine
        .apply_resync(json!({ "restoreItemIds": ["restore-1"] }))
        .await
        .expect("resync applied");

    assert_eq!(applied["restored"], 1);
    assert_eq!(engine.store.pending_count().expect("queue reset"), 0);
    assert!(engine
        .store
        .setting("shot_fingerprint_v2:1:2")
        .expect("fingerprint read")
        .is_none());
}

#[tokio::test]
async fn notes_backup_and_resync_preview_use_the_current_local_inventory() {
    let (mut engine, _directory) = test_engine();
    let api_url = cloud_server(vec![
        r#"{"backup":{"id":"backup-1"}}"#,
        "{}",
        "{}",
        r#"{"source":{},"items":[]}"#,
        r#"{"restoreItems":[{"kind":"shot","sourceKey":"1:1735689600"}],"duplicates":[]}"#,
    ])
    .await;
    configure_test_cloud(&mut engine, &api_url);
    connect_test_engine(&engine);
    engine
        .store
        .set_setting("machine_host", &gaggimate_server().await)
        .expect("host saved");

    let backup_id = engine
        .create_latest_notes_backup()
        .await
        .expect("backup created");
    let preview = engine.resync_preview().await.expect("resync preview");

    assert_eq!(backup_id, "backup-1");
    assert_eq!(preview["restoreItems"][0]["sourceKey"], "1:1735689600");
}

#[cfg(feature = "headless")]
#[tokio::test]
async fn headless_activation_uses_fresh_status_and_never_takes_over_another_writer() {
    for (mode, device, expected) in [
        ("two_way", "device-1", "already"),
        ("two_way", "another-device", "another installation"),
        (
            "activation_pending",
            "another-device",
            "another installation",
        ),
        ("unknown", "device-1", "valid Notes Sync status"),
    ] {
        let (mut engine, _directory) = test_engine();
        connect_test_engine(&engine);
        engine.status.write().await.connected = true;
        let body = json!({"source": {"notes_sync_status": mode,
                "notes_sync_writer_device_id": device, "notes_sync_target_device_id": device}})
        .to_string();
        // Exactly one read is served. No request/backup endpoints are available.
        let api_url = cloud_server(vec![&body]).await;
        configure_test_cloud(&mut engine, &api_url);
        assert_eq!(engine.status().await.notes_sync_status, "one_way");
        let result = engine.prepare_headless_notes_activation().await;
        if expected == "already" {
            assert_eq!(result.unwrap(), json!({"alreadyEnabled": true}));
        } else {
            assert!(result.unwrap_err().contains(expected));
        }
    }
    let (engine, _directory) = test_engine();
    assert!(engine
        .prepare_headless_notes_activation()
        .await
        .unwrap_err()
        .contains("Connect this installation"));
}

#[cfg(feature = "headless")]
#[tokio::test]
async fn headless_activation_prepares_backup_and_confirms_only_its_pending_assignment() {
    let (mut engine, _directory) = test_engine();
    connect_test_engine(&engine);
    engine.status.write().await.connected = true;
    engine
        .store
        .set_setting("machine_host", &gaggimate_server().await)
        .unwrap();
    let api_url = cloud_server(vec![
            r#"{"source":{"notes_sync_status":"one_way"}}"#,
            "{}", r#"{"backup":{"id":"activation-backup"}}"#, "{}", "{}",
            r#"{"items":[]}"#,
            r#"{"source":{"notes_sync_status":"activation_pending","notes_sync_target_device_id":"device-1"}}"#,
            r#"{"status":"two_way"}"#,
            r#"{"source":{"notes_sync_status":"two_way","notes_sync_writer_device_id":"device-1"}}"#,
        ]).await;
    configure_test_cloud(&mut engine, &api_url);
    let preview = engine.prepare_headless_notes_activation().await.unwrap();
    assert_eq!(preview["backupId"], "activation-backup");
    assert_eq!(
        engine
            .activate_headless_notes("activation-backup", json!([]))
            .await
            .unwrap()["status"],
        "two_way"
    );

    let api_url = cloud_server(vec![r#"{"source":{"notes_sync_status":"activation_pending","notes_sync_target_device_id":"another-device"}}"#]).await;
    configure_test_cloud(&mut engine, &api_url);
    assert!(engine
        .activate_headless_notes("activation-backup", json!([]))
        .await
        .unwrap_err()
        .contains("no longer assigned"));
}

#[tokio::test]
async fn notes_activation_and_restore_preserve_the_verified_machine_content() {
    let (mut engine, _directory) = test_engine();
    let source_key = "1:1735689600";
    let notes = json!({ "text": "dial in finer" });
    let notes_hash = hash_value(&notes);
    let api_url = cloud_server(vec![
        "{}",
        r#"{"backup":{"id":"activation-backup"}}"#,
        "{}",
        "{}",
        r#"{"items":[{"sourceKey":"1:1735689600","differs":true}]}"#,
    ])
    .await;
    configure_test_cloud(&mut engine, &api_url);
    connect_test_engine(&engine);
    engine
        .store
        .set_setting("machine_host", &gaggimate_server().await)
        .expect("host saved");

    let activation = engine
        .begin_two_way_notes_activation()
        .await
        .expect("activation preview");

    assert_eq!(activation["backupId"], "activation-backup");
    assert!(engine.status().await.notes_sync_intro_seen);

    let (mut restore_engine, _directory) = test_engine();
    let restore_api = cloud_server(vec![
            r#"{"backup":{"id":"latest-backup"}}"#,
            "{}",
            "{}",
            &format!(
                r#"{{"items":[{{"sourceKey":"{source_key}","notes":{notes},"notesHash":"{notes_hash}"}}]}}"#
            ),
            r#"{"applied":1}"#,
        ])
        .await;
    configure_test_cloud(&mut restore_engine, &restore_api);
    connect_test_engine(&restore_engine);
    restore_engine
        .store
        .set_setting("machine_host", &gaggimate_server().await)
        .expect("host saved");

    let restored = restore_engine
        .restore_notes_backup("selected-backup", &[source_key.into()])
        .await
        .expect("notes restored");

    assert_eq!(restored, json!({ "applied": 1, "skipped": 0 }));
}

#[tokio::test]
async fn outbound_notes_report_conflicts_and_successful_machine_writes() {
    let (mut engine, _directory) = test_engine();
    let current_notes = json!({ "text": "dial in finer" });
    let api_url = cloud_server(vec![
            &format!(
                r#"{{"operations":[
                    {{"id":"conflict","leaseToken":"lease-1","sourceKey":"1:1735689600","baseSourceHash":"not-current","desiredNotes":{{}}}},
                    {{"id":"apply","leaseToken":"lease-2","sourceKey":"1:1735689600","baseSourceHash":"{}","desiredNotes":{{"text":"new note"}}}}
                ]}}"#,
                hash_value(&current_notes)
            ),
            "{}",
            "{}",
        ])
        .await;
    configure_test_cloud(&mut engine, &api_url);
    connect_test_engine(&engine);
    let local = GaggiMateClient::new(&gaggimate_server().await).expect("local client");

    engine
        .process_outbound_notes(&local, "device-1")
        .await
        .expect("outbound operations processed");
    let issues = engine.store.failures().expect("write issues");
    assert!(issues.iter().any(|issue| {
        issue.kind == "notes"
            && issue.stage == "write"
            && issue.reason
                == "GaggiMate did not confirm the Notes update. Sync will retry automatically."
    }));
}

#[tokio::test]
async fn disconnect_always_clears_local_account_data_when_the_server_is_unavailable() {
    let (mut engine, _directory) = test_engine();
    Arc::get_mut(&mut engine.cloud)
        .expect("exclusive test cloud")
        .config
        .api_url = "http://127.0.0.1:1".into();
    engine
        .store
        .set_setting("device_id", "device-1")
        .expect("device saved");
    engine
        .store
        .set_setting("source_id", "source-1")
        .expect("source saved");
    engine
        .store
        .queue(&sync_object("pending", 10))
        .expect("pending queued");
    engine
        .credentials
        .save_tokens(&OAuthTokens {
            access_token: "valid-access".into(),
            refresh_token: None,
            expires_at: i64::MAX,
        })
        .expect("token saved");

    let result = engine.disconnect().await.expect("disconnect succeeds");

    assert_eq!(result["serverRevoked"], false);
    assert_eq!(result["credentialsRemoved"], true);
    assert!(!engine.status().await.connected);
    assert!(engine
        .store
        .setting("device_id")
        .expect("device read")
        .is_none());
    assert_eq!(engine.store.pending_count().expect("queue read"), 0);
    assert!(engine.credentials.tokens().expect("tokens read").is_none());
}
