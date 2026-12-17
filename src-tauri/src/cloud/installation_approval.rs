// SPDX-License-Identifier: GPL-3.0-or-later

use reqwest::{Method, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use super::{read_bounded_json, CloudClient, CloudError};

#[derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub(super) struct InstallationApproval {
    installation_id: String,
    #[zeroize(skip)]
    browser_url: Url,
    token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalStart {
    approval_url: String,
    token: String,
}

#[derive(Deserialize)]
struct ApprovalStatus {
    approved: bool,
}

fn browser_url(api_url: &str, value: &str) -> Result<Url, CloudError> {
    let api = Url::parse(api_url).map_err(|_| CloudError::NotConfigured)?;
    let url = Url::parse(value).map_err(|_| CloudError::Rejected)?;
    let code = url
        .fragment()
        .and_then(|fragment| fragment.strip_prefix("approval="));
    if !matches!(url.scheme(), "http" | "https")
        || url.scheme() != api.scheme()
        || url.host_str() != api.host_str()
        || (url.scheme() == "https" && url.port_or_known_default() != api.port_or_known_default())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/account/sync/installations"
        || url.query().is_some()
        || !code.is_some_and(|code| {
            code.len() == 48 && code.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    {
        return Err(CloudError::Rejected);
    }
    Ok(url)
}

impl CloudClient {
    pub(crate) async fn installation_approval_url(&self) -> Option<Url> {
        self.installation_approval
            .lock()
            .await
            .as_ref()
            .map(|approval| approval.browser_url.clone())
    }

    pub(crate) async fn clear_installation_approval(&self) {
        self.installation_approval.lock().await.take();
    }

    async fn start_installation_approval(
        &self,
        installation_id: &str,
    ) -> Result<InstallationApproval, CloudError> {
        let request = self
            .authorized(Method::POST, "/v1/sync/installation-approvals")
            .await?
            .json(&json!({"installationId": installation_id}));
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            return Err(CloudError::Rejected);
        }
        let approval: ApprovalStart = read_bounded_json(response, CloudError::Rejected).await?;
        if approval.token.len() != 64
            || !approval.token.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(CloudError::Rejected);
        }
        Ok(InstallationApproval {
            installation_id: installation_id.to_string(),
            browser_url: browser_url(&self.config.api_url, &approval.approval_url)?,
            token: approval.token,
        })
    }

    pub(super) async fn send_installation_registration(
        &self,
        installation_id: &str,
        path: &str,
        mut body: Value,
    ) -> Result<Response, CloudError> {
        let mut pending = self.installation_approval.lock().await;
        if let Some(approval) = pending
            .as_ref()
            .filter(|approval| approval.installation_id == installation_id)
        {
            let request = self
                .authorized(Method::POST, "/v1/sync/installation-approvals/status")
                .await?
                .json(&json!({"installationId": installation_id, "token": approval.token}));
            let response = self.send_authorized(request).await?;
            if response.status() == StatusCode::NOT_FOUND {
                *pending = None;
            } else if response.status().is_success() {
                let status: ApprovalStatus =
                    read_bounded_json(response, CloudError::Rejected).await?;
                if !status.approved {
                    return Err(CloudError::InstallationApprovalRequired);
                }
                body["approvalToken"] = json!(approval.token);
            } else {
                return Err(CloudError::Rejected);
            }
        }

        let request = self.authorized(Method::POST, path).await?.json(&body);
        let response = self.send_authorized(request).await?;
        if response.status().is_success() {
            *pending = None;
            return Ok(response);
        }
        if response.status() != StatusCode::CONFLICT {
            super::log_http_failure("installation registration", response).await;
            return Err(CloudError::Rejected);
        }
        let error: Value = read_bounded_json(response, CloudError::Rejected).await?;
        match error.pointer("/details/code").and_then(Value::as_str) {
            Some("SYNC_INSTALLATION_REVOKED") => {
                *pending = None;
                Err(CloudError::InstallationRotated)
            }
            Some("SYNC_INSTALLATION_APPROVAL_REQUIRED") => {
                *pending = Some(self.start_installation_approval(installation_id).await?);
                Err(CloudError::InstallationApprovalRequired)
            }
            _ => Err(CloudError::Rejected),
        }
    }
}
