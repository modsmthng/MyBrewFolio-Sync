// SPDX-License-Identifier: GPL-3.0-or-later

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncProgressPhase {
    Connecting,
    WaitingForBrew,
    ReadingProfiles,
    ReadingHistory,
    Uploading,
    Finishing,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncProgress {
    pub phase: SyncProgressPhase,
    pub scanned_shots: usize,
    pub total_shots: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploaded_items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_items: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    pub connected: bool,
    pub machine_host: String,
    pub machine_reachable: bool,
    pub syncing: bool,
    pub last_sync_at: Option<String>,
    pub last_error: Option<String>,
    pub last_error_code: Option<String>,
    pub last_error_at: Option<String>,
    pub sync_progress: Option<SyncProgress>,
    pub profiles: usize,
    pub shots: usize,
    pub notes: usize,
    pub conflicts: usize,
    pub suppressed: usize,
    pub initial_sync_configured: bool,
    pub duplicate_policy: String,
    pub notes_sync_status: String,
    pub notes_sync_target_device_id: Option<String>,
    pub notes_sync_writer_device_id: Option<String>,
    pub this_device_id: Option<String>,
    pub notes_sync_intro_seen: bool,
    pub note_backups: Vec<NoteBackupSummary>,
    pub issues: Vec<SyncIssue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteBackupSummary {
    pub id: String,
    pub slot: String,
    pub item_count: usize,
    pub created_at: Option<String>,
    pub finalized_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncIssue {
    pub kind: String,
    pub source_key: String,
    pub stage: String,
    pub reason: String,
    pub attempts: u32,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexEntry {
    pub id: u32,
    pub timestamp: u32,
    pub duration: u32,
    pub volume: Option<f64>,
    pub rating: Option<u8>,
    pub profile_id: String,
    pub profile_name: String,
    pub incomplete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncObject {
    pub kind: String,
    pub source_key: String,
    pub source_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shot_source_key: Option<String>,
    pub data: Value,
}

#[derive(Clone, Serialize, Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: i64,
}

impl std::fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokens")
            .field("access_token", &"[redacted]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[redacted]"),
            )
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRegistration {
    pub id: String,
    pub source_id: String,
}
