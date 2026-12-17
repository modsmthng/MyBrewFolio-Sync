use chrono::Utc;
use uuid::Uuid;

use crate::{
    cloud::{
        CloudError, DesktopOAuthCallback, DeviceAuthorizationInfo, PendingDeviceAuthorization,
        PendingOAuth,
    },
    store::StoreError,
};

use super::{
    installation_name, platform, EngineError, SyncEngine, TWO_WAY_NOTES_PROTOCOL_ANNOUNCED_SETTING,
    TWO_WAY_NOTES_PROTOCOL_VERSION,
};

pub(crate) struct ClaimedDesktopOAuth {
    code: String,
    pending: PendingOAuth,
}

impl SyncEngine {
    pub(crate) async fn clear_pending_oauth(&self) {
        self.pending_oauth.lock().await.take();
        self.cloud.clear_installation_approval().await;
    }

    pub async fn begin_oauth(&self) -> Result<url::Url, EngineError> {
        self.cloud.clear_installation_approval().await;
        let (url, pending) = self.cloud.authorization()?;
        *self.pending_oauth.lock().await = Some(pending);
        Ok(url)
    }

    pub async fn complete_oauth(&self, callback: &str) -> Result<(), EngineError> {
        self.complete_oauth_session(callback).await?;
        self.register_connected_device().await
    }

    /// Finish account authorization without choosing a machine. New desktop
    /// installations select or create a machine only after seeing this account's
    /// existing machine list.
    pub async fn complete_oauth_session(&self, callback: &str) -> Result<(), EngineError> {
        let authorization = self
            .claim_oauth_callback(callback)
            .await?
            .ok_or(EngineError::OAuthState)?;
        self.exchange_oauth_callback(authorization).await
    }

    pub(crate) async fn matches_pending_oauth_callback(&self, callback: &str) -> bool {
        self.pending_oauth
            .lock()
            .await
            .as_ref()
            .is_some_and(|pending| {
                self.cloud
                    .desktop_oauth_callback(callback, pending)
                    .is_some()
            })
    }

    pub(crate) async fn claim_oauth_callback(
        &self,
        callback: &str,
    ) -> Result<Option<ClaimedDesktopOAuth>, EngineError> {
        let mut pending = self.pending_oauth.lock().await;
        let Some(callback) = pending
            .as_ref()
            .and_then(|pending| self.cloud.desktop_oauth_callback(callback, pending))
        else {
            return Ok(None);
        };
        let pending = pending.take().ok_or(EngineError::OAuthState)?;
        match callback {
            DesktopOAuthCallback::Authorized(code) => {
                Ok(Some(ClaimedDesktopOAuth { code, pending }))
            }
            DesktopOAuthCallback::Denied => Err(CloudError::OAuth.into()),
        }
    }

    pub(crate) async fn exchange_oauth_callback(
        &self,
        authorization: ClaimedDesktopOAuth,
    ) -> Result<(), EngineError> {
        self.cloud
            .exchange_desktop_oauth_code(&authorization.code, &authorization.pending)
            .await?;
        Ok(())
    }

    pub async fn begin_device_oauth(&self) -> Result<DeviceAuthorizationInfo, EngineError> {
        let _auth = self.pending_oauth.lock().await;
        self.cloud.clear_installation_approval().await;
        let (info, pending) = self.cloud.begin_device_authorization().await?;
        self.store.remove_setting("headless_pairing_disabled")?;
        self.store.set_setting(
            "device_auth_expires",
            &(Utc::now().timestamp() + info.expires_in as i64).to_string(),
        )?;
        self.store
            .set_setting("device_auth_url", &info.verification_uri)?;
        let value = serde_json::to_string(&pending).map_err(|_| StoreError::InvalidCredentials)?;
        self.credentials.save_pending_device_authorization(&value)?;
        Ok(info)
    }

    pub async fn poll_device_oauth(&self) -> Result<bool, EngineError> {
        self.poll_device_oauth_inner(true).await
    }

    /// Authorize a headless installation without silently binding its local
    /// address to the account's historical default machine. The manager
    /// reattaches known machines or waits for an explicit choice afterward.
    pub async fn poll_device_oauth_session(&self) -> Result<bool, EngineError> {
        self.poll_device_oauth_inner(false).await
    }

    async fn poll_device_oauth_inner(&self, register_device: bool) -> Result<bool, EngineError> {
        let _auth = self.pending_oauth.lock().await;
        let value = match self.credentials.pending_device_authorization()? {
            Some(value) => value,
            None if self.credentials.tokens()?.is_some() => return Ok(true),
            None => return Err(EngineError::OAuthState),
        };
        let pending = serde_json::from_str::<PendingDeviceAuthorization>(&value)
            .map_err(|_| StoreError::InvalidCredentials)?;
        if self
            .cloud
            .poll_device_authorization(&pending)
            .await?
            .is_some()
        {
            self.credentials.delete_pending_device_authorization()?;
            let _ = self.store.remove_setting("device_auth_url");
            let _ = self.store.remove_setting("device_auth_expires");
            if register_device {
                self.register_connected_device().await?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    #[cfg(feature = "headless")]
    pub async fn restart_rejected_device_oauth(
        &self,
    ) -> Result<DeviceAuthorizationInfo, EngineError> {
        let _auth = self.pending_oauth.lock().await;
        self.credentials.delete_pending_device_authorization()?;
        self.store.remove_setting("device_auth_expires")?;
        self.store.remove_setting("device_auth_url")?;
        drop(_auth);
        self.begin_device_oauth().await
    }

    async fn register_connected_device(&self) -> Result<(), EngineError> {
        let mut installation_id = self
            .store
            .setting("installation_id")?
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        self.store
            .set_setting("installation_id", &installation_id)?;
        let registration = self
            .cloud
            .register_device(
                &installation_id,
                installation_name(),
                platform(),
                env!("CARGO_PKG_VERSION"),
            )
            .await;
        let device = if matches!(registration, Err(CloudError::InstallationRotated)) {
            installation_id = Uuid::new_v4().to_string();
            self.store
                .set_setting("installation_id", &installation_id)?;
            self.cloud
                .register_device(
                    &installation_id,
                    installation_name(),
                    platform(),
                    env!("CARGO_PKG_VERSION"),
                )
                .await?
        } else {
            registration?
        };
        if self
            .store
            .setting("source_id")?
            .is_some_and(|source| source != device.source_id)
        {
            // The OAuth account changed. Never upload a previous account's
            // queued objects through the newly registered default machine.
            self.store.clear_account_data()?;
        }
        self.store.set_setting("device_id", &device.id)?;
        self.store.set_setting("source_id", &device.source_id)?;
        self.store.remove_setting("reconnect_required_reason")?;
        self.store.set_setting(
            TWO_WAY_NOTES_PROTOCOL_ANNOUNCED_SETTING,
            TWO_WAY_NOTES_PROTOCOL_VERSION,
        )?;
        let mut status = self.status.write().await;
        status.connected = true;
        status.this_device_id = Some(device.id);
        status.last_error = None;
        status.last_error_code = None;
        status.last_error_at = None;
        Ok(())
    }
}
