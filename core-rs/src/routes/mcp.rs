//! Minimal stateless streamable-HTTP MCP endpoint (JSON-RPC 2.0).
//!
//! Authentication uses scoped API bearer tokens (`ApiTokenAuth`). Every tool
//! reuses the same visibility and validation helpers as the REST API so an AI
//! client can never see more than its token owner could via REST.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sqlx::Row;

use crate::api_tokens::{ApiTokenAuth, SCOPE_READ_INVENTORY, SCOPE_WRITE_DASHBOARDS};
use crate::dashboards::{self, CreateDashboardInput, UpdateDashboardInput};
use crate::error::AppError;
use crate::state::AppState;
use crate::visibility;

const PROTOCOL_VERSION: &str = "2025-03-26";

fn ok_json(value: Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Response {
    ok_json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    }))
}

fn app_error_message(err: AppError) -> String {
    match err {
        AppError::Internal(_) => "internal error".to_string(),
        other => other.message().to_string(),
    }
}

fn tool_success(value: Value) -> Value {
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true
    })
}

fn require_scope(auth: &ApiTokenAuth, scope: &str) -> Result<(), String> {
    if auth.has_scope(scope) {
        Ok(())
    } else {
        Err(format!("missing required scope: {scope}"))
    }
}

fn require_write_admin(auth: &ApiTokenAuth) -> Result<(), String> {
    require_scope(auth, SCOPE_WRITE_DASHBOARDS)?;
    if !auth.user.is_admin {
        return Err("admin token owner required for write:dashboards".to_string());
    }
    Ok(())
}

fn required_string(args: &Value, key: &str) -> Result<String, String> {
    match args.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(Value::String(_)) | None | Some(Value::Null) => {
            Err(format!("{key} is required and must be a non-empty string"))
        }
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn optional_string(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn optional_bool(args: &Value, key: &str) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(format!("{key} must be a boolean")),
    }
}

fn optional_i64(args: &Value, key: &str) -> Result<Option<i64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be an integer")),
    }
}

fn optional_group_ids(args: &Value) -> Result<Option<Vec<String>>, String> {
    match args.get("group_ids") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err("group_ids must be an array of strings".to_string());
                };
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err("group_ids must be an array of strings".to_string()),
    }
}

fn tools_definition() -> Value {
    json!([
        {
            "name": "list_sites",
            "description": "List Home Assistant sites visible to the token owner (requires read:inventory). Non-admin owners receive a reduced summary without connection or count metadata.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_devices",
            "description": "List devices visible to the token owner for a site (requires read:inventory).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "site_id": { "type": "string" },
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" }
                },
                "required": ["site_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_entities",
            "description": "List entities visible to the token owner for a site (requires read:inventory).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "site_id": { "type": "string" },
                    "domain": { "type": "string" },
                    "area_id": { "type": "string" },
                    "q": { "type": "string" },
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" }
                },
                "required": ["site_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_areas",
            "description": "List areas and floors visible to the token owner for a site (requires read:inventory).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "site_id": { "type": "string" },
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" }
                },
                "required": ["site_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_groups",
            "description": "List groups (requires write:dashboards and an admin token owner).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_dashboards",
            "description": "List dashboards visible to the token owner without HTML bodies (requires read:inventory).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "create_dashboard",
            "description": "Create a sandboxed HTML dashboard (requires write:dashboards and an admin token owner). Sharing with non-admin groups requires acknowledge_data_disclosure=true from a trusted admin; dashboard HTML can contain copied privileged HA data and is NOT permission-filtered for viewers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "site_id": { "type": "string" },
                    "name": { "type": "string" },
                    "html": { "type": "string" },
                    "slug": { "type": "string" },
                    "group_ids": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "acknowledge_data_disclosure": { "type": "boolean" }
                },
                "required": ["site_id", "name", "html"],
                "additionalProperties": false
            }
        },
        {
            "name": "update_dashboard",
            "description": "Update a dashboard's name, HTML and/or group grants (requires write:dashboards and an admin token owner). Adding group grants or changing HTML of a shared dashboard requires acknowledge_data_disclosure=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "name": { "type": "string" },
                    "html": { "type": "string" },
                    "group_ids": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "acknowledge_data_disclosure": { "type": "boolean" }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        }
    ])
}

async fn call_tool(
    state: &AppState,
    auth: &ApiTokenAuth,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    match name {
        "list_sites" => {
            require_scope(auth, SCOPE_READ_INVENTORY)?;
            let limit = optional_i64(args, "limit")?;
            let offset = optional_i64(args, "offset")?;
            let (limit, offset) =
                visibility::validate_page(limit, offset).map_err(app_error_message)?;
            let (total, sites) =
                visibility::list_visible_sites_page(state, &auth.user, limit, offset)
                    .await
                    .map_err(app_error_message)?;
            let sites: Vec<_> = sites
                .iter()
                .map(|site| visibility::site_json_for_user(site, &auth.user))
                .collect();
            Ok(tool_success(json!({
                "total": total,
                "limit": limit,
                "offset": offset,
                "sites": sites,
            })))
        }
        "list_devices" => {
            require_scope(auth, SCOPE_READ_INVENTORY)?;
            let site_id = required_string(args, "site_id")?;
            let limit = optional_i64(args, "limit")?;
            let offset = optional_i64(args, "offset")?;
            let (limit, offset) =
                visibility::validate_page(limit, offset).map_err(app_error_message)?;
            let (total, devices) =
                visibility::list_visible_devices_page(state, &site_id, &auth.user, limit, offset)
                    .await
                    .map_err(app_error_message)?
                    .ok_or_else(|| "site not found".to_string())?;
            Ok(tool_success(json!({
                "site_id": site_id,
                "total": total,
                "limit": limit,
                "offset": offset,
                "devices": devices,
            })))
        }
        "list_entities" => {
            require_scope(auth, SCOPE_READ_INVENTORY)?;
            let site_id = required_string(args, "site_id")?;
            let domain = optional_string(args, "domain")?;
            let area_id = optional_string(args, "area_id")?;
            let q = optional_string(args, "q")?;
            let limit = optional_i64(args, "limit")?;
            let offset = optional_i64(args, "offset")?;
            let filters = visibility::validate_entity_filters(
                domain.as_deref(),
                area_id.as_deref(),
                q.as_deref(),
                limit,
                offset,
            )
            .map_err(app_error_message)?;
            let page = visibility::list_visible_entities(state, &site_id, &auth.user, &filters)
                .await
                .map_err(app_error_message)?
                .ok_or_else(|| "site not found".to_string())?;
            Ok(tool_success(
                serde_json::to_value(page).unwrap_or(Value::Null),
            ))
        }
        "list_areas" => {
            require_scope(auth, SCOPE_READ_INVENTORY)?;
            let site_id = required_string(args, "site_id")?;
            let limit = optional_i64(args, "limit")?;
            let offset = optional_i64(args, "offset")?;
            let (limit, offset) =
                visibility::validate_page(limit, offset).map_err(app_error_message)?;
            let page =
                visibility::list_visible_areas_page(state, &site_id, &auth.user, limit, offset)
                    .await
                    .map_err(app_error_message)?
                    .ok_or_else(|| "site not found".to_string())?;
            Ok(tool_success(
                serde_json::to_value(page).unwrap_or(Value::Null),
            ))
        }
        "list_groups" => {
            require_write_admin(auth)?;
            let limit = optional_i64(args, "limit")?;
            let offset = optional_i64(args, "offset")?;
            let (limit, offset) =
                visibility::validate_page(limit, offset).map_err(app_error_message)?;
            let mut tx = state
                .pool
                .begin()
                .await
                .map_err(AppError::from)
                .map_err(app_error_message)?;
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM groups")
                .fetch_one(&mut *tx)
                .await
                .map_err(AppError::from)
                .map_err(app_error_message)?;
            let rows = sqlx::query(
                "SELECT id, name, description FROM groups ORDER BY name, id LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await
            .map_err(AppError::from)
            .map_err(app_error_message)?;
            tx.commit()
                .await
                .map_err(AppError::from)
                .map_err(app_error_message)?;
            let groups = rows
                .iter()
                .map(|row| {
                    Ok(json!({
                        "id": row.try_get::<String, _>("id").map_err(|_| AppError::Internal("internal error".to_string()))?,
                        "name": row.try_get::<String, _>("name").map_err(|_| AppError::Internal("internal error".to_string()))?,
                        "description": row.try_get::<Option<String>, _>("description").map_err(|_| AppError::Internal("internal error".to_string()))?,
                    }))
                })
                .collect::<Result<Vec<_>, AppError>>()
                .map_err(app_error_message)?;
            Ok(tool_success(json!({
                "total": total,
                "limit": limit,
                "offset": offset,
                "groups": groups,
            })))
        }
        "list_dashboards" => {
            require_scope(auth, SCOPE_READ_INVENTORY)?;
            let limit = optional_i64(args, "limit")?;
            let offset = optional_i64(args, "offset")?;
            let (limit, offset) =
                visibility::validate_page(limit, offset).map_err(app_error_message)?;
            let (total, dashboards) = dashboards::list_dashboards(state, &auth.user, limit, offset)
                .await
                .map_err(app_error_message)?;
            Ok(tool_success(json!({
                "total": total,
                "limit": limit,
                "offset": offset,
                "dashboards": dashboards,
            })))
        }
        "create_dashboard" => {
            require_write_admin(auth)?;
            let site_id = required_string(args, "site_id")?;
            let name = required_string(args, "name")?;
            let html = required_string(args, "html")?;
            let slug = optional_string(args, "slug")?;
            let group_ids = optional_group_ids(args)?;
            let acknowledge_data_disclosure = optional_bool(args, "acknowledge_data_disclosure")?;
            let view = dashboards::create_dashboard(
                state,
                &auth.user.id,
                CreateDashboardInput {
                    site_id,
                    name,
                    html,
                    slug,
                    group_ids,
                    acknowledge_data_disclosure,
                },
            )
            .await
            .map_err(app_error_message)?;
            Ok(tool_success(
                serde_json::to_value(view).unwrap_or(Value::Null),
            ))
        }
        "update_dashboard" => {
            require_write_admin(auth)?;
            let id = required_string(args, "id")?;
            let name = optional_string(args, "name")?;
            let html = optional_string(args, "html")?;
            let group_ids = optional_group_ids(args)?;
            let acknowledge_data_disclosure = optional_bool(args, "acknowledge_data_disclosure")?;
            let view = dashboards::update_dashboard(
                state,
                &id,
                UpdateDashboardInput {
                    name,
                    slug: None,
                    html,
                    group_ids,
                    acknowledge_data_disclosure,
                },
            )
            .await
            .map_err(app_error_message)?;
            Ok(tool_success(
                serde_json::to_value(view).unwrap_or(Value::Null),
            ))
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

const TOOL_NAMES: [&str; 8] = [
    "list_sites",
    "list_devices",
    "list_entities",
    "list_areas",
    "list_groups",
    "list_dashboards",
    "create_dashboard",
    "update_dashboard",
];

pub async fn mcp_endpoint(
    State(state): State<AppState>,
    auth: ApiTokenAuth,
    body: Bytes,
) -> Response {
    let request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return rpc_error(Value::Null, -32700, "Parse error"),
    };
    let Some(object) = request.as_object() else {
        return rpc_error(Value::Null, -32600, "Invalid Request");
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let has_id = object.contains_key("id");
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return rpc_error(id, -32600, "Invalid Request");
    }
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return rpc_error(id, -32600, "Invalid Request");
    };
    if method == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }
    if !has_id {
        return StatusCode::ACCEPTED.into_response();
    }

    match method {
        "initialize" => ok_json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "castellan",
                    "version": crate::VERSION
                }
            }
        })),
        "ping" => ok_json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => ok_json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tools_definition() }
        })),
        "tools/call" => {
            let Some(params) = request.get("params").and_then(Value::as_object) else {
                return rpc_error(id, -32602, "Invalid params");
            };
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return rpc_error(id, -32602, "Invalid params");
            };
            if !TOOL_NAMES.contains(&name) {
                return rpc_error(id, -32602, &format!("Unknown tool: {name}"));
            }
            let empty = serde_json::Map::new();
            let args_value = match params.get("arguments") {
                None | Some(Value::Null) => Value::Object(empty),
                Some(Value::Object(map)) => Value::Object(map.clone()),
                Some(_) => return rpc_error(id, -32602, "Invalid params"),
            };
            let result = match call_tool(&state, &auth, name, &args_value).await {
                Ok(value) => value,
                Err(message) => tool_error(&message),
            };
            ok_json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }))
        }
        _ => rpc_error(id, -32601, "Method not found"),
    }
}
