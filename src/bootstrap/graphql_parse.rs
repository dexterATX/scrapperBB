//! Parse Marketplace GraphQL POST bodies and page-1 responses (fixture + live capture).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

pub const REPLAY_CONTRACT_VERSION: &str = "2026-06-spike-v1";

/// Redaction placeholder for secrets in artifacts and fixtures.
pub const REDACTED: &str = "REDACTED";

/// Placeholder for redacted GraphQL `doc_id` in fixtures and artifact bodies.
pub const REDACTED_DOC_ID: &str = "REDACTED_DOC_ID";

const FB_JSON_ANTI_XSSI_PREFIXES: &[&str] = &["for (;;);", "for(;;);", "while(1);"];

/// Strip Facebook GraphQL anti-XSSI prefixes before `serde_json` parse.
pub fn strip_fb_json_guard(body: &str) -> &str {
    let mut s = body.trim_start();
    loop {
        let mut stripped = false;
        for prefix in FB_JSON_ANTI_XSSI_PREFIXES {
            if s.starts_with(prefix) {
                s = s[prefix.len()..].trim_start();
                stripped = true;
            }
        }
        if !stripped {
            break;
        }
    }
    s
}

pub fn parse_fb_json_value(body: &str) -> Result<Value, String> {
    serde_json::from_str(strip_fb_json_guard(body)).map_err(|e| e.to_string())
}

/// Legacy uniform listing id assigned to every edge before per-edge suffix redaction.
pub const LEGACY_UNIFORM_LISTING_ID: &str = "REDACTED_LISTING_ID";

/// Rotating/session POST field names redacted in artifacts and audited in fixture validation.
pub const POST_BODY_SECRET_KEYS: &[&str] = &[
    "fb_dtsg", "lsd", "jazoest", "__user", "__a", "__dyn", "__csr", "__hsdp", "__hblp", "__sjsp",
    "__hsi", "__rev", "__spin_r", "__spin_t", "__req", "__s", "__hs", "c_user", "xs",
];

/// Whether a urlencoded POST field name carries rotating/session secrets (includes `doc_id`).
pub fn is_post_body_secret_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("doc_id")
        || POST_BODY_SECRET_KEYS
            .iter()
            .any(|s| key.eq_ignore_ascii_case(s))
}

/// Whether a value is an acceptable redaction placeholder in committed fixtures.
pub fn is_fixture_redacted_placeholder(value: &str) -> bool {
    value == REDACTED || value.starts_with("REDACTED_")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureMeta {
    pub doc_id: String,
    pub friendly_name: String,
    pub cursor_json_path: String,
    pub spin_field_paths: Vec<String>,
    pub listing_json_paths: Vec<String>,
    pub page_size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPostTemplate {
    pub doc_id: String,
    pub friendly_name: String,
    pub post_body: String,
    pub headers: HashMap<String, String>,
    pub form_fields: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPage1 {
    pub end_cursor: Option<String>,
    pub listing_count: u32,
    pub spin_r: Option<String>,
    pub spin_t: Option<String>,
    pub meta: CaptureMeta,
}

/// `POST` to Facebook GraphQL endpoint (body may arrive later via `getRequestPostData`).
pub fn is_graphql_post(method: &str, url: &str) -> bool {
    method.eq_ignore_ascii_case("POST") && url.contains("/api/graphql")
}

/// Marketplace search signals inside a decoded or urlencoded POST body.
pub fn is_marketplace_search_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let has_marketplace = lower.contains("commerce_search")
        || lower.contains("marketplace_search")
        || lower.contains("%22commerce_search%22")
        || lower.contains("%22marketplace_search%22");
    let has_location = lower.contains("buylocation")
        || lower.contains("buy_location")
        || lower.contains("%22buylocation%22")
        || lower.contains("%22buy_location%22");
    let has_query_in_variables =
        lower.contains("%22query%22") || variables_json_has_query_key(body);
    has_marketplace && has_location && has_query_in_variables
}

fn variables_json_has_query_key(body: &str) -> bool {
    let form = parse_urlencoded_post(body);
    let Some(vars) = form.get("variables") else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(vars) else {
        return false;
    };
    value.get("query").is_some()
}

/// Returns true for `POST` + `/api/graphql` with marketplace search signals in the body.
pub fn is_marketplace_graphql_candidate(method: &str, url: &str, post_data: Option<&str>) -> bool {
    if !is_graphql_post(method, url) {
        return false;
    }
    match post_data {
        Some(body) => is_marketplace_search_body(body),
        None => false,
    }
}

/// Convert CDP `Network.Headers` (JSON object) to a case-preserved map.
pub fn headers_from_cdp(
    headers: &chromiumoxide::cdp::browser_protocol::network::Headers,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(obj) = headers.inner().as_object() else {
        return out;
    };
    for (k, v) in obj {
        let val = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        out.insert(k.clone(), val);
    }
    out
}

fn extensions_is_final_flag(body: &str, expected: bool) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    value
        .get("extensions")
        .and_then(|e| e.get("is_final"))
        .and_then(Value::as_bool)
        == Some(expected)
}

/// `extensions.is_final` explicitly `false` (feed not terminal; empty edges here suggest session loss).
pub fn extensions_is_final_false(body: &str) -> bool {
    extensions_is_final_flag(body, false)
}

/// `extensions.is_final` explicitly `true` (terminal empty page; not session-expiry streak).
pub fn extensions_is_final_true(body: &str) -> bool {
    extensions_is_final_flag(body, true)
}

/// True when scoped marketplace/commerce listing `edges` exist (same path as cursor extraction).
pub fn response_has_listing_edges(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    count_scoped_listing_edges(&value) > 0
}

/// Listing count at the scoped feed `edges` path (not global DFS).
pub fn count_scoped_listing_edges(value: &Value) -> u32 {
    let Some(edges) = scoped_listing_edges_value(value) else {
        return 0;
    };
    let Some(arr) = edges.as_array() else {
        return 0;
    };
    arr.iter().filter(|e| edge_looks_like_listing(e)).count() as u32
}

fn scoped_listing_edges_value(value: &Value) -> Option<&Value> {
    let path = find_scoped_listing_edges_path(value)?;
    value_at_path(value, &path)
}

fn edge_looks_like_listing(edge: &Value) -> bool {
    listing_id_from_edge(edge).is_some()
}

fn listing_id_from_edge(edge: &Value) -> Option<String> {
    let node = edge.get("node").unwrap_or(edge);
    listing_id_from_value(node)
}

fn listing_id_from_value(value: &Value) -> Option<String> {
    if let Some(id) = value.get("id").and_then(|v| v.as_str()) {
        if id.chars().all(|c| c.is_ascii_digit()) && id.len() >= 8 {
            return Some(id.to_string());
        }
        if is_fixture_redacted_placeholder(id) {
            return Some(id.to_string());
        }
    }
    if let Some(listing) = value.get("listing") {
        return listing_id_from_value(listing);
    }
    None
}

pub fn parse_urlencoded_post(body: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in body.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let key = urlencoding_decode(k);
        let val = urlencoding_decode(v);
        map.insert(key, val);
    }
    map
}

fn urlencoding_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(hex as char);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(' ');
        } else {
            out.push(bytes[i] as char);
        }
        i += 1;
    }
    out
}

pub fn extract_doc_id(form: &HashMap<String, String>) -> Option<String> {
    form.get("doc_id").cloned()
}

pub fn extract_friendly_name(headers: &HashMap<String, String>) -> Option<String> {
    headers
        .get("x-fb-friendly-name")
        .or_else(|| headers.get("X-Fb-Friendly-Name"))
        .cloned()
}

pub fn parse_post_template(
    post_body: &str,
    headers: HashMap<String, String>,
) -> Result<ParsedPostTemplate, String> {
    let form_fields = parse_urlencoded_post(post_body);
    let doc_id = extract_doc_id(&form_fields).ok_or("missing doc_id in POST body")?;
    let friendly_name = extract_friendly_name(&headers)
        .or_else(|| form_fields.get("fb_api_req_friendly_name").cloned())
        .unwrap_or_else(|| "MarketplaceSearchQuery".into());
    Ok(ParsedPostTemplate {
        doc_id,
        friendly_name,
        post_body: post_body.to_string(),
        headers,
        form_fields,
    })
}

pub fn parse_page1_response(
    body: &str,
    doc_id: &str,
    friendly_name: &str,
) -> Result<ParsedPage1, String> {
    let value = parse_fb_json_value(body)?;
    let listing_count = count_scoped_listing_edges(&value);
    let (end_cursor, cursor_json_path) = find_end_cursor_with_error(&value)?;
    let mut spin_field_paths = find_spin_field_paths(&value);
    let listing_json_paths = find_listing_json_paths(&value);
    let (mut spin_r, mut spin_t) = extract_spin_tokens(&value, &spin_field_paths);
    if spin_r.is_none() || spin_t.is_none() {
        let (fb_r, fb_t) = extract_spin_tokens_live_fallback(&value);
        spin_r = spin_r.or(fb_r);
        spin_t = spin_t.or(fb_t);
        if !spin_field_paths.is_empty() {
            // keep discovered paths
        } else if spin_r.is_some() && spin_t.is_some() {
            spin_field_paths = default_spin_field_paths();
        }
    }
    if spin_field_paths.is_empty() && spin_r.is_some() && spin_t.is_some() {
        spin_field_paths = default_spin_field_paths();
    }
    let meta = CaptureMeta {
        doc_id: doc_id.to_string(),
        friendly_name: friendly_name.to_string(),
        cursor_json_path,
        spin_field_paths,
        listing_json_paths,
        page_size: listing_count,
    };
    Ok(ParsedPage1 {
        end_cursor: Some(end_cursor),
        listing_count,
        spin_r,
        spin_t,
        meta,
    })
}

const MARKETPLACE_SUBTREE_KEYS: &[&str] = &["marketplace_search", "commerce_search"];
const DEFAULT_LISTING_EDGES_PATH: &str = "data.marketplace_search.feed_units.edges";
/// Canonical replay paths when live page-1 only exposes spin in POST or `server_metadata`.
pub const DEFAULT_SPIN_FIELD_PATHS: &[&str] = &["extensions.__spin_r", "extensions.__spin_t"];

/// Prefer listing `edges` under `data.marketplace_search` / `data.commerce_search` before
/// global DFS so decoy feeds with listing-shaped edges do not win.
fn find_scoped_listing_edges_path(value: &Value) -> Option<String> {
    if let Some(data) = value.get("data").and_then(Value::as_object) {
        for key in MARKETPLACE_SUBTREE_KEYS {
            if let Some(subtree) = data.get(*key) {
                let prefix = format!("data.{key}");
                if let Some(p) = find_first_listing_edges_path(subtree, &prefix) {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Known feed containers under marketplace/commerce subtrees (visited before shallow `edges`).
const PREFERRED_FEED_CHILD_KEYS: &[&str] = &["feed_units", "items"];

/// Extract `end_cursor` from a GraphQL harvest response body (scoped marketplace path).
pub fn extract_end_cursor_from_response(body: &str) -> Result<String, String> {
    let value = parse_fb_json_value(body)?;
    find_end_cursor_with_error(&value).map(|(cursor, _)| cursor)
}

/// Scoped `page_info` for harvest replay (cursor may be absent on terminal pages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedPagination {
    pub end_cursor: Option<String>,
    pub has_next_page: Option<bool>,
}

/// Read `end_cursor` / `has_next_page` from the same subtree as listing `edges`.
pub fn extract_scoped_pagination_from_response(body: &str) -> Result<ScopedPagination, String> {
    let value = parse_fb_json_value(body)?;
    Ok(scoped_pagination_from_value(&value))
}

fn scoped_pagination_from_value(value: &Value) -> ScopedPagination {
    let Some(edges_path) = find_scoped_listing_edges_path(value) else {
        return ScopedPagination {
            end_cursor: None,
            has_next_page: None,
        };
    };
    let Some(parent_path) = edges_path.strip_suffix(".edges").filter(|p| !p.is_empty()) else {
        return ScopedPagination {
            end_cursor: None,
            has_next_page: None,
        };
    };
    let Some(parent) = value_at_path(value, parent_path) else {
        return ScopedPagination {
            end_cursor: None,
            has_next_page: None,
        };
    };
    let Some(page_info) = parent.get("page_info") else {
        return ScopedPagination {
            end_cursor: None,
            has_next_page: None,
        };
    };
    let map = page_info.as_object();
    let end_cursor = map
        .and_then(|m| m.get("end_cursor"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let has_next_page = map
        .and_then(|m| m.get("has_next_page"))
        .and_then(Value::as_bool);
    ScopedPagination {
        end_cursor,
        has_next_page,
    }
}

/// Extract `__spin_r` / `__spin_t` using artifact `spinFieldPaths` (PR5 harvest).
pub fn extract_spin_tokens_from_response(
    body: &str,
    spin_field_paths: &[String],
) -> Result<(Option<String>, Option<String>), String> {
    let value = parse_fb_json_value(body)?;
    Ok(extract_spin_tokens(&value, spin_field_paths))
}

/// Prefer `__hsi` / `__rev` from `spinFieldPaths` or top-level `extensions`.
pub fn extract_hsi_rev_from_response(
    body: &str,
    spin_field_paths: &[String],
) -> Result<(Option<String>, Option<String>), String> {
    let value = parse_fb_json_value(body)?;
    Ok(extract_hsi_rev_tokens(&value, spin_field_paths))
}

fn extract_hsi_rev_tokens(value: &Value, paths: &[String]) -> (Option<String>, Option<String>) {
    let mut hsi = None;
    let mut rev = None;
    for path in paths {
        if let Some(v) = value_at_path(value, path).and_then(|v| v.as_str()) {
            if path.ends_with("__hsi") {
                hsi = Some(v.to_string());
            }
            if path.ends_with("__rev") {
                rev = Some(v.to_string());
            }
        }
    }
    if let Value::Object(ext) = value.get("extensions").unwrap_or(&Value::Null) {
        hsi = hsi.or_else(|| {
            ext.get("__hsi")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
        rev = rev.or_else(|| {
            ext.get("__rev")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
    }
    (hsi, rev)
}

/// Serialize urlencoded POST fields (same encoding as [`redact_post_body`]).
pub fn encode_urlencoded_form(fields: &HashMap<String, String>) -> String {
    encode_urlencoded_sorted(fields.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

fn encode_urlencoded_sorted<'a, I>(pairs: I) -> String
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut sorted: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, v) in pairs {
        sorted.insert(k, v);
    }
    sorted
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencoding_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn find_end_cursor_with_error(value: &Value) -> Result<(String, String), String> {
    let Some(edges_path) = find_scoped_listing_edges_path(value) else {
        return Err("no marketplace listing edges in GraphQL response".into());
    };
    let Some(parent_path) = edges_path.strip_suffix(".edges").filter(|p| !p.is_empty()) else {
        return Err(format!(
            "listing edges at {edges_path} but invalid parent path for page_info"
        ));
    };
    let Some(parent) = value_at_path(value, parent_path) else {
        return Err(format!(
            "listing edges at {edges_path} but parent `{parent_path}` not found"
        ));
    };
    let Some(page_info) = parent.get("page_info") else {
        return Err(format!(
            "listing edges at {edges_path} but no page_info on parent `{parent_path}`"
        ));
    };
    cursor_from_page_info(page_info, parent_path).ok_or_else(|| {
        format!(
            "listing edges at {edges_path} but no valid page_info.end_cursor on parent `{parent_path}`"
        )
    })
}

/// Test helper: cursor from `page_info` on the same container as marketplace listing `edges`.
#[cfg(test)]
fn find_end_cursor(value: &Value) -> Option<(String, String)> {
    find_end_cursor_with_error(value).ok()
}

/// Dot-separated path → JSON Pointer (`/a/b`). Facebook keys are simple; RFC 6901 `~`/`/`
/// escapes are not applied (unlikely for marketplace response shapes).
fn dot_path_to_json_pointer(prefix: &str) -> String {
    format!("/{}", prefix.replace('.', "/"))
}

/// `has_next_page` may be absent when `end_cursor` is non-empty (old global DFS required it).
fn cursor_from_page_info(page_info: &Value, path_prefix: &str) -> Option<(String, String)> {
    let map = page_info.as_object()?;
    let cursor = map.get("end_cursor")?.as_str()?;
    if cursor.is_empty() {
        return None;
    }
    match map.get("has_next_page") {
        Some(Value::Bool(_)) => {}
        None => {}
        Some(_) => return None,
    }
    let json_path = format!("{}/page_info", dot_path_to_json_pointer(path_prefix));
    Some((cursor.to_string(), json_path))
}

fn find_spin_field_paths(value: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    let mut stack = vec![(value, String::new())];
    while let Some((v, prefix)) = stack.pop() {
        if let Value::Object(map) = v {
            for (k, child) in map {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                if matches!(
                    k.as_str(),
                    "__spin_r" | "__spin_t" | "spin_r" | "spin_t" | "__hsi" | "__rev"
                ) {
                    paths.push(path.clone());
                }
                stack.push((child, path));
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

fn find_listing_json_paths(value: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(p) = find_scoped_listing_edges_path(value) {
        paths.push(p);
    }
    // Downstream replay default only: successful `parse_page1_response` always discovers
    // edges via `find_scoped_listing_edges_path` and fails earlier if cursor is missing.
    if paths.is_empty() {
        paths.push(DEFAULT_LISTING_EDGES_PATH.into());
    }
    paths
}

/// Discover listing `edges` under a marketplace/commerce subtree.
///
/// **Operator troubleshooting:** shallow `edges` are accepted only when `page_info` is on the
/// **same** parent object (typical: `data.*.feed_units`). Listings with `page_info` on a distant
/// ancestor fail later with "no marketplace listing edges" — use scoped paths, not global DFS.
fn find_first_listing_edges_path(value: &Value, prefix: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            for key in PREFERRED_FEED_CHILD_KEYS {
                if let Some(child) = map.get(*key) {
                    let next = child_path_segment(prefix, key);
                    if let Some(p) = find_first_listing_edges_path(child, &next) {
                        return Some(p);
                    }
                }
            }
            let mut other_keys: Vec<&String> = map
                .keys()
                .filter(|k| *k != "edges" && !PREFERRED_FEED_CHILD_KEYS.contains(&k.as_str()))
                .collect();
            other_keys.sort();
            for k in other_keys {
                let next = child_path_segment(prefix, k);
                if let Some(p) = find_first_listing_edges_path(&map[k], &next) {
                    return Some(p);
                }
            }
            if map.contains_key("page_info") {
                if let Some(edges) = map.get("edges").and_then(|e| e.as_array()) {
                    if edges.is_empty() || edges.iter().any(edge_looks_like_listing) {
                        let p = if prefix.is_empty() {
                            "edges".into()
                        } else {
                            format!("{prefix}.edges")
                        };
                        return Some(p);
                    }
                }
            }
            None
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                let next = if prefix.is_empty() {
                    i.to_string()
                } else {
                    format!("{prefix}.{i}")
                };
                if let Some(p) = find_first_listing_edges_path(v, &next) {
                    return Some(p);
                }
            }
            None
        }
        _ => None,
    }
}

fn child_path_segment(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}.{key}")
    }
}

fn path_ends_with_spin_r(path: &str) -> bool {
    path.ends_with("__spin_r") || path.ends_with(".spin_r")
}

fn path_ends_with_spin_t(path: &str) -> bool {
    path.ends_with("__spin_t") || path.ends_with(".spin_t")
}

pub fn default_spin_field_paths() -> Vec<String> {
    DEFAULT_SPIN_FIELD_PATHS.iter().map(|s| (*s).into()).collect()
}

/// Live page-1 may omit top-level `extensions.__spin_*` (Relay `server_metadata` or POST-only).
pub fn extract_spin_tokens_live_fallback(value: &Value) -> (Option<String>, Option<String>) {
    if let Value::Object(ext) = value.get("extensions").unwrap_or(&Value::Null) {
        let spin_r = ext
            .get("__spin_r")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let spin_t = ext
            .get("__spin_t")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if spin_r.is_some() && spin_t.is_some() {
            return (spin_r, spin_t);
        }
        if let Value::Object(meta) = ext.get("server_metadata").unwrap_or(&Value::Null) {
            let r = meta
                .get("spin_r")
                .or_else(|| meta.get("__spin_r"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let t = meta
                .get("spin_t")
                .or_else(|| meta.get("__spin_t"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if r.is_some() && t.is_some() {
                return (r, t);
            }
        }
    }
    (None, None)
}

/// Non-regenerated POST fields preserved for live GraphQL replay (`__dyn`, `__hs`, etc.).
/// Headers safe to replay verbatim (cookie / lsd injected at harvest time).
pub fn collect_live_replay_headers(headers: &HashMap<String, String>) -> HashMap<String, String> {
    headers
        .iter()
        .filter(|(k, v)| !replay_header_redacted(k) && !v.trim().is_empty())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn replay_header_redacted(key: &str) -> bool {
    let kl = key.to_ascii_lowercase();
    kl == "cookie" || kl == "x-fb-lsd" || kl == "authorization"
}

const FB_REQ_ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// Compute `__req` for harvest page `next_req` (2 = first POST after bootstrap).
pub fn fb_req_for_harvest_page(bootstrap_req: Option<&str>, next_req: u32) -> String {
    let base = bootstrap_req
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("1");
    advance_fb_req_token(base, u64::from(next_req.saturating_sub(1)))
}

fn decode_fb_req_base36(s: &str) -> Option<u64> {
    let mut n = 0u64;
    for b in s.as_bytes() {
        let idx = FB_REQ_ALPHABET.iter().position(|&c| c == *b)? as u64;
        n = n.saturating_mul(36).saturating_add(idx);
    }
    Some(n)
}

/// Regenerate `__s` from bootstrap capture (`a:b:c` colon triple).
pub fn fb_s_for_harvest_page(bootstrap_s: Option<&str>, next_req: u32) -> String {
    let offset = u64::from(next_req.saturating_sub(1));
    let Some(s) = bootstrap_s.filter(|x| !x.trim().is_empty()) else {
        return "wild:1:0:0".to_string();
    };
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() == 3 {
        let a = advance_fb_req_token(parts[0], offset);
        let b = advance_fb_req_token(parts[1], offset);
        let c = advance_fb_req_token(parts[2], offset);
        return format!("{a}:{b}:{c}");
    }
    s.to_string()
}

fn advance_fb_req_token(token: &str, offset: u64) -> String {
    let base36 = token.bytes().all(|b| FB_REQ_ALPHABET.contains(&b))
        && token.bytes().any(|b| b.is_ascii_alphabetic());
    if base36 {
        let n = decode_fb_req_base36(token).unwrap_or(1);
        return encode_fb_req_base36(n + offset);
    }
    if token.chars().all(|c| c.is_ascii_digit()) {
        let n = token.parse::<u64>().unwrap_or(1);
        return (n + offset).to_string();
    }
    encode_fb_req_base36(1 + offset)
}

fn encode_fb_req_base36(mut n: u64) -> String {
    if n == 0 {
        return "0".into();
    }
    let mut digits = Vec::new();
    while n > 0 {
        let rem = (n % 36) as usize;
        digits.push(FB_REQ_ALPHABET[rem]);
        n /= 36;
    }
    digits.reverse();
    String::from_utf8(digits).unwrap_or_else(|_| "1".into())
}

fn split_trailing_ascii_digits(s: &str) -> Option<(&str, &str)> {
    let mut i = s.len();
    while i > 0 && s.as_bytes()[i - 1].is_ascii_digit() {
        i -= 1;
    }
    if i == s.len() || i == 0 {
        return None;
    }
    Some((&s[..i], &s[i..]))
}

pub fn collect_live_replay_form_fields(form: &HashMap<String, String>) -> HashMap<String, String> {
    const REGENERATED: &[&str] = &[
        "doc_id", "fb_dtsg", "lsd", "variables", "__req", "__s", "__spin_r", "__spin_t",
        "__user",
    ];
    form.iter()
        .filter(|(k, v)| {
            !REGENERATED
                .iter()
                .any(|s| k.eq_ignore_ascii_case(s))
                && !v.trim().is_empty()
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub fn spin_tokens_from_post_form(
    form: &HashMap<String, String>,
) -> (Option<String>, Option<String>) {
    let spin_r = form
        .get("__spin_r")
        .filter(|s| !s.trim().is_empty())
        .cloned();
    let spin_t = form
        .get("__spin_t")
        .filter(|s| !s.trim().is_empty())
        .cloned();
    (spin_r, spin_t)
}

/// Fill page-1 spin from the captured POST when the GraphQL body omits `extensions.__spin_*`.
pub fn supplement_page1_spin_from_post(post: &ParsedPostTemplate, page1: &mut ParsedPage1) {
    if page1.spin_r.is_some() && page1.spin_t.is_some() && !page1.meta.spin_field_paths.is_empty()
    {
        return;
    }
    let (post_r, post_t) = spin_tokens_from_post_form(&post.form_fields);
    if page1.spin_r.is_none() {
        page1.spin_r = post_r;
    }
    if page1.spin_t.is_none() {
        page1.spin_t = post_t;
    }
    if page1.meta.spin_field_paths.is_empty()
        && page1.spin_r.is_some()
        && page1.spin_t.is_some()
    {
        page1.meta.spin_field_paths = default_spin_field_paths();
    }
}

pub fn extract_spin_tokens(value: &Value, paths: &[String]) -> (Option<String>, Option<String>) {
    let mut spin_r = None;
    let mut spin_t = None;
    for path in paths {
        if let Some(v) = value_at_path(value, path).and_then(|v| v.as_str()) {
            if path_ends_with_spin_r(path) {
                spin_r = Some(v.to_string());
            }
            if path_ends_with_spin_t(path) {
                spin_t = Some(v.to_string());
            }
        }
    }
    if spin_r.is_none() || spin_t.is_none() {
        let (fb_r, fb_t) = extract_spin_tokens_live_fallback(value);
        spin_r = spin_r.or(fb_r);
        spin_t = spin_t.or(fb_t);
    }
    (spin_r, spin_t)
}

fn value_at_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for part in path.split('.') {
        current = match current {
            Value::Object(map) => map.get(part)?,
            Value::Array(arr) => part.parse::<usize>().ok().and_then(|i| arr.get(i))?,
            _ => return None,
        };
    }
    Some(current)
}

fn value_at_path_mut<'a>(value: &'a mut Value, path: &str) -> Option<&'a mut Value> {
    let mut current = value;
    for part in path.split('.') {
        current = match current {
            Value::Object(map) => map.get_mut(part)?,
            Value::Array(arr) => part.parse::<usize>().ok().and_then(|i| arr.get_mut(i))?,
            _ => return None,
        };
    }
    Some(current)
}

/// Per-edge suffixed listing id from operator export (`REDACTED_LISTING_ID_1`, …).
pub fn is_per_edge_redacted_listing_id(id: &str) -> bool {
    let Some(suffix) = id.strip_prefix("REDACTED_LISTING_ID_") else {
        return false;
    };
    !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit())
}

pub fn is_legacy_uniform_listing_id(id: &str) -> bool {
    id == LEGACY_UNIFORM_LISTING_ID
}

/// True when multiple scoped edges share the pre-suffix uniform listing id.
pub fn page1_has_collapsed_legacy_listing_ids(body: &str) -> Result<bool, String> {
    let value = parse_fb_json_value(body)?;
    let Some(path) = find_scoped_listing_edges_path(&value) else {
        return Ok(false);
    };
    let Some(edges) = value_at_path(&value, &path).and_then(Value::as_array) else {
        return Ok(false);
    };
    let legacy_edges = edges
        .iter()
        .filter(|edge| {
            listing_id_from_edge(edge).is_some_and(|id| is_legacy_uniform_listing_id(&id))
        })
        .count();
    Ok(legacy_edges > 1)
}

/// Field names redacted in exported page-1 listing payloads (operator disk).
const LISTING_EXPORT_REDACT_KEYS: &[&str] = &[
    "id",
    "marketplace_listing_title",
    "formatted_amount",
    "uri",
    "city",
    "state",
];

/// Redact a GraphQL JSON response for operator export (`response_page1.json`).
pub fn redact_graphql_response_body(body: &str) -> Result<String, String> {
    let mut value: Value = parse_fb_json_value(body).map_err(|e| format!("page1 response JSON: {e}"))?;
    redact_value_secrets(&mut value);
    redact_graphql_response_spin_fields(&mut value);
    redact_listing_export_fields_except_ids(&mut value);
    redact_scoped_listing_ids(&mut value);
    let mut out = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    out.push('\n');
    Ok(out)
}

fn redact_listing_export_fields_except_ids(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if k == "id" {
                    continue;
                }
                if v.is_string() && LISTING_EXPORT_REDACT_KEYS.contains(&k.as_str()) {
                    let raw = v.as_str().unwrap_or("");
                    if !is_fixture_redacted_placeholder(raw) {
                        *v = Value::String(redact_listing_field_value(k, raw));
                    }
                } else {
                    redact_listing_export_fields_except_ids(v);
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                redact_listing_export_fields_except_ids(v);
            }
        }
        _ => {}
    }
}

/// Assign unique suffixed listing ids only under scoped marketplace feed edges.
fn redact_scoped_listing_ids(value: &mut Value) {
    let Some(path) = find_scoped_listing_edges_path(value) else {
        return;
    };
    let path = path.clone();
    let Some(edges) = value_at_path_mut(value, &path).and_then(|v| v.as_array_mut()) else {
        return;
    };
    let mut seq = 0u32;
    for edge in edges.iter_mut() {
        let Some(listing) = listing_object_mut(edge) else {
            continue;
        };
        let Value::Object(map) = listing else {
            continue;
        };
        let Some(raw) = map.get("id").and_then(Value::as_str) else {
            continue;
        };
        if is_per_edge_redacted_listing_id(raw) {
            continue;
        }
        seq += 1;
        map.insert(
            "id".into(),
            Value::String(format!("{REDACTED}_LISTING_ID_{seq}")),
        );
    }
}

fn listing_object_mut(edge: &mut Value) -> Option<&mut Value> {
    if edge.get("node").is_some() {
        let node = edge.get_mut("node")?;
        if node.get("listing").is_some() {
            return node.get_mut("listing");
        }
        if node.get("marketplace_listing_title").is_some() || node.get("id").is_some() {
            return Some(node);
        }
        return None;
    }
    if edge.get("listing").is_some() {
        return edge.get_mut("listing");
    }
    if edge.get("marketplace_listing_title").is_some() || edge.get("id").is_some() {
        return Some(edge);
    }
    None
}

fn redact_listing_field_value(key: &str, value: &str) -> String {
    match key {
        "marketplace_listing_title" => {
            let suffix = value
                .split_whitespace()
                .last()
                .filter(|s| !s.starts_with("REDACTED"))
                .unwrap_or("Listing");
            format!("{REDACTED} {suffix}")
        }
        "uri" => format!("https://scontent.example/{REDACTED}.jpg"),
        _ => REDACTED.into(),
    }
}

fn redact_graphql_response_spin_fields(value: &mut Value) {
    let Value::Object(root) = value else {
        return;
    };
    let Some(Value::Object(ext)) = root.get_mut("extensions") else {
        return;
    };
    for (k, v) in ext.iter_mut() {
        if !k.starts_with("__spin") && k != "__hsi" && k != "__rev" {
            continue;
        }
        if v.is_string() {
            let suffix = k.trim_start_matches("__").to_uppercase();
            *v = Value::String(format!("{REDACTED}_{suffix}"));
        }
    }
}

/// Redact secrets in a urlencoded POST body for artifact/fixture output.
pub fn redact_post_body(body: &str) -> String {
    let mut fields = parse_urlencoded_post(body);
    for (k, v) in fields.iter_mut() {
        if k.eq_ignore_ascii_case("doc_id") {
            *v = REDACTED_DOC_ID.into();
        } else if is_post_body_secret_key(k) && !k.eq_ignore_ascii_case("doc_id") {
            *v = REDACTED.into();
        } else if k == "variables" {
            *v = redact_variables_json(v);
        }
    }
    encode_urlencoded_sorted(fields.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

fn redact_variables_json(raw: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(raw) else {
        return REDACTED.into();
    };
    redact_value_secrets(&mut value);
    value.to_string()
}

/// True when `variables` JSON has no live cursor/token/`after` string fields (fixture-safe).
pub fn variables_json_is_fixture_redacted(raw: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return raw == REDACTED;
    };
    variables_value_is_fixture_redacted(&value)
}

fn variables_value_is_fixture_redacted(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().all(|(k, v)| {
            if k.contains("cursor") || k.contains("token") || k == "after" {
                if let Value::String(s) = v {
                    if !is_fixture_redacted_placeholder(s) {
                        return false;
                    }
                }
            }
            variables_value_is_fixture_redacted(v)
        }),
        Value::Array(items) => items.iter().all(variables_value_is_fixture_redacted),
        _ => true,
    }
}

fn redact_value_secrets(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if k.contains("cursor") || k.contains("token") || k == "after" {
                    if v.is_string() {
                        *v = Value::String(REDACTED.into());
                    }
                } else {
                    redact_value_secrets(v);
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                redact_value_secrets(v);
            }
        }
        _ => {}
    }
}

pub fn urlencoding_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

pub fn extract_session_fields(
    form: &HashMap<String, String>,
    cookies: &[(String, String)],
) -> SessionTokens {
    SessionTokens {
        fb_dtsg: form.get("fb_dtsg").cloned(),
        lsd: form.get("lsd").cloned(),
        cookies: cookies
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    }
}

/// Redact a cookie value for fixture/export helpers (operator artifacts use live values).
pub fn redact_cookie_value(name: &str, _value: &str) -> String {
    let _ = name;
    REDACTED.into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTokens {
    pub fb_dtsg: Option<String>,
    pub lsd: Option<String>,
    pub cookies: Vec<(String, String)>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const EXPECTED_CURSOR_JSON_PATH: &str = "/data/marketplace_search/feed_units/page_info";
    const EXPECTED_LISTING_JSON_PATHS: &[&str] = &["data.marketplace_search.feed_units.edges"];

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graphql")
    }

    #[test]
    fn parses_capture_meta_from_fixtures() {
        let post = std::fs::read_to_string(fixture_dir().join("request_post.txt")).unwrap();
        let response = std::fs::read_to_string(fixture_dir().join("response_page1.json")).unwrap();
        let form = parse_urlencoded_post(&post);
        let doc_id = extract_doc_id(&form).unwrap();
        let parsed = parse_page1_response(&response, &doc_id, "MarketplaceSearchQuery").unwrap();
        assert_eq!(parsed.meta.doc_id, "REDACTED_DOC_ID");
        assert_eq!(parsed.listing_count, 2);
        assert!(parsed.end_cursor.as_ref().unwrap().contains("CURSOR"));
        assert_eq!(parsed.meta.cursor_json_path, EXPECTED_CURSOR_JSON_PATH);
        assert_eq!(
            parsed.meta.listing_json_paths,
            EXPECTED_LISTING_JSON_PATHS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
        assert!(response_has_listing_edges(&response));
    }

    #[test]
    fn marketplace_candidate_requires_signals() {
        let post = std::fs::read_to_string(fixture_dir().join("request_post.txt")).unwrap();
        assert!(is_marketplace_graphql_candidate(
            "POST",
            "https://www.facebook.com/api/graphql",
            Some(&post)
        ));
        assert!(!is_marketplace_graphql_candidate(
            "GET",
            "https://www.facebook.com/api/graphql",
            Some(&post)
        ));
    }

    #[test]
    fn graphql_post_without_body_still_matches_url() {
        assert!(is_graphql_post(
            "POST",
            "https://www.facebook.com/api/graphql"
        ));
        assert!(!is_marketplace_graphql_candidate(
            "POST",
            "https://www.facebook.com/api/graphql",
            None
        ));
    }

    #[test]
    fn unrelated_graphql_query_field_does_not_match() {
        let body = "doc_id=1&variables=%7B%22query%22%3A%22something%22%7D";
        assert!(!is_marketplace_search_body(body));
    }

    #[test]
    fn session_tokens_preserve_cookie_values_for_operator_artifact() {
        let tokens = extract_session_fields(
            &HashMap::new(),
            &[("c_user".into(), "1".into()), ("fr".into(), "x".into())],
        );
        assert_eq!(tokens.cookies[0].1, "1");
        assert_eq!(tokens.cookies[1].1, "x");
    }

    #[test]
    fn redact_cookie_value_masks_secrets() {
        assert_eq!(redact_cookie_value("c_user", "secret"), REDACTED);
    }

    #[test]
    fn redact_graphql_response_body_masks_listing_fields() {
        let raw = std::fs::read_to_string(fixture_dir().join("response_page1.json")).unwrap();
        let redacted = redact_graphql_response_body(&raw).unwrap();
        assert!(!redacted.contains("Clearwater"));
        assert!(redacted.contains("REDACTED_LISTING_ID_1"));
        assert!(redacted.contains("REDACTED_LISTING_ID_2"));
    }

    #[test]
    fn redact_graphql_response_body_assigns_distinct_listing_ids() {
        let raw = std::fs::read_to_string(fixture_dir().join("response_page1.json")).unwrap();
        let redacted = redact_graphql_response_body(&raw).unwrap();
        let value: Value = serde_json::from_str(&redacted).unwrap();
        let ids = listing_ids_from_response(&value);
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], "REDACTED_LISTING_ID_1");
        assert_eq!(ids[1], "REDACTED_LISTING_ID_2");
    }

    #[test]
    fn redact_graphql_response_body_is_idempotent() {
        let raw = std::fs::read_to_string(fixture_dir().join("response_page1.json")).unwrap();
        let once = redact_graphql_response_body(&raw).unwrap();
        let twice = redact_graphql_response_body(&once).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn redact_migrates_legacy_uniform_listing_id_to_suffixed() {
        let raw = std::fs::read_to_string(fixture_dir().join("response_page1.json")).unwrap();
        let legacy = raw
            .replace("112233445566778", LEGACY_UNIFORM_LISTING_ID)
            .replace("998877665544332", LEGACY_UNIFORM_LISTING_ID);
        let redacted = redact_graphql_response_body(&legacy).unwrap();
        assert!(redacted.contains("REDACTED_LISTING_ID_1"));
        assert!(redacted.contains("REDACTED_LISTING_ID_2"));
        assert!(!redacted.contains(&format!("\"id\": \"{LEGACY_UNIFORM_LISTING_ID}\"")));
    }

    #[test]
    fn page1_has_collapsed_legacy_listing_ids_detects_duplicates() {
        let raw = std::fs::read_to_string(fixture_dir().join("response_page1.json")).unwrap();
        let legacy = raw
            .replace("112233445566778", LEGACY_UNIFORM_LISTING_ID)
            .replace("998877665544332", LEGACY_UNIFORM_LISTING_ID);
        assert!(page1_has_collapsed_legacy_listing_ids(&legacy).unwrap());
        let redacted = redact_graphql_response_body(&legacy).unwrap();
        assert!(!page1_has_collapsed_legacy_listing_ids(&redacted).unwrap());
    }

    fn listing_ids_from_response(value: &Value) -> Vec<String> {
        let mut ids = Vec::new();
        collect_listing_ids(value, &mut ids);
        ids
    }

    fn collect_listing_ids(value: &Value, ids: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(id) = map
                    .get("listing")
                    .and_then(|l| l.get("id"))
                    .and_then(Value::as_str)
                {
                    ids.push(id.to_string());
                }
                for v in map.values() {
                    collect_listing_ids(v, ids);
                }
            }
            Value::Array(items) => {
                for v in items {
                    collect_listing_ids(v, ids);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn redact_graphql_response_body_masks_cursor_and_spin() {
        let raw = r#"{
            "data": {"marketplace_search": {"feed_units": {"page_info": {"end_cursor": "live-cursor"}}}},
            "extensions": {"__spin_r": "r1", "__spin_t": "t1"}
        }"#;
        let redacted = redact_graphql_response_body(raw).unwrap();
        assert!(redacted.contains("REDACTED"));
        assert!(!redacted.contains("live-cursor"));
        assert!(!redacted.contains("\"r1\""));
    }

    #[test]
    fn redact_post_body_masks_live_doc_id() {
        let body = "doc_id=123456789012345&fb_dtsg=live-secret&fb_api_req_friendly_name=MarketplaceSearchQuery";
        let redacted = redact_post_body(body);
        assert!(redacted.contains("doc_id=REDACTED_DOC_ID"));
        assert!(!redacted.contains("123456789012345"));
        assert!(redacted.contains("fb_dtsg=REDACTED"));
        assert!(!redacted.contains("live-secret"));
    }

    #[test]
    fn redact_post_body_masks_hs() {
        let body = "__hs=live-hs&fb_api_req_friendly_name=MarketplaceSearchQuery";
        let redacted = redact_post_body(body);
        assert!(redacted.contains("__hs=REDACTED"));
        assert!(!redacted.contains("live-hs"));
    }

    #[test]
    fn redact_post_body_field_order_is_deterministic() {
        let body = "z_last=1&doc_id=123456789012345&a_first=2&fb_dtsg=secret";
        let a = redact_post_body(body);
        let b = redact_post_body(body);
        assert_eq!(a, b);
        assert!(a.starts_with("a_first=2&"));
        assert!(a.contains("doc_id=REDACTED_DOC_ID"));
    }

    #[test]
    fn post_body_secret_keys_include_hs_with_single_hsi_entry() {
        assert!(POST_BODY_SECRET_KEYS
            .iter()
            .any(|k| k.eq_ignore_ascii_case("__hs")));
        assert!(is_post_body_secret_key("__hs"));
        let hsi_count = POST_BODY_SECRET_KEYS
            .iter()
            .filter(|k| k.eq_ignore_ascii_case("__hsi"))
            .count();
        assert_eq!(hsi_count, 1);
        assert!(!POST_BODY_SECRET_KEYS
            .iter()
            .any(|k| k.eq_ignore_ascii_case("hsi")));
    }

    fn minimal_listing_edge(id: &str) -> Value {
        serde_json::json!({
            "node": {
                "listing": {
                    "id": id,
                    "marketplace_listing_title": "Test"
                }
            }
        })
    }

    #[test]
    fn scoped_edges_path_accepts_empty_array_with_page_info() {
        let value = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "CURSOR_EMPTY"
                        }
                    }
                }
            }
        });
        let pagination = scoped_pagination_from_value(&value);
        assert_eq!(pagination.end_cursor.as_deref(), Some("CURSOR_EMPTY"));
        assert!(!response_has_listing_edges(&value.to_string()));
    }

    #[test]
    fn extensions_is_final_false_reads_extensions_flag() {
        let body = serde_json::json!({
            "extensions": { "is_final": false }
        })
        .to_string();
        assert!(extensions_is_final_false(&body));
        let terminal = serde_json::json!({ "extensions": { "is_final": true } }).to_string();
        assert!(!extensions_is_final_false(&terminal));
        assert!(extensions_is_final_true(&terminal));
    }

    #[test]
    fn find_end_cursor_prefers_marketplace_search_over_earlier_page_info() {
        let response = serde_json::json!({
            "data": {
                "a_wrong_feed": {
                    "page_info": {
                        "has_next_page": true,
                        "end_cursor": "WRONG_CURSOR_EARLIER_IN_TREE"
                    }
                },
                "marketplace_search": {
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "CORRECT_MARKETPLACE_CURSOR"
                        }
                    }
                }
            }
        });
        let (cursor, path) = find_end_cursor(&response).unwrap();
        assert_eq!(cursor, "CORRECT_MARKETPLACE_CURSOR");
        assert_eq!(path, "/data/marketplace_search/feed_units/page_info");
    }

    #[test]
    fn find_end_cursor_accepts_page_info_without_has_next_page() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")],
                        "page_info": {
                            "end_cursor": "CURSOR_NO_HAS_NEXT"
                        }
                    }
                }
            }
        });
        let (cursor, path) = find_end_cursor(&response).unwrap();
        assert_eq!(cursor, "CURSOR_NO_HAS_NEXT");
        assert_eq!(path, "/data/marketplace_search/feed_units/page_info");
    }

    #[test]
    fn find_end_cursor_rejects_empty_end_cursor() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": ""
                        }
                    }
                }
            }
        });
        assert!(find_end_cursor(&response).is_none());
    }

    #[test]
    fn find_end_cursor_prefers_marketplace_search_over_decoy_listing_edges() {
        let response = serde_json::json!({
            "data": {
                "a_wrong_feed": {
                    "edges": [minimal_listing_edge("111111111111111")],
                    "page_info": {
                        "has_next_page": true,
                        "end_cursor": "WRONG_CURSOR_FROM_DECOY_EDGES"
                    }
                },
                "marketplace_search": {
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "CORRECT_MARKETPLACE_CURSOR"
                        }
                    }
                }
            }
        });
        let (cursor, path) = find_end_cursor(&response).unwrap();
        assert_eq!(cursor, "CORRECT_MARKETPLACE_CURSOR");
        assert_eq!(path, EXPECTED_CURSOR_JSON_PATH);
    }

    #[test]
    fn find_end_cursor_accepts_has_next_page_false() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")],
                        "page_info": {
                            "has_next_page": false,
                            "end_cursor": "CURSOR_LAST_PAGE"
                        }
                    }
                }
            }
        });
        let (cursor, _) = find_end_cursor(&response).unwrap();
        assert_eq!(cursor, "CURSOR_LAST_PAGE");
    }

    #[test]
    fn find_end_cursor_rejects_non_boolean_has_next_page() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")],
                        "page_info": {
                            "has_next_page": "true",
                            "end_cursor": "SHOULD_REJECT"
                        }
                    }
                }
            }
        });
        assert!(find_end_cursor(&response).is_none());
    }

    #[test]
    fn find_end_cursor_supports_array_indexed_feed_parent() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "items": [{
                        "feed_units": {
                            "edges": [minimal_listing_edge("112233445566778")],
                            "page_info": {
                                "has_next_page": true,
                                "end_cursor": "CURSOR_ARRAY_FEED"
                            }
                        }
                    }]
                }
            }
        });
        let (cursor, path) = find_end_cursor(&response).unwrap();
        assert_eq!(cursor, "CURSOR_ARRAY_FEED");
        assert_eq!(
            path,
            "/data/marketplace_search/items/0/feed_units/page_info"
        );
    }

    #[test]
    fn parse_page1_errors_when_no_listing_edges() {
        let err = parse_page1_response("{}", "doc", "MarketplaceSearchQuery").unwrap_err();
        assert!(err.contains("no marketplace listing edges"));
    }

    #[test]
    fn parse_page1_errors_when_listing_edges_without_page_info() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")]
                    }
                }
            }
        });
        let err = parse_page1_response(&response.to_string(), "doc", "MarketplaceSearchQuery")
            .unwrap_err();
        assert!(err.contains("no marketplace listing edges"));
    }

    #[test]
    fn scoped_edges_rejects_empty_marketplace_search_with_decoy_sibling() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": { "other": {} },
                "a_wrong_feed": {
                    "edges": [minimal_listing_edge("111111111111111")],
                    "page_info": {
                        "has_next_page": true,
                        "end_cursor": "DECOY_CURSOR"
                    }
                }
            }
        });
        assert!(find_end_cursor(&response).is_none());
        assert!(!response_has_listing_edges(&response.to_string()));
    }

    #[test]
    fn count_scoped_listing_edges_ignores_empty_listing_object() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [
                            { "node": { "listing": {} } },
                            {
                                "node": {
                                    "id": "998877665544332",
                                    "listing": {}
                                }
                            },
                            minimal_listing_edge("112233445566778"),
                        ],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "CURSOR_ONE_LISTING"
                        }
                    }
                }
            }
        });
        assert_eq!(count_scoped_listing_edges(&response), 2);
        let page1 = parse_page1_response(
            &response.to_string(),
            "12345678901234567",
            "MarketplaceSearchQuery",
        )
        .expect("page1");
        assert_eq!(page1.listing_count, 2);
        let parsed = crate::parse::graphql::parse_listings_from_value(
            &response,
            &["data.marketplace_search.feed_units.edges".into()],
        )
        .expect("harvest parse");
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn scoped_edges_prefers_nested_feed_units_over_shallow_sibling_edges() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "edges": [minimal_listing_edge("111111111111111")],
                    "page_info": {
                        "has_next_page": true,
                        "end_cursor": "SHALLOW_DECOY_CURSOR"
                    },
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "NESTED_FEED_CURSOR"
                        }
                    }
                }
            }
        });
        let (cursor, path) = find_end_cursor(&response).unwrap();
        assert_eq!(cursor, "NESTED_FEED_CURSOR");
        assert_eq!(path, "/data/marketplace_search/feed_units/page_info");
        assert_eq!(count_scoped_listing_edges(&response), 1);
    }

    #[test]
    fn find_end_cursor_supports_commerce_search_only_payload() {
        let response = serde_json::json!({
            "data": {
                "commerce_search": {
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "COMMERCE_CURSOR"
                        }
                    }
                }
            }
        });
        let (cursor, path) = find_end_cursor(&response).unwrap();
        assert_eq!(cursor, "COMMERCE_CURSOR");
        assert_eq!(path, "/data/commerce_search/feed_units/page_info");
    }

    #[test]
    fn capture_qualification_ignores_decoy_edges_outside_marketplace_subtree() {
        let response = serde_json::json!({
            "data": {
                "a_wrong_feed": {
                    "edges": [minimal_listing_edge("111111111111111")],
                    "page_info": {
                        "has_next_page": true,
                        "end_cursor": "DECOY"
                    }
                },
                "marketplace_search": {
                    "feed_units": {
                        "edges": [minimal_listing_edge("112233445566778")],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "OK"
                        }
                    }
                }
            }
        });
        assert!(response_has_listing_edges(&response.to_string()));
        let parsed =
            parse_page1_response(&response.to_string(), "doc", "MarketplaceSearchQuery").unwrap();
        assert_eq!(parsed.listing_count, 1);
        assert_eq!(parsed.end_cursor.as_deref(), Some("OK"));
    }

    #[test]
    fn variables_json_fixture_redacted_detects_live_cursor_token_after() {
        let safe = r#"{"buyLocation":{"latitude":0.0},"query":"dewalt"}"#;
        assert!(variables_json_is_fixture_redacted(safe));
        let live_cursor = r#"{"cursor":"live-page-cursor","query":"dewalt"}"#;
        assert!(!variables_json_is_fixture_redacted(live_cursor));
        let redacted_cursor = r#"{"cursor":"REDACTED","query":"dewalt"}"#;
        assert!(variables_json_is_fixture_redacted(redacted_cursor));
        let live_token = r#"{"access_token":"live-secret","query":"dewalt"}"#;
        assert!(!variables_json_is_fixture_redacted(live_token));
        let redacted_token = r#"{"access_token":"REDACTED","query":"dewalt"}"#;
        assert!(variables_json_is_fixture_redacted(redacted_token));
        let live_after = r#"{"after":"live-page-2","query":"dewalt"}"#;
        assert!(!variables_json_is_fixture_redacted(live_after));
        let redacted_after = r#"{"after":"REDACTED","query":"dewalt"}"#;
        assert!(variables_json_is_fixture_redacted(redacted_after));
    }

    fn page1_body_with_listings(spin_json: &str) -> String {
        format!(
            r#"{{
            "data": {{
                "marketplace_search": {{
                    "feed_units": {{
                        "edges": [{}],
                        "page_info": {{ "has_next_page": true, "end_cursor": "CURSOR1" }}
                    }}
                }}
            }},
            {spin_json}
        }}"#,
            serde_json::to_string(&minimal_listing_edge("112233445566778")).unwrap()
        )
    }

    #[test]
    fn parse_page1_uses_server_metadata_spin_when_extensions_omit_spin() {
        let body = page1_body_with_listings(
            r#""extensions": {"server_metadata": {"spin_r": "111", "spin_t": "222"}}"#,
        );
        let page1 = parse_page1_response(&body, "12345678901234567", "MarketplaceSearchQuery")
            .expect("page1");
        assert_eq!(page1.spin_r.as_deref(), Some("111"));
        assert_eq!(page1.spin_t.as_deref(), Some("222"));
        assert!(!page1.meta.spin_field_paths.is_empty());
    }

    #[test]
    fn fb_req_for_harvest_page_increments_numeric_bootstrap() {
        assert_eq!(fb_req_for_harvest_page(Some("15"), 2), "16");
        assert_eq!(fb_req_for_harvest_page(Some("1"), 2), "2");
        assert_eq!(fb_req_for_harvest_page(None, 3), "3");
    }

    #[test]
    fn fb_req_for_harvest_page_increments_base36_bootstrap() {
        assert_eq!(fb_req_for_harvest_page(Some("b"), 2), "c");
        assert_eq!(fb_req_for_harvest_page(Some("a"), 3), "c");
    }

    #[test]
    fn fb_s_for_harvest_page_advances_all_colon_segments() {
        assert_eq!(
            fb_s_for_harvest_page(Some("zxug1x:ttubji:uxi4eu"), 2),
            "zxug1y:ttubjj:uxi4ev"
        );
    }

    #[test]
    fn parse_fb_json_value_strips_for_prefix() {
        let raw = r#"for (;;);{"extensions":{"__spin_r":"1","__spin_t":"2"}}"#;
        let v = parse_fb_json_value(raw).expect("strip");
        assert_eq!(v["extensions"]["__spin_r"], "1");
    }

    #[test]
    fn supplement_page1_spin_from_post_fills_paths_when_response_omits_spin() {
        let body = page1_body_with_listings(r#""extensions": {}"#);
        let mut page1 = parse_page1_response(&body, "12345678901234567", "MarketplaceSearchQuery")
            .expect("page1");
        assert!(page1.meta.spin_field_paths.is_empty());
        let mut form = HashMap::new();
        form.insert("__spin_r".into(), "POST_R".into());
        form.insert("__spin_t".into(), "POST_T".into());
        let post = ParsedPostTemplate {
            doc_id: "12345678901234567".into(),
            friendly_name: "MarketplaceSearchQuery".into(),
            post_body: String::new(),
            headers: HashMap::new(),
            form_fields: form,
        };
        supplement_page1_spin_from_post(&post, &mut page1);
        assert_eq!(page1.spin_r.as_deref(), Some("POST_R"));
        assert_eq!(page1.spin_t.as_deref(), Some("POST_T"));
        assert_eq!(
            page1.meta.spin_field_paths,
            default_spin_field_paths()
        );
    }
}
