//! Home Assistant connector: read-only REST config/states/history plus
//! WebSocket registry reads for sync and `recorder/statistics_during_period`
//! for dashboard history. The allowlisted dashboard action path is the only
//! place that calls HA services; sync never sends writes.
//! Source-available, All Rights Reserved (see LICENSE).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const STATISTICS_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for any single HA response or WebSocket message.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound for a single camera still relayed to a browser.
const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Floor {
    pub floor_id: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Area {
    pub area_id: String,
    pub name: Option<String>,
    pub floor_id: Option<String>,
    pub floor_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub device_id: String,
    pub name: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub area_id: Option<String>,
    /// True when the HA entity registry has any camera entity on this device,
    /// even if that camera is temporarily missing from `/api/states`.
    pub carries_camera: bool,
}

#[derive(Debug, Clone)]
pub struct Entity {
    pub entity_id: String,
    pub domain: String,
    pub friendly_name: Option<String>,
    pub state: Option<String>,
    pub device_id: Option<String>,
    pub area_id: Option<String>,
    pub area_name: Option<String>,
    pub floor_id: Option<String>,
    pub floor_name: Option<String>,
    pub last_updated: Option<String>,
    /// Who the entity registry says this is (registry id, platform and unique
    /// id). `None` for entities that are not registered. A change means another
    /// thing now answers to the same entity_id.
    pub registry_identity: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Inventory {
    pub ha_version: Option<String>,
    pub location_name: Option<String>,
    pub floors: Vec<Floor>,
    pub areas: Vec<Area>,
    pub devices: Vec<Device>,
    pub entities: Vec<Entity>,
}

/// Build the shared HTTP client. Redirects are disabled so the bearer token is
/// never forwarded to a redirect target; timeouts bound every request.
pub fn build_client() -> Result<Client, String> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("castellan-core/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))
}

/// Parse and normalise a site base URL: http(s) only, no embedded credentials,
/// no query or fragment, at most 300 characters, trailing slash removed.
pub fn validate_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.len() > 300 {
        return Err("url must be 1-300 characters".to_string());
    }
    let parsed =
        Url::parse(trimmed).map_err(|_| "url must be http(s)://host[:port]".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("url must use http or https".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("url must include a host".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("url must not contain credentials".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("url must not contain a query string or fragment".to_string());
    }
    Ok(trimmed.to_string())
}

async fn read_capped(response: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|len| len as usize > max)
    {
        return Err("response body too large".to_string());
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "failed reading response body".to_string())?;
        if body.len() + chunk.len() > max {
            return Err("response body too large".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn get_json(client: &Client, base: &Url, path: &str, token: &str) -> Result<Value, String> {
    let url = base
        .join(path)
        .map_err(|_| "invalid site URL".to_string())?;
    let response = client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| {
            format!(
                "request to Home Assistant failed: {}",
                safe_reqwest_error(&err)
            )
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "Home Assistant returned HTTP {} for {}",
            status.as_u16(),
            path
        ));
    }
    let body = read_capped(response, MAX_BODY_BYTES).await?;
    serde_json::from_slice(&body)
        .map_err(|_| format!("invalid JSON from Home Assistant for {path}"))
}

/// Map reqwest errors to a short message that never includes request headers
/// (and therefore never the bearer token).
fn safe_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connection failed"
    } else if err.is_body() || err.is_decode() {
        "invalid response body"
    } else {
        "request error"
    }
}

fn ws_url(base: &Url) -> Result<String, String> {
    let mut url = base.clone();
    let scheme = match base.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return Err("unsupported URL scheme".to_string()),
    };
    url.set_scheme(scheme)
        .map_err(|_| "unsupported URL scheme".to_string())?;
    url.set_query(None);
    url.set_fragment(None);
    let path = format!("{}/api/websocket", base.path().trim_end_matches('/'));
    url.set_path(&path);
    Ok(url.to_string())
}

async fn ws_connect(base: &Url, token: &str) -> Result<WsStream, String> {
    let url = ws_url(base)?;
    let request = url
        .into_client_request()
        .map_err(|_| "invalid websocket URL".to_string())?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_BODY_BYTES))
        .max_frame_size(Some(MAX_BODY_BYTES));
    let connect =
        tokio_tungstenite::connect_async_tls_with_config(request, Some(config), false, None);
    let (mut ws, _) = tokio::time::timeout(REQUEST_TIMEOUT, connect)
        .await
        .map_err(|_| "Home Assistant websocket connect timeout".to_string())?
        .map_err(|_| "Home Assistant websocket connect failed".to_string())?;

    let work = async {
        let first = recv_json(&mut ws).await?;
        if first.get("type").and_then(Value::as_str) != Some("auth_required") {
            return Err("unexpected Home Assistant websocket handshake".to_string());
        }
        send_json(&mut ws, json!({ "type": "auth", "access_token": token })).await?;
        let auth = recv_json(&mut ws).await?;
        if auth.get("type").and_then(Value::as_str) != Some("auth_ok") {
            return Err("Home Assistant websocket authentication failed".to_string());
        }
        Ok(())
    };
    tokio::time::timeout(REQUEST_TIMEOUT, work)
        .await
        .map_err(|_| "Home Assistant websocket timeout".to_string())??;
    Ok(ws)
}

async fn registry_calls(base: &Url, token: &str) -> Result<HashMap<String, Vec<Value>>, String> {
    const COMMANDS: [&str; 4] = [
        "config/entity_registry/list",
        "config/device_registry/list",
        "config/area_registry/list",
        "config/floor_registry/list",
    ];
    let work = async {
        let mut ws = ws_connect(base, token).await?;
        for (idx, cmd) in COMMANDS.iter().enumerate() {
            send_json(&mut ws, json!({ "id": idx + 1, "type": cmd })).await?;
        }
        let mut results = HashMap::new();
        let mut pending: HashMap<u64, &str> = COMMANDS
            .iter()
            .enumerate()
            .map(|(idx, cmd)| ((idx + 1) as u64, *cmd))
            .collect();
        while !pending.is_empty() {
            let msg = recv_json(&mut ws).await?;
            let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let Some(cmd) = pending.remove(&id) else {
                continue;
            };
            if msg.get("type").and_then(Value::as_str) != Some("result") {
                return Err(format!("invalid Home Assistant response for {cmd}"));
            }
            if msg.get("success").and_then(Value::as_bool) != Some(true) {
                return Err(format!("Home Assistant denied {cmd}"));
            }
            let list = msg
                .get("result")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| format!("invalid Home Assistant response for {cmd}"))?;
            results.insert(cmd.to_string(), list);
        }
        Ok(results)
    };
    tokio::time::timeout(REQUEST_TIMEOUT, work)
        .await
        .map_err(|_| "Home Assistant websocket timeout".to_string())?
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send_json(ws: &mut WsStream, value: Value) -> Result<(), String> {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .map_err(|_| "Home Assistant websocket send failed".to_string())
}

async fn recv_json(ws: &mut WsStream) -> Result<Value, String> {
    loop {
        let frame = ws
            .next()
            .await
            .ok_or_else(|| "Home Assistant websocket closed".to_string())?
            .map_err(|_| "Home Assistant websocket error".to_string())?;
        match frame {
            Message::Text(text) => {
                return serde_json::from_str(&text)
                    .map_err(|_| "invalid JSON from Home Assistant websocket".to_string());
            }
            Message::Close(_) => return Err("Home Assistant websocket closed".to_string()),
            _ => continue,
        }
    }
}

fn str_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// Fetch the read-only inventory of one Home Assistant instance.
pub async fn fetch_inventory(
    client: &Client,
    base_url: &str,
    token: &str,
) -> Result<Inventory, String> {
    let mut base = Url::parse(base_url).map_err(|_| "invalid site URL".to_string())?;
    base.set_query(None);
    base.set_fragment(None);
    if !base.path().ends_with('/') {
        let path = format!("{}/", base.path().trim_end_matches('/'));
        base.set_path(&path);
    }

    let config = get_json(client, &base, "api/config", token).await?;
    let states = get_json(client, &base, "api/states", token).await?;
    let states = states
        .as_array()
        .ok_or_else(|| "Home Assistant /api/states returned a non-array".to_string())?;
    if states.len() > 100_000 {
        return Err("Home Assistant returned too many entities".to_string());
    }

    const MAX_ENTRIES: usize = 100_000;
    let reg = registry_calls(&base, token).await?;
    let get_reg = |key: &str| -> Result<Vec<Value>, String> {
        let list = reg
            .get(key)
            .cloned()
            .ok_or_else(|| format!("missing Home Assistant registry response {key}"))?;
        if list.len() > MAX_ENTRIES {
            return Err("Home Assistant returned too many registry entries".to_string());
        }
        Ok(list)
    };
    let floors_raw = get_reg("config/floor_registry/list")?;
    let areas_raw = get_reg("config/area_registry/list")?;
    let devices_raw = get_reg("config/device_registry/list")?;
    let entities_raw = get_reg("config/entity_registry/list")?;

    let checked_id =
        |value: Option<String>, what: &str, max: usize| -> Result<Option<String>, String> {
            match value {
                None => Ok(None),
                Some(v) if v.is_empty() || v.chars().count() > max => Err(format!(
                    "Home Assistant returned an invalid {what} identifier"
                )),
                Some(v) => Ok(Some(v)),
            }
        };

    // Camera-device protection comes from the entity registry, not only from
    // cached states: a camera registered on a device but temporarily absent
    // from /api/states must still mark that device as carrying a camera.
    let mut camera_device_ids: HashSet<String> = HashSet::new();
    for entry in &entities_raw {
        let Some(entity_id) = str_field(entry, "entity_id") else {
            continue;
        };
        let is_camera = entity_id
            .split_once('.')
            .is_some_and(|(domain, _)| domain == "camera");
        if !is_camera {
            continue;
        }
        let device_id = match entry.get("device_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 128 => {
                Some(value.clone())
            }
            Some(_) => {
                return Err("Home Assistant returned an invalid device identifier".to_string());
            }
        };
        if let Some(device_id) = device_id {
            camera_device_ids.insert(device_id);
        }
    }

    let mut floors = Vec::with_capacity(floors_raw.len());
    for f in &floors_raw {
        let Some(floor_id) = checked_id(str_field(f, "floor_id"), "floor", 128)? else {
            continue;
        };
        floors.push(Floor {
            floor_id,
            name: str_field(f, "name").map(|n| truncate_chars(&n, 255)),
        });
    }
    let floor_names: HashMap<&str, Option<String>> = floors
        .iter()
        .map(|f| (f.floor_id.as_str(), f.name.clone()))
        .collect();

    let mut areas = Vec::with_capacity(areas_raw.len());
    for a in &areas_raw {
        let Some(area_id) = checked_id(str_field(a, "area_id"), "area", 128)? else {
            continue;
        };
        let floor_id = checked_id(str_field(a, "floor_id"), "floor reference", 128)?;
        areas.push(Area {
            area_id,
            name: str_field(a, "name").map(|n| truncate_chars(&n, 255)),
            floor_name: floor_id
                .as_deref()
                .and_then(|id| floor_names.get(id).cloned().flatten()),
            floor_id,
        });
    }
    let area_map: HashMap<&str, &Area> = areas.iter().map(|a| (a.area_id.as_str(), a)).collect();

    let mut devices = Vec::with_capacity(devices_raw.len());
    let mut device_area: HashMap<String, String> = HashMap::new();
    for device in &devices_raw {
        let Some(id) = str_field(device, "id") else {
            return Err("Home Assistant returned an invalid device identifier".to_string());
        };
        if id.is_empty() || id.chars().count() > 128 {
            return Err("Home Assistant returned an invalid device identifier".to_string());
        }
        let area_id = match str_field(device, "area_id") {
            None => None,
            Some(value) if value.is_empty() || value.chars().count() > 128 => {
                return Err("Home Assistant returned an invalid area identifier".to_string());
            }
            Some(value) => Some(value),
        };
        if let Some(area) = &area_id {
            device_area.insert(id.clone(), area.clone());
        }
        let name = str_field(device, "name_by_user")
            .filter(|n| !n.is_empty())
            .or_else(|| str_field(device, "name"))
            .map(|n| truncate_chars(&n, 255));
        let manufacturer = str_field(device, "manufacturer").map(|m| truncate_chars(&m, 128));
        let model = str_field(device, "model").map(|m| truncate_chars(&m, 128));
        let carries_camera = camera_device_ids.contains(&id);
        devices.push(Device {
            device_id: id,
            name,
            manufacturer,
            model,
            area_id,
            carries_camera,
        });
    }
    let mut entity_reg: HashMap<String, &Value> = HashMap::new();
    for entry in &entities_raw {
        if let Some(entity_id) = str_field(entry, "entity_id") {
            entity_reg.insert(entity_id, entry);
        }
    }

    let mut entities = Vec::with_capacity(states.len());
    for state in states {
        let Some(entity_id) = str_field(state, "entity_id") else {
            continue;
        };
        if entity_id.is_empty() || entity_id.chars().count() > 255 {
            return Err("Home Assistant returned an invalid entity identifier".to_string());
        }
        let entry = entity_reg.get(&entity_id).copied();
        let entity_device_id = match entry.and_then(|e| e.get("device_id")) {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 128 => {
                Some(value.clone())
            }
            Some(_) => {
                return Err("Home Assistant returned an invalid device identifier".to_string());
            }
        };
        let area_id = match entry.and_then(|e| str_field(e, "area_id")).or_else(|| {
            entity_device_id
                .as_deref()
                .and_then(|device_id| device_area.get(device_id).cloned())
        }) {
            None => None,
            Some(id) if id.is_empty() || id.chars().count() > 128 => {
                return Err("Home Assistant returned an invalid area identifier".to_string());
            }
            Some(id) => Some(id),
        };
        let area = area_id.as_deref().and_then(|id| area_map.get(id).copied());
        let floor_id = area.and_then(|a| a.floor_id.clone());
        let floor_name = area.and_then(|a| a.floor_name.clone());
        let friendly_name = state
            .get("attributes")
            .and_then(|attrs| attrs.get("friendly_name"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| entry.and_then(|e| str_field(e, "name")))
            .unwrap_or_else(|| entity_id.clone());
        let domain = entity_id
            .split_once('.')
            .map(|(d, _)| d.to_string())
            .unwrap_or_else(|| "unknown".to_string());

        let registry_identity = entry.and_then(|e| {
            let parts = ["id", "platform", "unique_id"].map(|key| str_field(e, key));
            parts
                .iter()
                .any(Option::is_some)
                .then(|| truncate_chars(&json!(parts).to_string(), 600))
        });
        entities.push(Entity {
            registry_identity,
            entity_id,
            domain: truncate_chars(&domain, 64),
            friendly_name: Some(truncate_chars(&friendly_name, 255)),
            state: str_field(state, "state").map(|s| truncate_chars(&s, 255)),
            device_id: entity_device_id,
            area_name: area.and_then(|a| a.name.clone()),
            area_id,
            floor_id,
            floor_name,
            last_updated: str_field(state, "last_updated").map(|v| truncate_chars(&v, 64)),
        });
    }

    Ok(Inventory {
        ha_version: str_field(&config, "version").map(|v| truncate_chars(&v, 64)),
        location_name: str_field(&config, "location_name").map(|v| truncate_chars(&v, 255)),
        floors,
        areas,
        devices,
        entities,
    })
}

/// Normalise a site URL to a base ending in a slash without query/fragment.
fn normalize_base_url(raw: &str) -> Result<Url, String> {
    let mut url = Url::parse(raw).map_err(|_| "invalid site URL".to_string())?;
    url.set_query(None);
    url.set_fragment(None);
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path().trim_end_matches('/'));
        url.set_path(&path);
    }
    Ok(url)
}

/// Fetch the current state of one entity from Home Assistant. Used by the
/// live dashboard snapshot (after permission filtering) and for read-back
/// after a restricted service call. Response bodies are tightly capped.
pub async fn fetch_state(
    client: &Client,
    base_url: &str,
    token: &str,
    entity_id: &str,
) -> Result<Value, String> {
    let base = normalize_base_url(base_url)?;
    let url = base
        .join(&format!("api/states/{entity_id}"))
        .map_err(|_| "invalid site URL".to_string())?;
    let response = client
        .get(url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|err| {
            format!(
                "Home Assistant state request failed: {}",
                safe_reqwest_error(&err)
            )
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "Home Assistant returned HTTP {} for entity state",
            status.as_u16()
        ));
    }
    let body = read_capped(response, 256 * 1024).await?;
    serde_json::from_slice(&body)
        .map_err(|_| "invalid JSON from Home Assistant for entity state".to_string())
}

/// A camera still fetched from Home Assistant. Only JPEG and PNG are accepted;
/// the bytes are returned to the caller and never stored or logged.
pub struct CameraSnapshot {
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

/// Fetch one camera still with the shared hardened client settings: GET only,
/// redirects disabled, bounded timeout and an 8 MiB body cap. Errors contain no
/// URL or token.
pub async fn fetch_camera_snapshot(
    client: &Client,
    base_url: &str,
    token: &str,
    entity_id: &str,
) -> Result<CameraSnapshot, String> {
    if entity_id.is_empty()
        || entity_id.len() > 255
        || !entity_id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.')
    {
        return Err("invalid camera entity".to_string());
    }
    let base = normalize_base_url(base_url)?;
    let url = base
        .join(&format!("api/camera_proxy/{entity_id}"))
        .map_err(|_| "invalid site URL".to_string())?;
    let response = client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| {
            format!(
                "Home Assistant camera snapshot request failed: {}",
                safe_reqwest_error(&err)
            )
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "Home Assistant returned HTTP {} for camera snapshot",
            status.as_u16()
        ));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase());
    let content_type = match content_type.as_deref() {
        Some("image/jpeg") => "image/jpeg",
        Some("image/png") => "image/png",
        _ => return Err("Home Assistant returned an unsupported camera image type".to_string()),
    };
    let bytes = read_capped(response, MAX_SNAPSHOT_BYTES).await?;
    if bytes.is_empty() {
        return Err("Home Assistant returned an empty camera image".to_string());
    }
    Ok(CameraSnapshot {
        content_type,
        bytes,
    })
}

fn rfc3339(unix: i64) -> Result<String, String> {
    time::OffsetDateTime::from_unix_timestamp(unix)
        .ok()
        .and_then(|at| {
            at.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .ok_or_else(|| "invalid timestamp".to_string())
}

/// Read one entity's pre-computed statistics over the read-only WebSocket.
/// The raw `result` object is returned; callers keep only the requested key.
pub async fn fetch_statistics(
    base_url: &str,
    token: &str,
    entity_id: &str,
    start: i64,
    end: i64,
    period: &str,
) -> Result<Value, String> {
    let base = normalize_base_url(base_url)?;
    let start_time = rfc3339(start)?;
    let end_time = rfc3339(end)?;
    let work = async {
        let mut ws = ws_connect(&base, token).await?;
        send_json(
            &mut ws,
            json!({
                "id": 1,
                "type": "recorder/statistics_during_period",
                "start_time": start_time,
                "end_time": end_time,
                "statistic_ids": [entity_id],
                "period": period,
                "types": ["mean", "min", "max"]
            }),
        )
        .await?;
        loop {
            let msg = recv_json(&mut ws).await?;
            if msg.get("id").and_then(Value::as_u64) != Some(1) {
                continue;
            }
            if msg.get("type").and_then(Value::as_str) != Some("result") {
                return Err("invalid Home Assistant statistics response".to_string());
            }
            if msg.get("success").and_then(Value::as_bool) != Some(true) {
                return Err("Home Assistant denied statistics".to_string());
            }
            return msg
                .get("result")
                .cloned()
                .ok_or_else(|| "missing Home Assistant statistics result".to_string());
        }
    };
    tokio::time::timeout(STATISTICS_TIMEOUT, work)
        .await
        .map_err(|_| "Home Assistant statistics timeout".to_string())?
}

/// Read one entity's state changes (GET only). The body is capped; a very
/// chatty entity over a long range fails instead of exhausting memory.
pub async fn fetch_history(
    client: &Client,
    base_url: &str,
    token: &str,
    entity_id: &str,
    start: i64,
    end: i64,
) -> Result<Value, String> {
    let base = normalize_base_url(base_url)?;
    let mut url = base
        .join(&format!("api/history/period/{}", rfc3339(start)?))
        .map_err(|_| "invalid site URL".to_string())?;
    url.query_pairs_mut()
        .append_pair("filter_entity_id", entity_id)
        .append_pair("end_time", &rfc3339(end)?)
        .append_key_only("minimal_response")
        .append_key_only("no_attributes");
    let response = client
        .get(url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|err| {
            format!(
                "Home Assistant history request failed: {}",
                safe_reqwest_error(&err)
            )
        })?;
    if !response.status().is_success() {
        return Err("Home Assistant history request was rejected".to_string());
    }
    let body = read_capped(response, 16 * 1024 * 1024).await?;
    serde_json::from_slice(&body).map_err(|_| "invalid history JSON".to_string())
}

/// Read all current states (GET only), capped.
pub async fn fetch_states(
    client: &Client,
    base_url: &str,
    token: &str,
) -> Result<Vec<Value>, String> {
    let url = normalize_base_url(base_url)?
        .join("api/states")
        .map_err(|_| "invalid site URL".to_string())?;
    let response = client
        .get(url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|err| {
            format!(
                "Home Assistant states request failed: {}",
                safe_reqwest_error(&err)
            )
        })?;
    if !response.status().is_success() {
        return Err("Home Assistant states request was rejected".to_string());
    }
    let body = read_capped(response, 16 * 1024 * 1024).await?;
    serde_json::from_slice(&body).map_err(|_| "invalid states JSON".to_string())
}

/// The instance's temperature unit (GET only).
pub async fn fetch_temperature_unit(
    client: &Client,
    base_url: &str,
    token: &str,
) -> Result<String, String> {
    let base = normalize_base_url(base_url)?;
    let config = get_json(client, &base, "api/config", token).await?;
    config
        .pointer("/unit_system/temperature")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Home Assistant reported no temperature unit".to_string())
}

/// Call one allowlisted Home Assistant service for a single entity. The caller
/// must validate domain/service/entity and authorization first. Redirects are
/// disabled and the bearer token is never included in errors.
pub async fn call_service(
    client: &Client,
    base_url: &str,
    token: &str,
    domain: &str,
    service: &str,
    entity_id: &str,
    data: Option<(&str, Value)>,
) -> Result<(), String> {
    let base = normalize_base_url(base_url)?;
    let url = base
        .join(&format!("api/services/{domain}/{service}"))
        .map_err(|_| "invalid site URL".to_string())?;
    let response = client
        .post(url)
        .bearer_auth(token)
        .json(&{
            let mut body = json!({ "entity_id": entity_id });
            if let Some((key, value)) = data {
                body[key] = value;
            }
            body
        })
        .send()
        .await
        .map_err(|err| {
            format!(
                "Home Assistant service call failed: {}",
                safe_reqwest_error(&err)
            )
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "Home Assistant returned HTTP {} for service call",
            status.as_u16()
        ));
    }
    let _ = read_capped(response, 256 * 1024).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation() {
        assert_eq!(
            validate_base_url(" https://ha.example/ha/ ").unwrap(),
            "https://ha.example/ha"
        );
        assert!(validate_base_url("ftp://ha.example").is_err());
        assert!(validate_base_url("https://user:pass@ha.example").is_err());
        assert!(validate_base_url("https://ha.example/?x=1").is_err());
        assert!(validate_base_url("not a url").is_err());
    }

    #[test]
    fn ws_url_keeps_path_prefix_and_port() {
        let base = Url::parse("https://ha.example:8123/ha/").unwrap();
        assert_eq!(
            ws_url(&base).unwrap(),
            "wss://ha.example:8123/ha/api/websocket"
        );
        let base = Url::parse("http://10.0.0.2:8123/").unwrap();
        assert_eq!(ws_url(&base).unwrap(), "ws://10.0.0.2:8123/api/websocket");
        let base = Url::parse("http://[::1]:8123/ha/").unwrap();
        assert_eq!(ws_url(&base).unwrap(), "ws://[::1]:8123/ha/api/websocket");
    }
}
