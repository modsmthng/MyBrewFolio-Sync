// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use reqwest::redirect::Policy;
use serde_json::{json, Value};
use thiserror::Error;
use tokio::{
    net::TcpStream,
    sync::mpsc::Sender,
    time::{timeout_at, Instant},
};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    WebSocketStream,
};
use url::Url;
use uuid::Uuid;

use crate::{
    binary::{parse_index, parse_shot, shot_timestamp, BinaryError, SHOT_IDENTITY_PREFIX},
    model::IndexEntry,
};

const BREW_STATUS_TIMEOUT: Duration = Duration::from_secs(2);
const WEBSOCKET_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const WEBSOCKET_MESSAGE_LIMIT: usize = 1024 * 1024;
const MAX_BREW_STATUS_FRAMES: usize = 64;
const MAX_WS_REQUEST_FRAMES: usize = 256;
const MAX_PROFILES: usize = 512;
const MAX_PROFILES_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const HISTORY_BODY_LIMIT: usize = 8 * 1024 * 1024;
const SETTINGS_BODY_LIMIT: usize = 256 * 1024;

fn brewing_from_status(message: &Value) -> Option<bool> {
    if message["tp"].as_str() != Some("evt:status") {
        return None;
    }
    match message.get("process") {
        Some(Value::Null) => Some(false),
        Some(process) => match process["a"].as_u64() {
            Some(0) => Some(false),
            Some(1) => match process["s"].as_str() {
                Some("brew" | "infusion") => Some(true),
                Some("grind") => Some(false),
                _ => None,
            },
            _ => None,
        },
        // Older firmware combines mode and live telemetry and omits the
        // process entirely when idle. Newer firmware sends state separately.
        None if message["m"].is_number()
            && message["ct"].is_number()
            && message["pr"].is_number() =>
        {
            Some(false)
        }
        None => None,
    }
}

#[derive(Debug, Error)]
pub enum LocalError {
    #[error("Use a .local hostname or a private LAN IP address")]
    InvalidHost,
    #[error("The GaggiMate could not be reached")]
    Unreachable,
    #[error("The GaggiMate returned invalid data")]
    InvalidData,
    #[error("The GaggiMate favorite limit was reached")]
    FavoriteLimitReached,
    #[error("The GaggiMate returned invalid data while reading the history index")]
    InvalidHistoryIndex,
    #[error("The GaggiMate returned invalid data while reading shot {0}")]
    InvalidShot(u32),
    #[error("The GaggiMate returned invalid data while reading Notes for shot {0}")]
    InvalidNotes(u32),
    #[error("Sync could not confirm the original brew on this GaggiMate. The Notes remain saved in MyBrewFolio.")]
    NotesTargetChanged,
    #[error("The GaggiMate returned invalid data while listing profiles")]
    InvalidProfileList,
    #[error("The GaggiMate returned invalid data while reading profile {0}")]
    InvalidProfile(String),
    #[error("The GaggiMate returned invalid data while updating profile {0}")]
    InvalidProfileUpdate(String),
    #[error("The GaggiMate could not store the image for profile {0}")]
    InvalidProfileImageUpdate(String),
    #[error("GaggiMate shot format version {0} is not supported by this MyBrewFolio Sync version")]
    UnsupportedShotFormat(u8),
}

impl LocalError {
    fn with_context(self, context: Self) -> Self {
        if matches!(self, Self::InvalidData) {
            context
        } else {
            self
        }
    }
}

fn shot_parse_error(id: u32, error: BinaryError) -> LocalError {
    match error {
        BinaryError::UnsupportedVersion(version) => LocalError::UnsupportedShotFormat(version),
        _ => LocalError::InvalidShot(id),
    }
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, LocalError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(LocalError::InvalidData);
    }

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| LocalError::InvalidData)?
    {
        if chunk.len() > limit - body.len() {
            return Err(LocalError::InvalidData);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn private_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            #[cfg(feature = "headless-web")]
            if ip == std::net::Ipv4Addr::new(172, 30, 32, 2) {
                return false;
            }
            // Reject IPv4 link-local (169.254.0.0/16, including cloud metadata
            // services 169.254.169.254 / 169.254.170.2).
            ip.is_private() || ip.is_loopback()
        }
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_loopback(),
    }
}

fn saved_profile_id(response: &Value, requested_id: &str) -> String {
    response
        .get("profile")
        .and_then(|saved| saved.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .unwrap_or(requested_id)
        .to_string()
}

struct LocalTarget {
    authority: String,
    host: String,
    port: u16,
}

fn valid_local_hostname(host: &str) -> bool {
    host.strip_suffix(".local").is_some_and(|name| {
        (1..=63).contains(&name.len())
            && !name.starts_with('-')
            && !name.ends_with('-')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

pub fn uses_local_hostname(value: &str) -> bool {
    local_target(value).is_ok_and(|target| valid_local_hostname(&target.host))
}

fn local_target(value: &str) -> Result<LocalTarget, LocalError> {
    let input = value.trim().trim_end_matches('.').to_lowercase();
    if input.is_empty()
        || input.contains("//")
        || input.contains('\\')
        || input.contains('/')
        || input.contains('?')
        || input.contains('#')
        || input.contains('@')
    {
        return Err(LocalError::InvalidHost);
    }
    if let Ok(address) = input.parse::<IpAddr>() {
        if !private_address(address) {
            return Err(LocalError::InvalidHost);
        }
        let host = address.to_string();
        let authority = match address {
            IpAddr::V4(_) => host.clone(),
            IpAddr::V6(_) => format!("[{host}]"),
        };
        return Ok(LocalTarget {
            authority,
            host,
            port: 80,
        });
    }
    let url = Url::parse(&format!("http://{input}/")).map_err(|_| LocalError::InvalidHost)?;
    let host = url
        .host_str()
        .ok_or(LocalError::InvalidHost)?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    let allowed =
        valid_local_hostname(&host) || host.parse::<IpAddr>().map(private_address).unwrap_or(false);
    if !allowed {
        return Err(LocalError::InvalidHost);
    }
    let port = url.port().unwrap_or(80);
    if port == 0 {
        return Err(LocalError::InvalidHost);
    }
    let authority = match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(_)) => format!("[{host}]:{port}"),
        _ if port == 80 => host.clone(),
        _ => format!("{host}:{port}"),
    };
    Ok(LocalTarget {
        authority,
        host,
        port,
    })
}

pub fn normalize_host(value: &str) -> Result<String, LocalError> {
    Ok(local_target(value)?.authority)
}

#[derive(Clone)]
pub struct GaggiMateClient {
    host: String,
    authority: String,
    port: u16,
    socket_address: SocketAddr,
    http: reqwest::Client,
    reachability_notifier: Option<Sender<()>>,
}

// Only these fields may leave the LAN. /api/settings also contains unrelated private settings.
pub(crate) fn maintenance_settings(settings: &Value) -> Result<Value, LocalError> {
    let fields = [
        "backflushIntervalDays",
        "backflushIntervalShots",
        "descalingIntervalWeeks",
        "descalingIntervalShots",
        "lastBackflushTime",
        "lastDescalingTime",
        "shotsSinceBackflush",
        "shotsSinceDescaling",
    ];
    if fields.iter().all(|key| settings.get(key).is_none()) {
        return Ok(json!({"supported":false}));
    }
    let integer = |key: &str, maximum: u64| -> Result<u64, LocalError> {
        settings
            .get(key)
            .and_then(Value::as_u64)
            .filter(|value| *value <= maximum)
            .ok_or(LocalError::InvalidData)
    };
    let task = |days: &str,
                multiplier: u64,
                brews: &str,
                last: &str,
                since: &str|
     -> Result<Value, LocalError> {
        Ok(
            json!({"days":integer(days, 2_147_483_647 / multiplier)? * multiplier,
            "brews":integer(brews, 2_147_483_647)?, "lastCompletedAt":integer(last, 4_294_967_295)?,
            "shotsSince":integer(since, 2_147_483_647)?}),
        )
    };
    Ok(json!({"supported":true,"tasks":{
        "backflush":task("backflushIntervalDays", 1, "backflushIntervalShots", "lastBackflushTime", "shotsSinceBackflush")?,
        "descaling":task("descalingIntervalWeeks", 7, "descalingIntervalShots", "lastDescalingTime", "shotsSinceDescaling")?
    }}))
}

impl GaggiMateClient {
    pub fn new(host: &str) -> Result<Self, LocalError> {
        let target = local_target(host)?;
        let addresses = (target.host.as_str(), target.port)
            .to_socket_addrs()
            .map_err(|_| LocalError::Unreachable)?
            .collect::<Vec<_>>();
        let is_hostname = target.host.parse::<IpAddr>().is_err();
        if addresses.is_empty()
            || addresses.iter().any(|address| {
                !private_address(address.ip()) || (is_hostname && address.ip().is_loopback())
            })
        {
            return Err(LocalError::InvalidHost);
        }
        let socket_address = addresses[0];
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20));
        if is_hostname {
            // Pin the already validated private result. This prevents a later
            // DNS or hosts-file change from redirecting the HTTP request to a
            // public address during the same Sync cycle.
            builder = builder.resolve(&target.host, socket_address);
        }
        let http = builder.build().map_err(|_| LocalError::Unreachable)?;
        Ok(Self {
            host: target.host,
            authority: target.authority,
            port: target.port,
            socket_address,
            http,
            reachability_notifier: None,
        })
    }

    pub fn with_reachability_notifier(mut self, notifier: Sender<()>) -> Self {
        self.reachability_notifier = Some(notifier);
        self
    }

    fn report_reachable(&self) {
        if let Some(notifier) = &self.reachability_notifier {
            let _ = notifier.try_send(());
        }
    }

    fn http_url(&self, path: &str) -> String {
        format!("http://{}{}", self.authority, path)
    }

    fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.authority)
    }

    pub(crate) fn endpoint(&self) -> SocketAddr {
        self.socket_address
    }

    pub(crate) fn matches_host(&self, host: &str) -> bool {
        local_target(host).is_ok_and(|target| target.authority == self.authority)
    }

    fn response_is_local(&self, response: &reqwest::Response) -> bool {
        response
            .url()
            .host_str()
            .map(|host| host.trim_matches(['[', ']']))
            == Some(self.host.as_str())
            && response.url().port_or_known_default() == Some(self.port)
    }

    async fn history_response(&self, path: &str) -> Result<reqwest::Response, LocalError> {
        let response = self
            .http
            .get(self.http_url(path))
            .send()
            .await
            .map_err(|_| LocalError::Unreachable)?;
        if !self.response_is_local(&response) {
            return Err(LocalError::Unreachable);
        }
        Ok(response)
    }

    async fn bytes(&self, path: &str) -> Result<Vec<u8>, LocalError> {
        let response = self.history_response(path).await?;
        if !response.status().is_success() {
            return Err(LocalError::Unreachable);
        }
        self.report_reachable();
        read_bounded_body(response, HISTORY_BODY_LIMIT).await
    }

    pub async fn shot_index(&self) -> Result<Vec<IndexEntry>, LocalError> {
        let bytes = self
            .bytes("/api/history/index.bin")
            .await
            .map_err(|error| error.with_context(LocalError::InvalidHistoryIndex))?;
        parse_index(&bytes).map_err(|_| LocalError::InvalidHistoryIndex)
    }

    pub async fn maintenance(&self) -> Result<Value, LocalError> {
        let response = self
            .http
            .get(self.http_url("/api/settings"))
            .send()
            .await
            .map_err(|_| LocalError::Unreachable)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(json!({"supported":false}));
        }
        if !response.status().is_success() || !self.response_is_local(&response) {
            return Err(LocalError::Unreachable);
        }
        let bytes = read_bounded_body(response, SETTINGS_BODY_LIMIT).await?;
        let settings: Value =
            serde_json::from_slice(&bytes).map_err(|_| LocalError::InvalidData)?;
        maintenance_settings(&settings)
    }

    pub async fn update_maintenance(
        &self,
        kind: &str,
        payload: &Value,
    ) -> Result<Value, LocalError> {
        let task = payload["task"]
            .as_str()
            .filter(|task| matches!(*task, "backflush" | "descaling"))
            .ok_or(LocalError::InvalidData)?;
        let before = self.maintenance().await?;
        if before["supported"] != true {
            return Err(LocalError::InvalidData);
        }
        for key in ["days", "brews", "lastCompletedAt"] {
            if before["tasks"][task][key] != payload["expected"][key] {
                return Err(LocalError::InvalidData);
            }
        }
        match kind {
            "maintenance_settings" => {
                let days = payload["rules"]["days"]
                    .as_u64()
                    .filter(|value| *value <= 36500)
                    .ok_or(LocalError::InvalidData)?;
                let brews = payload["rules"]["brews"]
                    .as_u64()
                    .filter(|value| *value <= 1_000_000)
                    .ok_or(LocalError::InvalidData)?;
                let (time_key, brew_key, interval) = if task == "backflush" {
                    ("backflushIntervalDays", "backflushIntervalShots", days)
                } else {
                    if days % 7 != 0 {
                        return Err(LocalError::InvalidData);
                    }
                    ("descalingIntervalWeeks", "descalingIntervalShots", days / 7)
                };
                let response = self
                    .http
                    .post(self.http_url("/api/settings"))
                    .header(
                        reqwest::header::CONTENT_TYPE,
                        "application/x-www-form-urlencoded",
                    )
                    .body(format!("{time_key}={interval}&{brew_key}={brews}"))
                    .send()
                    .await
                    .map_err(|_| LocalError::Unreachable)?;
                if !response.status().is_success() || !self.response_is_local(&response) {
                    return Err(LocalError::InvalidData);
                }
            }
            "maintenance_complete" => {
                let response = self
                    .websocket_request(&format!("req:cleaning:{task}:complete"), json!({}))
                    .await?;
                if response["success"] != true {
                    return Err(LocalError::InvalidData);
                }
            }
            _ => return Err(LocalError::InvalidData),
        }
        let after = self.maintenance().await?;
        if after["supported"] != true {
            return Err(LocalError::InvalidData);
        }
        if kind == "maintenance_settings" {
            if after["tasks"][task]["days"] != payload["rules"]["days"]
                || after["tasks"][task]["brews"] != payload["rules"]["brews"]
            {
                return Err(LocalError::InvalidData);
            }
        } else if after["tasks"][task]["lastCompletedAt"]
            .as_u64()
            .unwrap_or(0)
            <= before["tasks"][task]["lastCompletedAt"]
                .as_u64()
                .unwrap_or(0)
        {
            return Err(LocalError::InvalidData);
        }
        Ok(json!({"maintenance":after}))
    }

    pub async fn shot(&self, id: u32) -> Result<Value, LocalError> {
        let path = format!("/api/history/{id:06}.slog");
        let bytes = self
            .bytes(&path)
            .await
            .map_err(|error| error.with_context(LocalError::InvalidShot(id)))?;
        parse_shot(&bytes, id).map_err(|error| shot_parse_error(id, error))
    }

    pub(crate) async fn verify_notes_target(
        &self,
        id: u32,
        timestamp: u32,
    ) -> Result<(), LocalError> {
        let path = format!("/api/history/{id:06}.slog");
        let mut response = self.history_response(&path).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(LocalError::NotesTargetChanged);
        }
        if !response.status().is_success() {
            return Err(LocalError::Unreachable);
        }
        // Some firmware serves the WebUI fallback for a history file that has been removed.
        if response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/html"))
        {
            return Err(LocalError::NotesTargetChanged);
        }
        let mut prefix = [0; SHOT_IDENTITY_PREFIX];
        let mut read = 0;
        while read < prefix.len() {
            let chunk = response
                .chunk()
                .await
                .map_err(|_| LocalError::Unreachable)?
                .ok_or(LocalError::InvalidShot(id))?;
            let length = chunk.len().min(prefix.len() - read);
            prefix[read..read + length].copy_from_slice(&chunk[..length]);
            read += length;
        }
        self.report_reachable();
        match shot_timestamp(&prefix).map_err(|error| shot_parse_error(id, error))? {
            actual if actual == timestamp => Ok(()),
            _ => Err(LocalError::NotesTargetChanged),
        }
    }

    pub async fn notes(&self, id: u32) -> Result<Option<Value>, LocalError> {
        let response = self
            .websocket_request_allowing_error(
                "req:history:notes:get",
                json!({ "id": id.to_string() }),
            )
            .await
            .map_err(|error| error.with_context(LocalError::InvalidNotes(id)))?;
        // Real GaggiMate versions may report a missing notes record as a
        // protocol-level error instead of returning an empty object.
        if response.get("error").is_some() {
            return Ok(None);
        }
        let Some(notes) = response.get("notes").cloned() else {
            return Ok(None);
        };
        if notes.is_null() {
            return Ok(None);
        }
        let object = notes.as_object().ok_or(LocalError::InvalidNotes(id))?;
        if object.is_empty() {
            return Ok(None);
        }
        if serde_json::to_vec(&notes)
            .map_err(|_| LocalError::InvalidNotes(id))?
            .len()
            > 64 * 1024
        {
            return Err(LocalError::InvalidNotes(id));
        }
        Ok(Some(notes))
    }

    /// Sends one idempotent Notes write to GaggiMate. Callers that need a
    /// durable acknowledgement must read the Notes object back and compare it
    /// with their requested content; GaggiMate acknowledges the WebSocket
    /// command before a filesystem write can be observed by a later request.
    pub async fn write_notes(&self, id: u32, notes: &Value) -> Result<(), LocalError> {
        let object = notes.as_object().ok_or(LocalError::InvalidNotes(id))?;
        if serde_json::to_vec(notes)
            .map_err(|_| LocalError::InvalidNotes(id))?
            .len()
            > 64 * 1024
        {
            return Err(LocalError::InvalidNotes(id));
        }
        self.websocket_request(
            "req:history:notes:save",
            json!({ "id": id.to_string(), "notes": object }),
        )
        .await
        .map_err(|error| error.with_context(LocalError::InvalidNotes(id)))?;
        Ok(())
    }

    pub async fn save_notes(&self, id: u32, notes: &Value) -> Result<Value, LocalError> {
        self.write_notes(id, notes).await?;
        Ok(self.notes(id).await?.unwrap_or_else(|| json!({})))
    }

    async fn websocket_request(
        &self,
        request_type: &str,
        body: Value,
    ) -> Result<Value, LocalError> {
        self.websocket_request_inner(request_type, body, false)
            .await
    }

    async fn websocket_request_allowing_error(
        &self,
        request_type: &str,
        body: Value,
    ) -> Result<Value, LocalError> {
        self.websocket_request_inner(request_type, body, true).await
    }

    async fn open_websocket(&self) -> Result<WebSocketStream<TcpStream>, LocalError> {
        let url = Url::parse(&self.ws_url()).map_err(|_| LocalError::InvalidHost)?;
        let stream = TcpStream::connect(self.socket_address)
            .await
            .map_err(|_| LocalError::Unreachable)?;
        let mut config = WebSocketConfig::default();
        config.max_message_size = Some(WEBSOCKET_MESSAGE_LIMIT);
        config.max_frame_size = Some(WEBSOCKET_MESSAGE_LIMIT);
        // Use the original local hostname in the WebSocket handshake while
        // connecting to the validated, pinned private socket address.
        let (socket, _) = client_async_with_config(url.as_str(), stream, Some(config))
            .await
            .map_err(|_| LocalError::Unreachable)?;
        Ok(socket)
    }

    pub(crate) async fn brew_status(&self) -> Option<bool> {
        let deadline = Instant::now() + BREW_STATUS_TIMEOUT;
        let mut socket = timeout_at(deadline, self.open_websocket())
            .await
            .ok()?
            .ok()?;
        let brewing = timeout_at(deadline, async {
            let mut frames = 0usize;
            while let Some(Ok(message)) = socket.next().await {
                frames += 1;
                if frames > MAX_BREW_STATUS_FRAMES {
                    break;
                }
                match message {
                    Message::Text(text) if text.len() <= WEBSOCKET_MESSAGE_LIMIT => {
                        if let Ok(value) = serde_json::from_str(&text) {
                            if let Some(brewing) = brewing_from_status(&value) {
                                return Some(brewing);
                            }
                        }
                    }
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Close(_) | Message::Text(_) | Message::Binary(_) => break,
                    Message::Frame(_) => break,
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        let _ = timeout_at(deadline, socket.close(None)).await;
        if brewing.is_some() {
            self.report_reachable();
        }
        brewing
    }

    async fn websocket_request_inner(
        &self,
        request_type: &str,
        body: Value,
        allow_error: bool,
    ) -> Result<Value, LocalError> {
        let deadline = Instant::now() + WEBSOCKET_REQUEST_TIMEOUT;
        let mut socket = timeout_at(deadline, self.open_websocket())
            .await
            .map_err(|_| LocalError::Unreachable)??;
        self.report_reachable();
        let rid = Uuid::new_v4().to_string();
        let mut request = body.as_object().cloned().unwrap_or_default();
        request.insert("tp".into(), json!(request_type));
        request.insert("rid".into(), json!(rid));
        timeout_at(
            deadline,
            socket.send(Message::Text(Value::Object(request).to_string().into())),
        )
        .await
        .map_err(|_| LocalError::Unreachable)?
        .map_err(|_| LocalError::Unreachable)?;
        let expected = format!("res:{}", request_type.trim_start_matches("req:"));
        let response = timeout_at(deadline, async {
            let mut frames = 0usize;
            while let Some(message) = socket.next().await {
                frames += 1;
                if frames > MAX_WS_REQUEST_FRAMES {
                    return Err(LocalError::InvalidData);
                }
                let message = message.map_err(|_| LocalError::Unreachable)?;
                let text = message.into_text().map_err(|_| LocalError::InvalidData)?;
                if text.len() > WEBSOCKET_MESSAGE_LIMIT {
                    return Err(LocalError::InvalidData);
                }
                let value: Value =
                    serde_json::from_str(&text).map_err(|_| LocalError::InvalidData)?;
                let response_type = value.get("tp").and_then(Value::as_str);
                if value.get("rid").and_then(Value::as_str) == Some(&rid)
                    && (response_type == Some(&expected) || response_type == Some("res:error"))
                {
                    if value.get("error").is_some() && !allow_error {
                        return Err(LocalError::InvalidData);
                    }
                    return Ok(value);
                }
            }
            Err(LocalError::Unreachable)
        })
        .await
        .map_err(|_| LocalError::Unreachable)??;
        let _ = timeout_at(deadline, socket.close(None)).await;
        Ok(response)
    }

    pub async fn profiles(&self) -> Result<Vec<(String, Result<Value, LocalError>)>, LocalError> {
        let listing = self
            .websocket_request("req:profiles:list", json!({ "minimal": true }))
            .await
            .map_err(|error| error.with_context(LocalError::InvalidProfileList))?;
        let profiles = listing
            .get("profiles")
            .and_then(Value::as_array)
            .ok_or(LocalError::InvalidProfileList)?;
        if profiles.len() > MAX_PROFILES {
            return Err(LocalError::InvalidProfileList);
        }
        let mut result = Vec::with_capacity(profiles.len());
        let mut total_bytes = 0usize;
        for profile in profiles {
            let id = profile
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && id.len() <= 128)
                .ok_or(LocalError::InvalidProfileList)?
                .to_string();
            let loaded = self
                .websocket_request("req:profiles:load", json!({ "id": id }))
                .await
                .map_err(|error| error.with_context(LocalError::InvalidProfile(id.clone())))
                .and_then(|value| {
                    let loaded_profile = value
                        .get("profile")
                        .filter(|entry| entry.is_object())
                        .cloned()
                        .ok_or_else(|| LocalError::InvalidProfile(id.clone()))?;
                    let size = serde_json::to_vec(&loaded_profile)
                        .map(|bytes| bytes.len())
                        .unwrap_or(usize::MAX);
                    total_bytes = total_bytes.saturating_add(size);
                    if total_bytes > MAX_PROFILES_TOTAL_BYTES {
                        return Err(LocalError::InvalidProfile(id.clone()));
                    }
                    Ok(loaded_profile)
                });
            result.push((id, loaded));
        }
        Ok(result)
    }

    pub async fn profile_ids(&self) -> Result<Vec<String>, LocalError> {
        let listing = self
            .websocket_request("req:profiles:list", json!({ "minimal": true }))
            .await
            .map_err(|error| error.with_context(LocalError::InvalidProfileList))?;
        let profiles = listing
            .get("profiles")
            .and_then(Value::as_array)
            .ok_or(LocalError::InvalidProfileList)?;
        if profiles.len() > MAX_PROFILES {
            return Err(LocalError::InvalidProfileList);
        }
        profiles
            .iter()
            .map(|profile| {
                profile
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty() && id.len() <= 128)
                    .map(str::to_string)
                    .ok_or(LocalError::InvalidProfileList)
            })
            .collect()
    }

    pub async fn profile_inventory(&self) -> Result<Vec<Value>, LocalError> {
        let listing = self
            .websocket_request("req:profiles:list", json!({ "minimal": true }))
            .await
            .map_err(|error| error.with_context(LocalError::InvalidProfileList))?;
        let profiles = listing
            .get("profiles")
            .and_then(Value::as_array)
            .ok_or(LocalError::InvalidProfileList)?;
        if profiles.len() > MAX_PROFILES {
            return Err(LocalError::InvalidProfileList);
        }
        profiles
            .iter()
            .map(|profile| {
                let id = profile
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty() && id.len() <= 128)
                    .ok_or(LocalError::InvalidProfileList)?;
                let label = profile
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|label| !label.is_empty() && label.len() <= 240)
                    .ok_or(LocalError::InvalidProfileList)?;
                Ok(json!({
                    "id": id,
                    "label": label,
                    "favorite": profile.get("favorite").and_then(Value::as_bool).unwrap_or(false),
                    "selected": profile.get("selected").and_then(Value::as_bool).unwrap_or(false),
                }))
            })
            .collect()
    }

    pub async fn load_profile(&self, id: &str) -> Result<Value, LocalError> {
        if id.is_empty() || id.len() > 128 {
            return Err(LocalError::InvalidProfile(id.to_string()));
        }
        let response = self
            .websocket_request("req:profiles:load", json!({ "id": id }))
            .await
            .map_err(|error| error.with_context(LocalError::InvalidProfile(id.to_string())))?;
        let profile = response
            .get("profile")
            .cloned()
            .ok_or_else(|| LocalError::InvalidProfile(id.to_string()))?;
        if !profile.is_object()
            || serde_json::to_vec(&profile)
                .map_err(|_| LocalError::InvalidProfile(id.to_string()))?
                .len()
                > 1024 * 1024
        {
            return Err(LocalError::InvalidProfile(id.to_string()));
        }
        Ok(profile)
    }

    pub async fn save_profile(&self, profile: &Value) -> Result<(String, Value), LocalError> {
        let mut safe = profile
            .as_object()
            .cloned()
            .ok_or(LocalError::InvalidData)?;
        if serde_json::to_vec(&safe)
            .map_err(|_| LocalError::InvalidData)?
            .len()
            > 1024 * 1024
        {
            return Err(LocalError::InvalidData);
        }
        safe.remove("favorite");
        safe.remove("selected");
        // Firmware imports the image through its separate HTTP endpoint, not
        // req:profiles:save. Sending the PNG here can also exceed WS frame limits.
        safe.remove("image");
        let requested_id = safe
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .ok_or(LocalError::InvalidData)?
            .to_string();
        let response = self
            .websocket_request("req:profiles:save", json!({ "profile": safe }))
            .await
            .map_err(|error| {
                error.with_context(LocalError::InvalidProfileUpdate(requested_id.clone()))
            })?;
        // IDs are firmware-managed: when the machine assigns a fresh ID, all
        // following load/favorite/select operations must use that ID rather
        // than the Store draft's requested one.
        let id = saved_profile_id(&response, &requested_id);
        // The firmware returns the normalized profile it saved, including any
        // defaults it applied. Older replies may only acknowledge an ID.
        let mut saved = response
            .get("profile")
            .filter(|profile| profile.get("phases").is_some_and(Value::is_array))
            .cloned()
            .unwrap_or(Value::Object(safe));
        saved["id"] = json!(id);
        Ok((id, saved))
    }

    pub(crate) async fn upload_profile_image(
        &self,
        id: &str,
        data: Vec<u8>,
    ) -> Result<(), LocalError> {
        let invalid = || LocalError::InvalidProfileImageUpdate(id.to_string());
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
            || data.len() != crate::profile_image::DEVICE_IMAGE_BYTES
        {
            return Err(invalid());
        }
        let mut response = self
            .http
            .post(self.http_url(&format!("/api/profiles/image?id={id}")))
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(data)
            .send()
            .await
            .map_err(|_| LocalError::Unreachable)?;
        if !self.response_is_local(&response) {
            return Err(invalid());
        }
        self.report_reachable();
        if response.status().is_success()
            && response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|header| header.to_str().ok())
                .is_some_and(|header| header.starts_with("application/json"))
        {
            return Ok(());
        }
        // Match the firmware's explicit no-SD response. Other 404s (including
        // older firmware without this endpoint) must not silently lose an image.
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
                if body.len() + chunk.len() > 256 {
                    return Err(invalid());
                }
                body.extend_from_slice(&chunk);
            }
            if body == b"No SD card" {
                return Ok(());
            }
        }
        Err(invalid())
    }

    pub async fn favorite_profile(&self, id: &str) -> Result<(), LocalError> {
        let response = self
            .websocket_request_allowing_error("req:profiles:favorite", json!({ "id": id }))
            .await
            .map_err(|error| {
                error.with_context(LocalError::InvalidProfileUpdate(id.to_string()))
            })?;
        if let Some(error) = response.get("error") {
            return Err(if error.as_str() == Some("Favorite limit reached") {
                LocalError::FavoriteLimitReached
            } else {
                LocalError::InvalidProfileUpdate(id.to_string())
            });
        }
        Ok(())
    }

    pub async fn select_profile(&self, id: &str) -> Result<(), LocalError> {
        self.websocket_request("req:profiles:select", json!({ "id": id }))
            .await
            .map_err(|error| {
                error.with_context(LocalError::InvalidProfileUpdate(id.to_string()))
            })?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "local/maintenance_tests.rs"]
mod maintenance_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::mpsc,
    };

    #[test]
    fn brew_probe_distinguishes_live_process_status_from_a_mode_snapshot() {
        for (frame, expected) in [
            (json!({"tp":"evt:status","m":1}), None),
            (json!({"tp":"evt:status","m":1,"ct":94,"pr":0}), Some(false)),
            (json!({"tp":"evt:status","process":null}), Some(false)),
            (
                json!({"tp":"evt:status","process":{"a":0,"s":"brew"}}),
                Some(false),
            ),
            (
                json!({"tp":"evt:status","process":{"a":1,"s":"infusion"}}),
                Some(true),
            ),
            (
                json!({"tp":"evt:status","process":{"a":1,"s":"brew"}}),
                Some(true),
            ),
            (
                json!({"tp":"evt:status","process":{"a":1,"s":"grind"}}),
                Some(false),
            ),
            (
                json!({"tp":"evt:status","process":{"a":"1","s":"brew"}}),
                None,
            ),
            (json!({"tp":"evt:other","process":null}), None),
        ] {
            assert_eq!(brewing_from_status(&frame), expected, "{frame}");
        }
    }

    #[test]
    fn unsupported_shot_format_is_reported_separately() {
        assert!(matches!(
            shot_parse_error(42, BinaryError::UnsupportedVersion(7)),
            LocalError::UnsupportedShotFormat(7)
        ));
        assert!(matches!(
            shot_parse_error(42, BinaryError::Truncated),
            LocalError::InvalidShot(42)
        ));
    }

    #[test]
    fn invalid_data_context_names_only_the_affected_local_record() {
        assert_eq!(
            LocalError::InvalidHistoryIndex.to_string(),
            "The GaggiMate returned invalid data while reading the history index"
        );
        assert_eq!(
            LocalError::InvalidNotes(123).to_string(),
            "The GaggiMate returned invalid data while reading Notes for shot 123"
        );
        assert_eq!(
            LocalError::InvalidProfile("profile-abc".into()).to_string(),
            "The GaggiMate returned invalid data while reading profile profile-abc"
        );
    }

    #[test]
    fn only_local_machine_targets_are_allowed() {
        assert_eq!(
            normalize_host("gaggimate.local").unwrap(),
            "gaggimate.local"
        );
        assert!(normalize_host("192.168.1.23").is_ok());
        assert_eq!(normalize_host("127.0.0.1:8088").unwrap(), "127.0.0.1:8088");
        assert_eq!(normalize_host("[fd00::1]:8088").unwrap(), "[fd00::1]:8088");
        assert!(normalize_host("8.8.8.8").is_err());
        assert!(normalize_host("8.8.8.8:8088").is_err());
        assert!(normalize_host("example.com").is_err());
        assert!(normalize_host("https://gaggimate.local").is_err());
    }

    #[test]
    fn custom_local_machine_names_support_ports_and_one_device_label() {
        assert_eq!(
            normalize_host(" GaggiMate-Kitchen.Local. ").unwrap(),
            "gaggimate-kitchen.local"
        );
        assert_eq!(
            normalize_host("office2.local:8080").unwrap(),
            "office2.local:8080"
        );
        assert!(uses_local_hostname("Kitchen.local:8080"));
        assert!(!uses_local_hostname("192.168.1.23:8080"));
        assert!(normalize_host(&format!("{}.local", "a".repeat(63))).is_ok());
        assert!(normalize_host(&format!("{}.local", "a".repeat(64))).is_err());
        for value in [
            ".local",
            "a.b.local",
            "a.local.example",
            "a.local:0",
            "-a.local",
            "a-.local",
            "a_b.local",
            "a.local/path",
            r"a.local\path",
        ] {
            assert!(normalize_host(value).is_err(), "{value}");
        }
    }

    #[test]
    fn host_normalization_preserves_only_a_safe_local_authority() {
        assert_eq!(
            normalize_host("  GaggiMate.Local. ").expect("local hostname"),
            "gaggimate.local"
        );
        assert_eq!(
            normalize_host("192.168.178.140:8080").expect("private address"),
            "192.168.178.140:8080"
        );
        assert_eq!(
            normalize_host("[fd00::42]").expect("private IPv6"),
            "[fd00::42]:80"
        );
        for invalid in [
            "",
            "gaggimate.local/path",
            "gaggimate.local?next=example",
            "user@gaggimate.local",
            "gaggimate.local#fragment",
            "gaggimate.local//other",
            "[2001:4860:4860::8888]",
        ] {
            assert!(
                normalize_host(invalid).is_err(),
                "{invalid} must be rejected"
            );
        }
    }

    #[test]
    fn local_client_only_resolves_an_already_validated_private_target() {
        let client = GaggiMateClient::new("127.0.0.1:1").expect("loopback target");
        assert_eq!(
            client.http_url("/api/history/index.bin"),
            "http://127.0.0.1:1/api/history/index.bin"
        );
        assert_eq!(client.ws_url(), "ws://127.0.0.1:1/ws");
        assert!(matches!(
            GaggiMateClient::new("public.example.test"),
            Err(LocalError::InvalidHost)
        ));
    }

    #[tokio::test]
    async fn successful_local_http_response_reports_reachability() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("local test listener");
        let address = listener.local_addr().expect("listener address");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("local request");
            let mut request = [0_u8; 1024];
            stream.read(&mut request).await.expect("request read");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("local response");
        });
        let (sender, mut receiver) = mpsc::channel(1);
        let client = GaggiMateClient::new(&address.to_string())
            .expect("local client")
            .with_reachability_notifier(sender);

        client.bytes("/status").await.expect("successful response");
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn bounded_body_accepts_the_limit_with_or_without_a_content_length() {
        for (headers_and_body, limit, accepted) in [
            ("Content-Length: 4\r\n\r\nABCD", 4, true),
            ("Content-Length: 4\r\n\r\nABCD", 3, false),
            (
                "Transfer-Encoding: chunked\r\n\r\n2\r\nAB\r\n2\r\nCD\r\n0\r\n\r\n",
                4,
                true,
            ),
            (
                "Transfer-Encoding: chunked\r\n\r\n2\r\nAB\r\n2\r\nCD\r\n0\r\n\r\n",
                3,
                false,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 1024];
                stream.read(&mut request).await.unwrap();
                let response =
                    format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{headers_and_body}");
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            let response = reqwest::get(format!("http://{address}")).await.unwrap();
            let result = read_bounded_body(response, limit).await;
            if accepted {
                assert_eq!(result.unwrap(), b"ABCD");
            } else {
                assert!(matches!(result, Err(LocalError::InvalidData)));
            }
        }
    }

    #[test]
    fn save_response_uses_the_firmware_assigned_profile_id() {
        assert_eq!(
            saved_profile_id(
                &json!({ "profile": { "id": "machine-profile" } }),
                "store-profile"
            ),
            "machine-profile"
        );
        assert_eq!(
            saved_profile_id(&json!({}), "store-profile"),
            "store-profile"
        );
    }
}
