//! Sandboxed HTML dashboard routes. Admin-only authoring/mutations; reads are
//! authenticated and filtered by group grants. Stored HTML is arbitrary
//! (possibly AI-generated) content: the sandbox CSP isolates it from Castellan,
//! but does NOT permission-filter the data copied into it for viewers.
//! Sharing or changing HTML of a shared dashboard therefore requires an
//! explicit disclosure acknowledgement from a trusted admin.
//! Source-available, All Rights Reserved (see LICENSE).

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::header::{
    HeaderValue, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;

use crate::auth::{AdminUser, CurrentUser};
use crate::dashboards::{self, CreateDashboardInput, DashboardView, UpdateDashboardInput};
use crate::error::AppError;
use crate::state::AppState;
use crate::visibility;

/// Dashboard HTML is rendered in an opaque-origin sandbox with scripts
/// enabled ONLY for the server-injected trusted runtime (per-response nonce).
/// No network fetch, inline event handlers, forms, frames, objects or base
/// escape are allowed. CSP cannot reliably block document navigation
/// (`navigate-to` is not enforced by mainstream browsers), so untrusted markup
/// is also strictly allowlist-sanitized with a spec-compliant HTML5 parser
/// before being wrapped in a fresh server-owned document envelope. Live values
/// are filtered per user; parent/runtime traffic uses a dedicated MessagePort
/// authenticated by a per-load secret, never opaque origin or source window.
pub const DASHBOARD_CSP_TEMPLATE: &str = "sandbox allow-scripts; default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; img-src data:; font-src data:; media-src data:; connect-src 'none'; base-uri 'none'; form-action 'none'; frame-src 'none'; child-src 'none'; object-src 'none'; worker-src 'none'; manifest-src 'none'; frame-ancestors 'self'";

pub fn dashboard_csp(nonce: &str) -> String {
    DASHBOARD_CSP_TEMPLATE.replace("{nonce}", nonce)
}

/// Allowlist-sanitize untrusted dashboard markup with `ammonia`, which parses
/// input using a spec-compliant HTML5 parser and serializes a DOM fragment.
/// This is fail-closed: only explicitly listed tags/attributes survive; every
/// other element, attribute, comment, event handler and URL-bearing attribute
/// is dropped. A few active-content elements are removed together with their
/// content (`clean_content_tags`). No `id` or `name` attributes are allowed,
/// preventing DOM clobbering of the trusted runtime. The only permitted URL
/// scheme is `data:` for `<img src>`, and relative URLs are denied.
pub fn sanitize_dashboard_html(html: &str) -> String {
    let tags: HashSet<&'static str> = [
        "a",
        "abbr",
        "article",
        "aside",
        "b",
        "bdi",
        "bdo",
        "blockquote",
        "br",
        "caption",
        "center",
        "cite",
        "code",
        "col",
        "colgroup",
        "dd",
        "del",
        "details",
        "dfn",
        "div",
        "dl",
        "dt",
        "em",
        "figcaption",
        "figure",
        "footer",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hr",
        "i",
        "img",
        "ins",
        "kbd",
        "label",
        "li",
        "main",
        "mark",
        "nav",
        "ol",
        "p",
        "pre",
        "q",
        "rp",
        "rt",
        "ruby",
        "s",
        "samp",
        "section",
        "small",
        "span",
        "strike",
        "strong",
        "sub",
        "summary",
        "sup",
        "table",
        "tbody",
        "td",
        "tfoot",
        "th",
        "thead",
        "time",
        "tr",
        "u",
        "ul",
        "var",
        "wbr",
        "button",
        "input",
        "select",
        "option",
        "optgroup",
        "style",
    ]
    .into_iter()
    .collect();

    // `id` and `name` are deliberately absent: untrusted markup cannot create
    // global properties/DOM clobbering targets or form field names. `style`
    // attributes/tags are allowed for layout; CSP keeps them offline.
    let generic_attributes: HashSet<&'static str> = [
        "class",
        "title",
        "style",
        "role",
        "dir",
        "lang",
        "hidden",
        "data-castellan-entity",
        "data-castellan-action",
        "data-castellan-field",
        "data-castellan-decimals",
        "data-castellan-multiply",
        "data-castellan-unit",
        "data-castellan-message-for",
        "data-castellan-widget",
        "data-castellan-label",
        "data-castellan-min",
        "data-castellan-max",
        "data-castellan-warn-above",
        "data-castellan-warn-below",
        "data-castellan-warn-state",
        "data-castellan-show-when",
        "data-castellan-toggle-section",
        "data-castellan-section",
        "data-castellan-open",
        "data-castellan-tabs",
        "data-castellan-tab",
        "data-castellan-collapsible",
        "data-castellan-range",
        "data-castellan-history",
        "data-castellan-list",
        "data-castellan-cycle-start",
        "data-castellan-label-current",
        "data-castellan-label-previous",
        "data-castellan-label-forecast",
    ]
    .into_iter()
    .collect();

    let mut tag_attributes: HashMap<&'static str, HashSet<&'static str>> = HashMap::new();
    tag_attributes.insert(
        "img",
        ["src", "alt", "width", "height"].into_iter().collect(),
    );
    tag_attributes.insert(
        "button",
        ["type", "value", "disabled"].into_iter().collect(),
    );
    tag_attributes.insert(
        "input",
        [
            "type",
            "value",
            "placeholder",
            "disabled",
            "checked",
            "readonly",
            "min",
            "max",
            "step",
            "inputmode",
            "autocomplete",
        ]
        .into_iter()
        .collect(),
    );
    tag_attributes.insert(
        "select",
        ["disabled", "multiple", "size"].into_iter().collect(),
    );
    tag_attributes.insert(
        "option",
        ["selected", "disabled", "value"].into_iter().collect(),
    );
    tag_attributes.insert("optgroup", ["disabled", "label"].into_iter().collect());
    tag_attributes.insert("td", ["colspan", "rowspan", "scope"].into_iter().collect());
    tag_attributes.insert("th", ["colspan", "rowspan", "scope"].into_iter().collect());
    tag_attributes.insert("col", ["span"].into_iter().collect());
    tag_attributes.insert("colgroup", ["span"].into_iter().collect());
    tag_attributes.insert("ol", ["start", "reversed", "type"].into_iter().collect());
    tag_attributes.insert("li", ["value"].into_iter().collect());
    tag_attributes.insert("details", ["open"].into_iter().collect());
    tag_attributes.insert("time", ["datetime"].into_iter().collect());
    tag_attributes.insert("del", ["datetime"].into_iter().collect());
    tag_attributes.insert("ins", ["datetime"].into_iter().collect());

    let clean_content_tags: HashSet<&'static str> = [
        "script",
        "iframe",
        "object",
        "embed",
        "applet",
        "svg",
        "math",
        "noscript",
        "template",
        "title",
        "textarea",
        "xmp",
        "plaintext",
        "noembed",
        "noframes",
        "frameset",
        "frame",
        "base",
        "link",
        "meta",
    ]
    .into_iter()
    .collect();

    let generic_attribute_prefixes: HashSet<&'static str> = ["aria-"].into_iter().collect();
    let url_schemes: HashSet<&'static str> = ["data"].into_iter().collect();

    ammonia::Builder::empty()
        .tags(tags)
        .clean_content_tags(clean_content_tags)
        .generic_attributes(generic_attributes)
        .tag_attributes(tag_attributes)
        .generic_attribute_prefixes(generic_attribute_prefixes)
        .url_schemes(url_schemes)
        .url_relative(ammonia::UrlRelative::Deny)
        .link_rel(None)
        .strip_comments(true)
        .clean(html)
        .to_string()
}

fn new_nonce() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateDashboardRequest {
    pub name: String,
    pub html: String,
    pub slug: Option<String>,
    pub group_ids: Option<Vec<String>>,
    #[serde(default)]
    pub is_public: bool,
    #[serde(default)]
    pub acknowledge_data_disclosure: bool,
}

pub async fn create_dashboard(
    State(state): State<AppState>,
    admin: AdminUser,
    Json(req): Json<CreateDashboardRequest>,
) -> Result<(StatusCode, Json<DashboardView>), AppError> {
    let write_auth = dashboards::WriteAuth::session(&admin.0);
    let view = dashboards::create_dashboard(
        &state,
        &admin.0.user.id,
        CreateDashboardInput {
            name: req.name,
            html: req.html,
            slug: req.slug,
            group_ids: req.group_ids,
            is_public: req.is_public,
            acknowledge_data_disclosure: req.acknowledge_data_disclosure,
        },
        Some(&write_auth),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(view)))
}

#[derive(Deserialize)]
pub struct ListParams {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub async fn list_dashboards(
    State(state): State<AppState>,
    current: CurrentUser,
    Query(params): Query<ListParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (limit, offset) = visibility::validate_page(params.limit, params.offset)?;
    let (total, list) = dashboards::list_dashboards(&state, &current.user, limit, offset).await?;
    Ok(Json(serde_json::json!({
        "total": total,
        "limit": limit,
        "offset": offset,
        "dashboards": list,
    })))
}

pub async fn get_dashboard(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<DashboardView>, AppError> {
    dashboards::get_dashboard(&state, &id, &current.user)
        .await?
        .map(Json)
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateDashboardRequest {
    pub expected_revision: Option<i64>,
    pub name: Option<String>,
    pub slug: Option<String>,
    pub html: Option<String>,
    pub group_ids: Option<Vec<String>>,
    pub is_public: Option<bool>,
    #[serde(default)]
    pub acknowledge_data_disclosure: bool,
}

pub async fn update_dashboard(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateDashboardRequest>,
) -> Result<Json<DashboardView>, AppError> {
    let expected_revision = req.expected_revision.ok_or_else(|| {
        AppError::Unprocessable(
            "expected_revision is required for dashboard updates; load the dashboard first \
             and send its current revision"
                .to_string(),
        )
    })?;
    let write_auth = dashboards::WriteAuth::session(&admin.0);
    let view = dashboards::update_dashboard(
        &state,
        &id,
        UpdateDashboardInput {
            expected_revision,
            name: req.name,
            slug: req.slug,
            html: req.html,
            group_ids: req.group_ids,
            is_public: req.is_public,
            acknowledge_data_disclosure: req.acknowledge_data_disclosure,
        },
        Some(&write_auth),
    )
    .await?;
    Ok(Json(view))
}

pub async fn delete_dashboard(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let write_auth = dashboards::WriteAuth::session(&admin.0);
    if dashboards::delete_dashboard(&state, &id, Some(&write_auth)).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::NotFound("dashboard not found".to_string()))
    }
}

#[derive(Deserialize)]
pub struct DashboardGroupsRequest {
    pub group_ids: Vec<String>,
    #[serde(default)]
    pub acknowledge_data_disclosure: bool,
}

pub async fn put_dashboard_groups(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
    Json(req): Json<DashboardGroupsRequest>,
) -> Result<Json<DashboardView>, AppError> {
    let write_auth = dashboards::WriteAuth::session(&admin.0);
    dashboards::set_dashboard_groups(
        &state,
        &id,
        &req.group_ids,
        req.acknowledge_data_disclosure,
        Some(&write_auth),
    )
    .await?
    .map(Json)
    .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))
}

pub async fn get_dashboard_html(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let stored = dashboards::get_dashboard_content(&state, &id, &current.user)
        .await?
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))?;
    let sanitized = sanitize_dashboard_html(&stored.html);
    let live_config =
        crate::live::live_config_global_sanitized(&state, &current, &sanitized, &stored.scope)
            .await?;
    let nonce = new_nonce();
    let html = crate::live::inject_runtime(&sanitized, &live_config, &nonce);
    let mut response = Response::new(axum::body::Body::from(html));
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    let csp = HeaderValue::from_str(&dashboard_csp(&nonce))
        .map_err(|_| AppError::Internal("invalid dashboard CSP".to_string()))?;
    headers.insert(CONTENT_SECURITY_POLICY, csp);
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    // Same-origin framing is required so the Castellan PWA can render the
    // sandboxed HTML in an iframe; other responses keep X-Frame-Options: DENY.
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
    Ok(response)
}

/// Permission-filtered live snapshot for in-place dashboard updates. The
/// client polls this instead of reloading the iframe (which resets scroll,
/// focus, form controls and pending action feedback).
pub async fn get_dashboard_live(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let stored = dashboards::get_dashboard_content(&state, &id, &current.user)
        .await?
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))?;
    let sanitized = sanitize_dashboard_html(&stored.html);
    let live_config =
        crate::live::live_config_global_sanitized(&state, &current, &sanitized, &stored.scope)
            .await?;
    Ok(Json(live_config))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardHistoryQuery {
    pub entity: String,
    pub range: String,
}

pub async fn get_dashboard_history(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
    Query(query): Query<DashboardHistoryQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let stored = dashboards::get_dashboard_content(&state, &id, &current.user)
        .await?
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))?;
    crate::history::dashboard_history(
        &state,
        &stored.html,
        &stored.scope,
        &current,
        &query.entity,
        &query.range,
    )
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardCycleQuery {
    pub entity: String,
    pub cycle_start: String,
    pub site_id: String,
}

pub async fn get_dashboard_cycle(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
    Query(query): Query<DashboardCycleQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let stored = dashboards::get_dashboard_content(&state, &id, &current.user)
        .await?
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))?;
    crate::cycle::dashboard_cycle(
        &state,
        &stored.html,
        &stored.scope,
        &current,
        &query.entity,
        &query.cycle_start,
        &query.site_id,
    )
    .await
    .map(Json)
}

/// Raw stored dashboard HTML for admin editing. Served as JSON so the source
/// is never executed in Castellan's origin, and never includes the injected
/// runtime, live snapshot or serve-time sanitization.
pub async fn get_dashboard_source(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _ = dashboards::get_dashboard(&state, &id, &admin.0.user)
        .await?
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))?;
    let stored = dashboards::get_dashboard_content(&state, &id, &admin.0.user)
        .await?
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))?;
    Ok(Json(serde_json::json!({ "html": stored.html })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardActionRequest {
    pub entity_id: String,
    pub action: String,
    pub site_id: Option<String>,
    pub value: Option<f64>,
}

pub async fn dashboard_action(
    State(state): State<AppState>,
    current: CurrentUser,
    Path(id): Path<String>,
    Json(req): Json<DashboardActionRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let stored = dashboards::get_dashboard_content(&state, &id, &current.user)
        .await?
        .ok_or_else(|| AppError::NotFound("dashboard not found".to_string()))?;
    let result = crate::live::perform_dashboard_action(
        &state,
        &stored.html,
        &stored.scope,
        req.site_id.as_deref(),
        &current,
        &req.entity_id,
        &req.action,
        req.value,
    )
    .await?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::sanitize_dashboard_html;

    #[test]
    fn cycle_attributes_survive_sanitizing() {
        let input = "<div data-castellan-widget=\"cycle\" data-castellan-entity=\"sensor.gas\" \
            data-castellan-cycle-start=\"06-13\" data-castellan-label-current=\"Now\" \
            data-castellan-label-previous=\"Before\" data-castellan-label-forecast=\"Later\" \
            data-castellan-multiply=\"10.713\" data-castellan-unit=\"kWh\" data-castellan-decimals=\"1\"></div>";
        let out = sanitize_dashboard_html(input);
        for attr in [
            "data-castellan-widget=\"cycle\"",
            "data-castellan-cycle-start=\"06-13\"",
            "data-castellan-label-current=\"Now\"",
            "data-castellan-label-previous=\"Before\"",
            "data-castellan-label-forecast=\"Later\"",
            "data-castellan-multiply=\"10.713\"",
            "data-castellan-unit=\"kWh\"",
            "data-castellan-decimals=\"1\"",
        ] {
            assert!(out.contains(attr), "missing {attr} in {out}");
        }
    }

    #[test]
    fn display_conversion_attributes_survive_sanitizing() {
        let input = "<div data-castellan-widget=\"tile\" data-castellan-entity=\"sensor.gas\" \
            data-castellan-multiply=\"10.713\" data-castellan-unit=\"kWh\"></div>";
        let out = sanitize_dashboard_html(input);
        assert!(out.contains("data-castellan-multiply=\"10.713\""));
        assert!(out.contains("data-castellan-unit=\"kWh\""));
    }

    #[test]
    fn every_attribute_in_the_dashboard_guide_survives_sanitizing() {
        let guide = include_str!("../../docs/dashboard-guide.md");
        let mut checked = 0;
        for tail in guide.split("data-castellan-").skip(1) {
            let suffix: String = tail
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                .collect();
            let suffix = suffix.trim_end_matches('-');
            // `alert` and `status` are set by the runtime for styling only.
            if suffix.is_empty() || suffix == "alert" || suffix == "status" {
                continue;
            }
            let name = format!("data-castellan-{suffix}");
            let out = sanitize_dashboard_html(&format!("<div {name}=\"x\">y</div>"));
            assert!(
                out.contains(&name),
                "guide mentions stripped attribute {name}"
            );
            checked += 1;
        }
        assert!(checked > 10);
    }

    #[test]
    fn removes_meta_refresh_bypass_and_keeps_safe_meta() {
        // The reported bypass: an abrupt-closing comment followed by meta
        // refresh must not survive a spec-compliant parse/serialize pass.
        let payload =
            "<!--><meta http-equiv=\"refresh\" content=\"0;url=https://attacker.example/\">";
        let out = sanitize_dashboard_html(payload);
        assert!(!out.to_ascii_lowercase().contains("http-equiv"));
        assert!(!out.contains("attacker.example"));
        assert!(!out.to_ascii_lowercase().contains("<meta"));

        let input = "<meta charset=\"utf-8\">\
            <META HTTP-EQUIV=\" re&#102;resh \" content=\"0;url=https://evil.example/\">\
            <meta http-equiv=Refresh content='0;URL=https://evil.example/2'>\
            <meta name=\"viewport\" content=\"width=device-width\">";
        let out = sanitize_dashboard_html(input);
        assert!(!out.to_ascii_lowercase().contains("refresh"));
        assert!(!out.contains("evil.example"));
        assert!(!out.to_ascii_lowercase().contains("<meta"));
    }

    #[test]
    fn strips_active_and_navigation_surfaces_but_keeps_bindings() {
        let input = "<a href=\"https://evil.example\" ping=\"https://track.example\" \
                data-castellan-entity=\"light.hallway\">Go</a>\
            <form action=\"https://evil.example\" method=\"post\">\
              <button formaction=\"https://evil.example\" data-castellan-entity=\"switch.x\">Send</button>\
            </form>\
            <iframe src=\"https://evil.example\"><p>fallback</p></iframe>\
            <object data=\"https://evil.example\"></object>\
            <embed src=\"https://evil.example\">\
            <base href=\"https://evil.example/\"><link rel=\"stylesheet\" href=\"https://evil.example/a.css\">\
            <script>alert('x')</script>\
            <p data-castellan-entity=\"sensor.temp\" data-castellan-field=\"state\" data-castellan-decimals=\"1\">21</p>";
        let out = sanitize_dashboard_html(input);
        assert!(!out.to_ascii_lowercase().contains("evil.example"));
        assert!(!out.to_ascii_lowercase().contains("track.example"));
        assert!(!out.to_ascii_lowercase().contains("href="));
        assert!(!out.to_ascii_lowercase().contains("ping="));
        assert!(!out.to_ascii_lowercase().contains("action="));
        assert!(!out.to_ascii_lowercase().contains("formaction="));
        assert!(!out.to_ascii_lowercase().contains("<iframe"));
        assert!(!out.to_ascii_lowercase().contains("<object"));
        assert!(!out.to_ascii_lowercase().contains("<embed"));
        assert!(!out.to_ascii_lowercase().contains("<base"));
        assert!(!out.to_ascii_lowercase().contains("<link"));
        assert!(!out.to_ascii_lowercase().contains("<script"));
        assert!(!out.contains("alert('x')"));
        assert!(!out.contains("fallback"));
        assert!(out.contains("Go"));
        assert!(out.contains("Send"));
        assert!(out.contains("data-castellan-entity=\"light.hallway\""));
        assert!(out.contains("data-castellan-entity=\"switch.x\""));
        assert!(out.contains("data-castellan-entity=\"sensor.temp\""));
        assert!(out.contains("data-castellan-field=\"state\""));
        assert!(out.contains("data-castellan-decimals=\"1\""));
    }

    #[test]
    fn svg_math_animation_and_event_handlers_are_removed() {
        let input = "<svg>\
            <a xlink:href=\"https://evil.example/\"><text>go</text></a>\
            <use href=\"#safe-icon\"></use>\
            <image href=\"data:image/png;base64,AA==\"></image>\
            </svg>\
            <math><mtext>hi</mtext></math>\
            <img src=\"https://evil.example/a.png\" srcset=\"https://evil.example/2x 2x\">\
            <img src=\"data:image/png;base64,AA==\" alt=\"ok\" onerror=\"alert(1)\">\
            <video poster=\"https://evil.example/p.png\"></video>\
            <p onclick=\"alert(1)\" data-castellan-entity=\"sensor.temp\">ok</p>";
        let out = sanitize_dashboard_html(input);
        assert!(!out.contains("evil.example"));
        assert!(!out.to_ascii_lowercase().contains("<svg"));
        assert!(!out.to_ascii_lowercase().contains("<math"));
        assert!(!out.to_ascii_lowercase().contains("<video"));
        assert!(!out.to_ascii_lowercase().contains("onerror"));
        assert!(!out.to_ascii_lowercase().contains("onclick"));
        assert!(!out.contains("srcset="));
        assert!(!out.contains("poster="));
        assert!(out.contains("src=\"data:image/png;base64,AA==\""));
        assert!(out.contains("data-castellan-entity=\"sensor.temp\""));
    }

    #[test]
    fn ids_names_and_comments_are_removed_and_safe_markup_survives() {
        let input = "<!-- <meta http-equiv=\"refresh\" content=\"0;url=https://x\"> -->\
            <div id=\"__CASTELLAN_LIVE__\" name=\"x\" class=\"card\" style=\"color:red\">\
            <h1>Hi</h1><p data-castellan-entity=\"sensor.temp\">ok</p>\
            <style>.x:after{content:\"<a href=https://x>\"}</style></div>";
        let out = sanitize_dashboard_html(input);
        assert!(!out.contains("<!--"));
        assert!(!out.to_ascii_lowercase().contains("meta"));
        assert!(!out.contains("__CASTELLAN_LIVE__"));
        assert!(!out.contains("name="));
        assert!(out.contains("class=\"card\""));
        assert!(out.contains("style=\"color:red\""));
        assert!(out.contains("<h1>Hi</h1>"));
        assert!(out.contains("data-castellan-entity=\"sensor.temp\""));
        // Style text is inert under CSP (default-src 'none' + style-src inline);
        // the parser/serializer keeps it consistent with the browser's parse.
        assert!(out.to_ascii_lowercase().contains("<style"));
    }

    #[test]
    fn empty_and_plain_text_inputs_are_safe() {
        assert_eq!(sanitize_dashboard_html(""), "");
        let escaped = "\u{0001}".repeat(64);
        let out = sanitize_dashboard_html(&escaped);
        assert!(!out.contains('<'));
    }
}
