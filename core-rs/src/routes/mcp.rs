//! Minimal stateless streamable-HTTP MCP endpoint (JSON-RPC 2.0).
//!
//! Authentication uses scoped API bearer tokens (`ApiTokenAuth`). Every tool
//! reuses the same visibility and validation helpers as the REST API so an AI
//! client can never see more than its token owner could via REST.
//! Source-available, All Rights Reserved (see LICENSE).

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{HeaderMap, HeaderValue, WWW_AUTHENTICATE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sqlx::Row;

use crate::api_tokens::{
    self, ApiTokenAuth, SCOPE_READ_INVENTORY, SCOPE_WRITE_BUCKETS, SCOPE_WRITE_DASHBOARDS,
};
use crate::dashboards::{self, CreateDashboardInput, UpdateDashboardInput, WriteAuth};
use crate::error::AppError;
use crate::state::AppState;
use crate::visibility;

const PROTOCOL_VERSION: &str = "2025-03-26";
/// Bound JSON-RPC batch fan-out and aggregate response bytes so an
/// authenticated client cannot turn one acceptable request body into unbounded
/// response memory by fanning out many tool calls.
pub const MAX_MCP_BATCH_ITEMS: usize = 32;
pub const MAX_MCP_RESPONSE_BYTES: usize = 1_048_576;
/// Headroom reserved before executing a batch item that may mutate state, so
/// an exhausted response budget rejects the write *before* its side effect
/// rather than committing a write whose response cannot be returned. Dashboard
/// write responses are metadata-only and well below this bound.
const MAX_MCP_WRITE_RESPONSE_BYTES: usize = 64 * 1024;
/// Space kept within the aggregate cap for a compact terminal/error response.
const RESPONSE_ERROR_RESERVE: usize = 1024;
const RPC_AUTH_ERROR_CODE: i64 = -32001;

enum CallFailure {
    Tool(String),
    Auth(AppError),
}

impl From<String> for CallFailure {
    fn from(message: String) -> Self {
        CallFailure::Tool(message)
    }
}

fn ok_json(value: Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

fn mcp_auth_response(err: AppError) -> Response {
    let status = err.status_and_code().0;
    let mut response = err.into_response();
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"castellan\""),
        );
    }
    response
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
    require_write_admin_scoped(auth, SCOPE_WRITE_DASHBOARDS)
}

fn require_write_admin_scoped(auth: &ApiTokenAuth, scope: &str) -> Result<(), String> {
    require_scope(auth, scope)?;
    if !auth.user.is_admin {
        return Err(format!("admin token owner required for {scope}"));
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

fn optional_optional_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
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

const DASHBOARD_GUIDE: &str = include_str!("../../docs/dashboard-guide.md");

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
            "description": "List devices visible to the token owner for a site (requires read:inventory). Optional filters: q searches device name, ID, manufacturer, model, area, floor and entity names; area_id, floor_id and bucket_id narrow results.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "site_id": { "type": "string" },
                    "q": { "type": "string" },
                    "area_id": { "type": "string" },
                    "floor_id": { "type": "string" },
                    "bucket_id": { "type": "string" },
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
            "description": "List areas and floors visible to the token owner for a site (requires read:inventory). Areas and floors are paginated independently via area_limit/area_offset and floor_limit/floor_offset; legacy limit/offset only set defaults for both.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "site_id": { "type": "string" },
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" },
                    "area_limit": { "type": "integer" },
                    "area_offset": { "type": "integer" },
                    "floor_limit": { "type": "integer" },
                    "floor_offset": { "type": "integer" }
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
            "name": "list_buckets",
            "description": "List buckets with their direct user roles and group roles (requires read:inventory and an admin token owner).",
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
            "name": "create_bucket",
            "description": "Create a bucket, optionally under a parent bucket (requires write:buckets and an admin token owner). Bucket roles never inherit from parent buckets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "parent_id": { "type": "string" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        },
        {
            "name": "update_bucket",
            "description": "Update a bucket's name and/or parent bucket (requires write:buckets and an admin token owner). Send at most one of parent_id or clear_parent=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "name": { "type": "string" },
                    "parent_id": { "type": "string" },
                    "clear_parent": { "type": "boolean" }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        },
        {
            "name": "set_device_bucket",
            "description": "Assign or move a device to a bucket (requires write:buckets and an admin token owner). Returns the stored assignment read back from the database.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "site_id": { "type": "string" },
                    "device_id": { "type": "string" },
                    "bucket_id": { "type": "string" }
                },
                "required": ["site_id", "device_id", "bucket_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "set_bucket_user_role",
            "description": "Assign or change a user's direct role on a bucket: viewer or interacter (requires write:buckets and an admin token owner). Returns the stored role read back from the database. Effective access is the highest of the user's direct role and group roles.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket_id": { "type": "string" },
                    "user_id": { "type": "string" },
                    "role": { "type": "string", "enum": ["viewer", "interacter"] }
                },
                "required": ["bucket_id", "user_id", "role"],
                "additionalProperties": false
            }
        },
        {
            "name": "remove_bucket_user_role",
            "description": "Remove a user's direct role from a bucket (requires write:buckets and an admin token owner). Returns confirmation after verifying the assignment is absent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket_id": { "type": "string" },
                    "user_id": { "type": "string" }
                },
                "required": ["bucket_id", "user_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "set_bucket_group_role",
            "description": "Assign or change a group's role on a bucket: viewer or interacter (requires write:buckets and an admin token owner). Returns the stored role read back from the database. Group roles apply immediately to all current members; they never inherit from parent buckets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket_id": { "type": "string" },
                    "group_id": { "type": "string" },
                    "role": { "type": "string", "enum": ["viewer", "interacter"] }
                },
                "required": ["bucket_id", "group_id", "role"],
                "additionalProperties": false
            }
        },
        {
            "name": "remove_bucket_group_role",
            "description": "Remove a group's role from a bucket (requires write:buckets and an admin token owner). Returns confirmation after verifying the assignment is absent; access changes immediately for its members.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket_id": { "type": "string" },
                    "group_id": { "type": "string" }
                },
                "required": ["bucket_id", "group_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "get_dashboard_guide",
            "description": "Read the dashboard authoring guide: widgets, warnings, conditional and clickable content. Call this before writing dashboard HTML.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "create_dashboard",
            "description": "Create a sandboxed HTML dashboard spanning all sites (requires write:dashboards and an admin token owner). Sharing with non-admin groups or all active users (is_public=true) requires acknowledge_data_disclosure=true from a trusted admin; dashboard HTML can contain copied privileged HA data and is NOT permission-filtered for viewers. Call get_dashboard_guide first for widgets and dynamic behaviour.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "html": { "type": "string" },
                    "slug": { "type": "string" },
                    "group_ids": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "is_public": { "type": "boolean" },
                    "acknowledge_data_disclosure": { "type": "boolean" }
                },
                "required": ["name", "html"],
                "additionalProperties": false
            }
        },
        {
            "name": "update_dashboard",
            "description": "Update a dashboard's name, slug, HTML, free-for-all access and/or group grants (requires write:dashboards and an admin token owner). expected_revision is required and must match the dashboard's current revision; a stale revision returns an error instead of overwriting another edit. Free-for-all access and group grants are exclusive. Enabling free-for-all, adding group grants, or changing HTML of a shared dashboard requires acknowledge_data_disclosure=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "expected_revision": { "type": "integer" },
                    "name": { "type": "string" },
                    "slug": { "type": "string" },
                    "html": { "type": "string" },
                    "group_ids": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "is_public": { "type": "boolean" },
                    "acknowledge_data_disclosure": { "type": "boolean" }
                },
                "required": ["id", "expected_revision"],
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
) -> Result<Value, CallFailure> {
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
            let q = optional_string(args, "q")?;
            let area_id = optional_string(args, "area_id")?;
            let floor_id = optional_string(args, "floor_id")?;
            let bucket_id = optional_string(args, "bucket_id")?;
            let limit = optional_i64(args, "limit")?;
            let offset = optional_i64(args, "offset")?;
            let filters = visibility::validate_device_filters(
                q.as_deref(),
                area_id.as_deref(),
                floor_id.as_deref(),
                bucket_id.as_deref(),
                limit,
                offset,
            )
            .map_err(app_error_message)?;
            let (total, devices) =
                visibility::list_visible_devices_page(state, &site_id, &auth.user, &filters)
                    .await
                    .map_err(app_error_message)?
                    .ok_or_else(|| "site not found".to_string())?;
            Ok(tool_success(json!({
                "site_id": site_id,
                "total": total,
                "limit": filters.limit,
                "offset": filters.offset,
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
            let area_limit = optional_i64(args, "area_limit")?;
            let area_offset = optional_i64(args, "area_offset")?;
            let floor_limit = optional_i64(args, "floor_limit")?;
            let floor_offset = optional_i64(args, "floor_offset")?;
            let (area_limit, area_offset, floor_limit, floor_offset) =
                visibility::validate_area_page_params(
                    limit,
                    offset,
                    area_limit,
                    area_offset,
                    floor_limit,
                    floor_offset,
                )
                .map_err(app_error_message)?;
            let page = visibility::list_visible_areas_page(
                state,
                &site_id,
                &auth.user,
                area_limit,
                area_offset,
                floor_limit,
                floor_offset,
            )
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
        "get_dashboard_guide" => {
            // Static documentation: any valid token may read it.
            Ok(tool_success(json!({ "markdown": DASHBOARD_GUIDE })))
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
        "list_buckets" => {
            require_scope(auth, SCOPE_READ_INVENTORY)?;
            if !auth.user.is_admin {
                return Err("admin token owner required for list_buckets"
                    .to_string()
                    .into());
            }
            let limit = optional_i64(args, "limit")?;
            let offset = optional_i64(args, "offset")?;
            let (limit, offset) =
                visibility::validate_page(limit, offset).map_err(app_error_message)?;
            let all = crate::routes::buckets::list_bucket_views(state)
                .await
                .map_err(app_error_message)?;
            let total = all.len();
            let buckets: Vec<_> = all
                .into_iter()
                .skip(offset as usize)
                .take(limit as usize)
                .collect();
            Ok(tool_success(json!({
                "total": total,
                "limit": limit,
                "offset": offset,
                "buckets": buckets,
            })))
        }
        "create_bucket" => {
            require_write_admin_scoped(auth, SCOPE_WRITE_BUCKETS)?;
            let name = required_string(args, "name")?;
            let parent_id = optional_string(args, "parent_id")?;
            let write_auth = WriteAuth::token(&auth.token_hash, SCOPE_WRITE_BUCKETS, true);
            let view = crate::routes::buckets::create_bucket_authorized(
                state,
                &write_auth,
                &name,
                parent_id.as_deref(),
            )
            .await
            .map_err(map_dashboard_write_error)?;
            Ok(tool_success(
                serde_json::to_value(view).unwrap_or(Value::Null),
            ))
        }
        "update_bucket" => {
            require_write_admin_scoped(auth, SCOPE_WRITE_BUCKETS)?;
            let id = required_string(args, "id")?;
            let name = optional_string(args, "name")?;
            let parent_id = optional_string(args, "parent_id")?;
            let clear_parent = optional_bool(args, "clear_parent")?;
            let write_auth = WriteAuth::token(&auth.token_hash, SCOPE_WRITE_BUCKETS, true);
            let view = crate::routes::buckets::update_bucket_authorized(
                state,
                &write_auth,
                &id,
                crate::routes::buckets::UpdateBucketRequest {
                    name,
                    parent_id,
                    clear_parent,
                },
            )
            .await
            .map_err(map_dashboard_write_error)?;
            Ok(tool_success(
                serde_json::to_value(view).unwrap_or(Value::Null),
            ))
        }
        "set_device_bucket" => {
            require_write_admin_scoped(auth, SCOPE_WRITE_BUCKETS)?;
            let site_id = required_string(args, "site_id")?;
            let device_id = required_string(args, "device_id")?;
            let bucket_id = required_string(args, "bucket_id")?;
            let write_auth = WriteAuth::token(&auth.token_hash, SCOPE_WRITE_BUCKETS, true);
            let stored = crate::routes::buckets::set_device_bucket_authorized(
                state,
                &write_auth,
                &site_id,
                &device_id,
                &bucket_id,
            )
            .await
            .map_err(map_dashboard_write_error)?;
            Ok(tool_success(json!({
                "site_id": site_id,
                "device_id": device_id,
                "bucket_id": stored.0,
                "bucket_name": stored.1,
            })))
        }
        "set_bucket_user_role" => {
            require_write_admin_scoped(auth, SCOPE_WRITE_BUCKETS)?;
            let bucket_id = required_string(args, "bucket_id")?;
            let user_id = required_string(args, "user_id")?;
            let role = required_string(args, "role")?;
            let write_auth = WriteAuth::token(&auth.token_hash, SCOPE_WRITE_BUCKETS, true);
            let stored = crate::routes::buckets::put_bucket_role_authorized(
                state,
                &write_auth,
                &bucket_id,
                &user_id,
                &role,
            )
            .await
            .map_err(map_dashboard_write_error)?;
            Ok(tool_success(stored))
        }
        "remove_bucket_user_role" => {
            require_write_admin_scoped(auth, SCOPE_WRITE_BUCKETS)?;
            let bucket_id = required_string(args, "bucket_id")?;
            let user_id = required_string(args, "user_id")?;
            let write_auth = WriteAuth::token(&auth.token_hash, SCOPE_WRITE_BUCKETS, true);
            let removed = crate::routes::buckets::delete_bucket_role_authorized(
                state,
                &write_auth,
                &bucket_id,
                &user_id,
            )
            .await
            .map_err(map_dashboard_write_error)?;
            Ok(tool_success(removed))
        }
        "set_bucket_group_role" => {
            require_write_admin_scoped(auth, SCOPE_WRITE_BUCKETS)?;
            let bucket_id = required_string(args, "bucket_id")?;
            let group_id = required_string(args, "group_id")?;
            let role = required_string(args, "role")?;
            let write_auth = WriteAuth::token(&auth.token_hash, SCOPE_WRITE_BUCKETS, true);
            let stored = crate::routes::buckets::put_bucket_group_role_authorized(
                state,
                &write_auth,
                &bucket_id,
                &group_id,
                &role,
            )
            .await
            .map_err(map_dashboard_write_error)?;
            Ok(tool_success(stored))
        }
        "remove_bucket_group_role" => {
            require_write_admin_scoped(auth, SCOPE_WRITE_BUCKETS)?;
            let bucket_id = required_string(args, "bucket_id")?;
            let group_id = required_string(args, "group_id")?;
            let write_auth = WriteAuth::token(&auth.token_hash, SCOPE_WRITE_BUCKETS, true);
            let removed = crate::routes::buckets::delete_bucket_group_role_authorized(
                state,
                &write_auth,
                &bucket_id,
                &group_id,
            )
            .await
            .map_err(map_dashboard_write_error)?;
            Ok(tool_success(removed))
        }
        "create_dashboard" => {
            require_write_admin(auth)?;
            if args.get("site_id").is_some() {
                return Err(
                    "site_id is no longer accepted for dashboards (dashboards are global)"
                        .to_string()
                        .into(),
                );
            }
            let name = required_string(args, "name")?;
            let html = required_string(args, "html")?;
            let slug = optional_string(args, "slug")?;
            let group_ids = optional_group_ids(args)?;
            let is_public = optional_optional_bool(args, "is_public")?.unwrap_or(false);
            let acknowledge_data_disclosure = optional_bool(args, "acknowledge_data_disclosure")?;
            let write_auth = WriteAuth::token(&auth.token_hash, SCOPE_WRITE_DASHBOARDS, true);
            let view = dashboards::create_dashboard(
                state,
                &auth.user.id,
                CreateDashboardInput {
                    name,
                    html,
                    slug,
                    group_ids,
                    is_public,
                    acknowledge_data_disclosure,
                },
                Some(&write_auth),
            )
            .await
            .map_err(map_dashboard_write_error)?;
            Ok(tool_success(
                serde_json::to_value(view).unwrap_or(Value::Null),
            ))
        }
        "update_dashboard" => {
            require_write_admin(auth)?;
            if args.get("site_id").is_some() {
                return Err(
                    "site_id is no longer accepted for dashboards (dashboards are global)"
                        .to_string()
                        .into(),
                );
            }
            let id = required_string(args, "id")?;
            let expected_revision = optional_i64(args, "expected_revision")?
                .ok_or_else(|| "expected_revision is required for dashboard updates".to_string())?;
            let name = optional_string(args, "name")?;
            let slug = optional_string(args, "slug")?;
            let html = optional_string(args, "html")?;
            let group_ids = optional_group_ids(args)?;
            let is_public = optional_optional_bool(args, "is_public")?;
            let acknowledge_data_disclosure = optional_bool(args, "acknowledge_data_disclosure")?;
            let write_auth = WriteAuth::token(&auth.token_hash, SCOPE_WRITE_DASHBOARDS, true);
            let view = dashboards::update_dashboard(
                state,
                &id,
                UpdateDashboardInput {
                    expected_revision,
                    name,
                    slug,
                    html,
                    group_ids,
                    is_public,
                    acknowledge_data_disclosure,
                },
                Some(&write_auth),
            )
            .await
            .map_err(map_dashboard_write_error)?;
            Ok(tool_success(
                serde_json::to_value(view).unwrap_or(Value::Null),
            ))
        }
        _ => Err(format!("unknown tool: {name}").into()),
    }
}

fn map_dashboard_write_error(err: AppError) -> CallFailure {
    match err {
        AppError::Unauthorized(_) | AppError::Forbidden(_) => CallFailure::Auth(err),
        other => CallFailure::Tool(app_error_message(other)),
    }
}

const TOOL_NAMES: [&str; 17] = [
    "list_sites",
    "list_devices",
    "list_entities",
    "list_areas",
    "list_groups",
    "list_buckets",
    "create_bucket",
    "update_bucket",
    "set_device_bucket",
    "set_bucket_user_role",
    "remove_bucket_user_role",
    "set_bucket_group_role",
    "remove_bucket_group_role",
    "list_dashboards",
    "get_dashboard_guide",
    "create_dashboard",
    "update_dashboard",
];

fn rpc_error_value(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

fn valid_rpc_id(value: &Value) -> bool {
    matches!(value, Value::Null | Value::String(_) | Value::Number(_))
}

fn request_error_id(request: &Value) -> Value {
    match request.get("id") {
        Some(id) if valid_rpc_id(id) => id.clone(),
        _ => Value::Null,
    }
}

/// A JSON-RPC response received from the client (e.g. a reply to a server
/// request) has `jsonrpc`, a valid `id`, and exactly one of `result`/`error`;
/// it must be accepted without producing a response body (HTTP 202).
fn valid_rpc_response(object: &serde_json::Map<String, Value>) -> bool {
    let Some(id) = object.get("id") else {
        return false;
    };
    if !valid_rpc_id(id) {
        return false;
    }
    let has_result = object.contains_key("result");
    let has_error = object.contains_key("error");
    if has_result == has_error {
        return false;
    }
    if !has_error {
        return true;
    }
    let Some(error) = object.get("error").and_then(Value::as_object) else {
        return false;
    };
    error.get("code").and_then(Value::as_i64).is_some()
        && error.get("message").and_then(Value::as_str).is_some()
}

struct CountingWriter {
    len: usize,
}

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.len = self.len.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serialized JSON size without allocating a second copy of the value.
fn serialized_len(value: &Value) -> usize {
    let mut writer = CountingWriter { len: 0 };
    let _ = serde_json::to_writer(&mut writer, value);
    writer.len
}

fn is_write_tool_call(request: &Value) -> bool {
    request.get("method").and_then(Value::as_str) == Some("tools/call")
        && request
            .get("params")
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|name| {
                matches!(
                    name,
                    "create_dashboard"
                        | "update_dashboard"
                        | "create_bucket"
                        | "update_bucket"
                        | "set_device_bucket"
                        | "set_bucket_user_role"
                        | "remove_bucket_user_role"
                        | "set_bucket_group_role"
                        | "remove_bucket_group_role"
                )
            })
}

/// Validate the advertised MCP initialize lifecycle. The server advertises a
/// single protocol version (`2025-03-26`), so protocol negotiation returns that
/// version (which also satisfies a client asking for it). Malformed optional
/// fields are rejected as Invalid params.
fn negotiated_protocol_version(params: Option<&Value>) -> Result<&'static str, &'static str> {
    let Some(params) = params else {
        return Ok(PROTOCOL_VERSION);
    };
    let Some(object) = params.as_object() else {
        return Err("Invalid params");
    };
    if let Some(version) = object.get("protocolVersion") {
        match version {
            Value::String(value) if !value.is_empty() => {}
            _ => return Err("Invalid params"),
        }
    }
    if object
        .get("capabilities")
        .is_some_and(|value| !value.is_object())
    {
        return Err("Invalid params");
    }
    if object
        .get("clientInfo")
        .is_some_and(|value| !value.is_object())
    {
        return Err("Invalid params");
    }
    Ok(PROTOCOL_VERSION)
}

/// Append `value` to a batch response while keeping the aggregate serialized
/// output within the cap. Returns false if it would not fit.
fn append_with_budget(
    responses: &mut Vec<Value>,
    used: &mut usize,
    limit: usize,
    value: Value,
) -> bool {
    let separator = usize::from(!responses.is_empty());
    let size = serialized_len(&value);
    let Some(next) = used
        .checked_add(separator)
        .and_then(|n| n.checked_add(size))
    else {
        return false;
    };
    if next > limit {
        return false;
    }
    *used = next;
    responses.push(value);
    true
}

/// Process one JSON-RPC message. Returns `Ok(None)` for notifications/responses
/// that must not produce a body (HTTP 202 when nothing else is in the batch).
async fn process_message(
    state: &AppState,
    auth: &ApiTokenAuth,
    request: &Value,
) -> Result<Option<Value>, CallFailure> {
    let Some(object) = request.as_object() else {
        return Ok(Some(rpc_error_value(
            Value::Null,
            -32600,
            "Invalid Request",
        )));
    };
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Ok(Some(rpc_error_value(
            Value::Null,
            -32600,
            "Invalid Request",
        )));
    }
    let has_id = object.contains_key("id");
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    if has_id && !valid_rpc_id(&id) {
        return Ok(Some(rpc_error_value(
            Value::Null,
            -32600,
            "Invalid Request",
        )));
    }
    if !object.contains_key("method") {
        if valid_rpc_response(object) {
            return Ok(None);
        }
        return Ok(Some(rpc_error_value(
            request_error_id(request),
            -32600,
            "Invalid Request",
        )));
    }
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return Ok(Some(rpc_error_value(
            request_error_id(request),
            -32600,
            "Invalid Request",
        )));
    };
    if method == "notifications/initialized" {
        if has_id {
            return Ok(Some(rpc_error_value(id, -32600, "Invalid Request")));
        }
        return Ok(None);
    }
    if !has_id {
        return Ok(None);
    }

    match method {
        "initialize" => match negotiated_protocol_version(request.get("params")) {
            Ok(protocol_version) => Ok(Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "castellan",
                        "version": crate::VERSION
                    }
                }
            }))),
            Err(message) => Ok(Some(rpc_error_value(id, -32602, message))),
        },
        "ping" => Ok(Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        }))),
        "tools/list" => Ok(Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tools_definition() }
        }))),
        "tools/call" => {
            let Some(params) = request.get("params").and_then(Value::as_object) else {
                return Ok(Some(rpc_error_value(id, -32602, "Invalid params")));
            };
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Ok(Some(rpc_error_value(id, -32602, "Invalid params")));
            };
            if !TOOL_NAMES.contains(&name) {
                return Ok(Some(rpc_error_value(
                    id,
                    -32602,
                    &format!("Unknown tool: {name}"),
                )));
            }
            let empty = serde_json::Map::new();
            let args_value = match params.get("arguments") {
                None | Some(Value::Null) => Value::Object(empty),
                Some(Value::Object(map)) => Value::Object(map.clone()),
                Some(_) => return Ok(Some(rpc_error_value(id, -32602, "Invalid params"))),
            };
            let result = match call_tool(state, auth, name, &args_value).await {
                Ok(value) => value,
                Err(CallFailure::Tool(message)) => tool_error(&message),
                Err(CallFailure::Auth(err)) => return Err(CallFailure::Auth(err)),
            };
            Ok(Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            })))
        }
        _ => Ok(Some(rpc_error_value(id, -32601, "Method not found"))),
    }
}

/// Stateless streamable-HTTP MCP endpoint.
///
/// Linearization: the request body is fully collected before bearer-token
/// authentication runs (`body: Bytes` extractor), so a client stalls uploads
/// cannot reserve authorization that is later revoked/demoted; the live token
/// and owner state are read after the body arrives. Reads/tools are then
/// authorized at this post-body check (a revocation committed before the check
/// rejects the request; one committed after it is ordered after the request).
/// Privileged dashboard writes re-run the same live token/owner/scope check
/// inside their BEGIN IMMEDIATE mutation transaction, so they linearize with
/// revocation/demotion: either the write commits before the revocation or the
/// revocation wins and the write is rejected.
pub async fn mcp_endpoint(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token_hash = match api_tokens::bearer_token_hash(&headers) {
        Ok(hash) => hash,
        Err(err) => return mcp_auth_response(err),
    };
    let auth = match api_tokens::authenticate_bearer(&state.pool, &token_hash).await {
        Ok(auth) => auth,
        Err(err) => return mcp_auth_response(err),
    };
    let request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return rpc_error(Value::Null, -32700, "Parse error"),
    };
    match request {
        Value::Array(items) => {
            if items.is_empty() {
                return rpc_error(Value::Null, -32600, "Invalid Request");
            }
            if items.len() > MAX_MCP_BATCH_ITEMS {
                return rpc_error(
                    Value::Null,
                    -32600,
                    &format!("Invalid Request: batch exceeds {MAX_MCP_BATCH_ITEMS} messages"),
                );
            }
            let mut responses = Vec::new();
            // `[...]` overhead; leave enough headroom for a compact terminal error.
            let normal_limit = MAX_MCP_RESPONSE_BYTES.saturating_sub(RESPONSE_ERROR_RESERVE);
            let mut used = 2usize;
            for item in &items {
                let item_id = request_error_id(item);
                // A write that cannot fit with its (bounded) success response
                // is rejected before the tool runs, so it cannot commit
                // invisibly when the aggregate output cap is exhausted.
                if is_write_tool_call(item)
                    && normal_limit.saturating_sub(used) < MAX_MCP_WRITE_RESPONSE_BYTES
                {
                    let _ = append_with_budget(
                        &mut responses,
                        &mut used,
                        MAX_MCP_RESPONSE_BYTES,
                        rpc_error_value(item_id, -32603, "response output limit exceeded"),
                    );
                    break;
                }
                match process_message(&state, &auth, item).await {
                    Ok(Some(response)) => {
                        if !append_with_budget(&mut responses, &mut used, normal_limit, response) {
                            let _ = append_with_budget(
                                &mut responses,
                                &mut used,
                                MAX_MCP_RESPONSE_BYTES,
                                rpc_error_value(item_id, -32603, "response output limit exceeded"),
                            );
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(CallFailure::Auth(err)) => {
                        // If earlier batch items already succeeded (and may
                        // have committed writes), return their responses plus
                        // an error for this item instead of discarding them
                        // behind a bare 401. Stop processing: remaining items
                        // must not run under an authorization that just failed.
                        if responses.is_empty() {
                            return mcp_auth_response(err);
                        }
                        let message = app_error_message(err);
                        let _ = append_with_budget(
                            &mut responses,
                            &mut used,
                            MAX_MCP_RESPONSE_BYTES,
                            rpc_error_value(item_id, RPC_AUTH_ERROR_CODE, &message),
                        );
                        break;
                    }
                    Err(CallFailure::Tool(message)) => {
                        if !append_with_budget(
                            &mut responses,
                            &mut used,
                            MAX_MCP_RESPONSE_BYTES,
                            rpc_error_value(item_id, -32603, &message),
                        ) {
                            break;
                        }
                    }
                }
            }
            if responses.is_empty() {
                StatusCode::ACCEPTED.into_response()
            } else {
                ok_json(Value::Array(responses))
            }
        }
        other => match process_message(&state, &auth, &other).await {
            Ok(Some(response)) => {
                if serialized_len(&response) > MAX_MCP_RESPONSE_BYTES {
                    ok_json(rpc_error_value(
                        request_error_id(&other),
                        -32603,
                        "response output limit exceeded",
                    ))
                } else {
                    ok_json(response)
                }
            }
            Ok(None) => StatusCode::ACCEPTED.into_response(),
            Err(CallFailure::Auth(err)) => mcp_auth_response(err),
            Err(CallFailure::Tool(message)) => rpc_error(Value::Null, -32603, &message),
        },
    }
}
