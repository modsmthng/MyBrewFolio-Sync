use serde_json::{json, Value};

use crate::{
    cloud::CloudError, local::GaggiMateClient, profile_image::device_image, store::BridgeCompletion,
};

use super::{
    profile_action_results, profile_favorite_count, profile_fetch_operation,
    profile_install_operation, profile_install_preview_operation, profile_inventory_operation,
    profile_store_issue_source_key, profile_store_public_error_message, saved_profile_hash,
    EngineError, SyncEngine, PROFILE_CONFIRMATION_CHANGED,
};

enum ProfileConfirmationStep {
    Verify,
    Cover(Vec<u8>),
    Favorite,
    Select,
}

impl SyncEngine {
    pub(super) async fn execute_profile_store_operation(
        &self,
        local: &GaggiMateClient,
        operation_type: &str,
        payload: &Value,
    ) -> Result<Value, (&'static str, String)> {
        match operation_type {
            "profile_inventory" => profile_inventory_operation(local).await,
            "profile_fetch" => profile_fetch_operation(local, payload).await,
            "profile_install_preview" => profile_install_preview_operation(local, payload).await,
            "profile_install" => profile_install_operation(local, payload).await,
            _ => Err((
                "UNSUPPORTED_OPERATION",
                "This Profile Store operation is not supported".into(),
            )),
        }
    }

    pub(super) async fn flush_profile_store_completions(
        &self,
        local: &GaggiMateClient,
        device_id: &str,
    ) -> Result<(), EngineError> {
        for completion in self.store.bridge_completions(8)? {
            let Some(payload) = self
                .profile_store_completion_payload(local, device_id, &completion)
                .await?
            else {
                continue;
            };
            match self
                .cloud
                .complete_profile_store_operation(device_id, &completion.operation_id, payload)
                .await
            {
                Ok(result) if result["leaseReplaced"] == true => continue,
                Ok(_) => self
                    .store
                    .remove_bridge_completion(&completion.operation_id)?,
                Err(CloudError::Unreachable) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(super) async fn profile_store_completion_payload(
        &self,
        local: &GaggiMateClient,
        device_id: &str,
        completion: &BridgeCompletion,
    ) -> Result<Option<Value>, EngineError> {
        if !completion
            .payload
            .get("profileStoreConfirmationPending")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(Some(completion.payload.clone()));
        }
        let pending = &completion.payload;
        let save_result = |payload: Value| {
            self.store.queue_bridge_completion(
                &completion.operation_id,
                &completion.lease_token,
                &payload,
            )?;
            Ok(Some(payload))
        };
        let failure = || save_result(failed_profile_confirmation(&completion.lease_token));
        let Some(profile_id) = pending["profileId"].as_str().filter(|id| !id.is_empty()) else {
            return failure();
        };
        let configured_host = self
            .store
            .setting("machine_host")?
            .unwrap_or_else(|| "gaggimate.local".into());
        if pending["deviceId"].as_str() != Some(device_id)
            || pending["machineEndpoint"]
                .as_str()
                .and_then(|endpoint| endpoint.parse().ok())
                != Some(local.endpoint())
            || !local.matches_host(&configured_host)
            || pending["profileHash"].as_str().is_none()
        {
            return failure();
        }
        let image_failed = |message: &str| {
            self.store
                .record_failure(None, "profile", profile_id, "store", message)?;
            save_result(json!({
                "leaseToken": completion.lease_token,
                "status": "failed",
                "errorCode": "PROFILE_IMAGE_UPLOAD_FAILED",
                "errorMessage": profile_store_public_error_message("PROFILE_IMAGE_UPLOAD_FAILED", message),
            }))
        };
        let mut steps = Vec::new();
        match device_image(pending.get("image").filter(|image| !image.is_null())) {
            Ok(Some(image)) => steps.push(ProfileConfirmationStep::Cover(image)),
            Ok(None) => {}
            Err(error) => return image_failed(error),
        }
        if pending["favorite"] == true {
            steps.push(ProfileConfirmationStep::Favorite);
        }
        if pending["selected"] == true {
            steps.push(ProfileConfirmationStep::Select);
        }
        if steps.is_empty() {
            steps.push(ProfileConfirmationStep::Verify);
        }
        let mut favorite = None;
        let mut selected = None;
        for step in steps {
            let confirmed = match local.load_profile(profile_id).await {
                Ok(value) => value,
                // The save was acknowledged. A temporarily unavailable machine stays pending.
                Err(_) => return Ok(None),
            };
            if pending["profileHash"].as_str() != Some(saved_profile_hash(&confirmed).as_str()) {
                return failure();
            }
            match self
                .cloud
                .renew_profile_store_installation(
                    device_id,
                    &completion.operation_id,
                    &completion.lease_token,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => return failure(),
                Err(CloudError::Unreachable) => return Ok(None),
                Err(error) => return Err(error.into()),
            }
            match step {
                ProfileConfirmationStep::Verify => {}
                ProfileConfirmationStep::Cover(image) => {
                    if let Err(error) = local.upload_profile_image(profile_id, image).await {
                        return image_failed(&error.to_string());
                    }
                }
                ProfileConfirmationStep::Favorite => {
                    favorite = Some(local.favorite_profile(profile_id).await)
                }
                ProfileConfirmationStep::Select => {
                    selected = Some(local.select_profile(profile_id).await)
                }
            }
        }
        let (action_failures, favorite_applied, selected_applied, favorite_limit_reached) =
            profile_action_results(favorite, selected);
        let favorite_count =
            profile_favorite_count(&local.profile_inventory().await.unwrap_or_default());
        save_result(json!({
            "leaseToken": completion.lease_token,
            "status": "completed",
            "result": {
                "installed": true,
                "alreadyInstalled": false,
                "profileId": profile_id,
                "favoriteApplied": favorite_applied,
                "favoriteLimitReached": favorite_limit_reached,
                "selectedApplied": selected_applied,
                "favoriteCount": favorite_count,
                "actionFailures": action_failures,
            },
        }))
    }

    pub(super) async fn process_profile_store_operations(
        &self,
        local: &GaggiMateClient,
        device_id: &str,
        wait_seconds: u8,
    ) -> Result<(), EngineError> {
        // A foreground sync can keep importing while the dedicated worker long polls.
        let _claim = if wait_seconds == 0 {
            let Ok(claim) = self.profile_store_claim_lock.try_lock() else {
                return Ok(());
            };
            claim
        } else {
            self.profile_store_claim_lock.lock().await
        };
        {
            let _guard = self.profile_store_lock.lock().await;
            self.flush_profile_store_completions(local, device_id)
                .await?;
        }
        let claim = self
            .cloud
            .claim_profile_store_operations(device_id, wait_seconds)
            .await?;
        let operations = claim
            .get("operations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if operations.is_empty() {
            return Ok(());
        }
        let _guard = self.profile_store_lock.lock().await;
        let configured_host = self
            .store
            .setting("machine_host")?
            .unwrap_or_else(|| "gaggimate.local".into());
        if !local.matches_host(&configured_host) {
            return Ok(());
        }
        for operation in &operations {
            let Some(operation_id) = operation.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(operation_type) = operation.get("type").and_then(Value::as_str) else {
                continue;
            };
            let Some(lease_token) = operation.get("leaseToken").and_then(Value::as_str) else {
                continue;
            };
            if let Some(pending) = self.store.bridge_completion(operation_id)? {
                // Re-claiming an operation resumes its saved action or acknowledgement.
                let mut payload = pending.payload;
                if payload.is_object() {
                    payload["leaseToken"] = json!(lease_token);
                } else {
                    payload = failed_profile_confirmation(lease_token);
                }
                self.store
                    .queue_bridge_completion(operation_id, lease_token, &payload)?;
                continue;
            }
            let payload = operation
                .get("payload")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let completion = match self
                .execute_profile_store_operation(local, operation_type, &payload)
                .await
            {
                Ok(mut pending) if pending["profileStoreConfirmationPending"] == true => {
                    pending["deviceId"] = json!(device_id);
                    pending
                }
                Ok(result) => json!({
                    "leaseToken": lease_token,
                    "status": "completed",
                    "result": result,
                }),
                Err((code, message)) => {
                    if matches!(
                        code,
                        "GAGGIMATE_UNREACHABLE"
                            | "GAGGIMATE_DATA_INVALID"
                            | "GAGGIMATE_HOST_INVALID"
                            | "GAGGIMATE_SHOT_FORMAT_UNSUPPORTED"
                            | "PROFILE_LOAD_FAILED"
                            | "PROFILE_SAVE_FAILED"
                            | "PROFILE_IMAGE_UPLOAD_FAILED"
                    ) {
                        let source_key = profile_store_issue_source_key(&payload);
                        self.store.record_failure(
                            None,
                            "profile",
                            &source_key,
                            "store",
                            &message,
                        )?;
                    }
                    json!({
                        "leaseToken": lease_token,
                        "status": "failed",
                        "errorCode": code,
                        "errorMessage": profile_store_public_error_message(code, &message),
                    })
                }
            };
            self.store
                .queue_bridge_completion(operation_id, lease_token, &completion)?;
        }
        self.flush_profile_store_completions(local, device_id)
            .await?;
        Ok(())
    }

    pub async fn wait_for_profile_store_operations(&self) -> Result<(), EngineError> {
        let device_id = self
            .store
            .setting("device_id")?
            .ok_or(CloudError::Revoked)?;
        let host = self
            .store
            .setting("machine_host")?
            .unwrap_or_else(|| "gaggimate.local".into());
        let local = GaggiMateClient::new(&host)?;
        self.process_profile_store_operations(&local, &device_id, 25)
            .await
    }
}

fn failed_profile_confirmation(lease_token: &str) -> Value {
    json!({
        "leaseToken": lease_token,
        "status": "failed",
        "errorCode": PROFILE_CONFIRMATION_CHANGED.0,
        "errorMessage": PROFILE_CONFIRMATION_CHANGED.1,
    })
}
