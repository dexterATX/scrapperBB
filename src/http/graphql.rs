//! Build Facebook GraphQL POST bodies from [`BootstrapArtifact`] with spin/cursor regeneration.
//!
//! [`classify_graphql_auth`] inspects JSON `errors[]` messages. [`classify_harvest_response_auth`]
//! also treats obvious HTML login/checkpoint interstitials as auth (exit **3**). Other non-JSON
//! HTTP 200 bodies still map to [`HttpError::Json`] (exit **4**).

use crate::bootstrap::artifact::BootstrapArtifact;
use crate::bootstrap::graphql_parse::{
    encode_urlencoded_form, extensions_is_final_false, extensions_is_final_true,
    extract_hsi_rev_from_response, extract_scoped_pagination_from_response,
    extract_spin_tokens_from_response, is_fixture_redacted_placeholder, is_post_body_secret_key,
    fb_req_for_harvest_page, fb_s_for_harvest_page, parse_fb_json_value, parse_urlencoded_post,
    response_has_listing_edges,
    ScopedPagination, REDACTED, REDACTED_DOC_ID,
};
use crate::http::error::HttpError;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashMap;

/// Mutable replay state across harvest pages (page 2+).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphqlReplayState {
    /// `__req` for the next POST (`2` for first harvest page after bootstrap).
    pub next_req: u32,
    pub spin_r: Option<String>,
    pub spin_t: Option<String>,
    pub hsi: Option<String>,
    pub rev: Option<String>,
    /// Cursor injected into `variables` for the next POST.
    pub next_cursor: Option<String>,
    /// Cookie jar refreshed from GraphQL `Set-Cookie` during harvest.
    pub cookies: HashMap<String, String>,
    /// Consecutive harvest responses with empty listing `edges` and `extensions.is_final` false.
    pub consecutive_empty_non_final: u32,
    /// Optional `count` (page size) injected into `variables` (`SCRAPE_PAGE_SIZE`); `None` = FB default.
    pub page_size: Option<u32>,
}

/// Page size from `SCRAPE_PAGE_SIZE` (must be a positive integer); `None` keeps Facebook's default.
pub fn configured_page_size() -> Option<u32> {
    std::env::var("SCRAPE_PAGE_SIZE")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| *n > 0)
}

/// Streak length for DESIGN mid-harvest session expiry (empty edges + `is_final` false).
pub const SESSION_EXPIRED_EMPTY_STREAK: u32 = 2;

/// Built POST ready for [`FacebookGraphqlClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltGraphqlRequest {
    pub url: String,
    pub headers: HashMap<String, String>,
    pub body: String,
    pub cookie_header: String,
}

impl GraphqlReplayState {
    /// Seed from bootstrap artifact (page 1 capture). First harvest POST uses `next_req = 2`.
    pub fn from_artifact(artifact: &BootstrapArtifact) -> Result<Self, HttpError> {
        let spin_r = live_or_none(artifact.session_bundle.spin_r.as_deref());
        let spin_t = live_or_none(artifact.session_bundle.spin_t.as_deref());
        let next_cursor = live_or_none(artifact.session_bundle.end_cursor.as_deref());
        let skeleton = parse_urlencoded_post(&artifact.post_template_redacted.body);
        let hsi = skeleton
            .get("__hsi")
            .and_then(|v| live_or_none(Some(v.as_str())));
        let rev = skeleton
            .get("__rev")
            .and_then(|v| live_or_none(Some(v.as_str())));
        Ok(Self {
            next_req: 2,
            spin_r,
            spin_t,
            hsi,
            rev,
            next_cursor,
            cookies: artifact.session_bundle.cookies.clone(),
            consecutive_empty_non_final: 0,
            page_size: configured_page_size(),
        })
    }

    /// Fill replay fields dropped for redacted fixture artifacts from page-1 JSON.
    ///
    /// Only copies **live** (non-placeholder) tokens. Each of `next_cursor`, `spin_r`, `spin_t`,
    /// and `hsi` is set only when that field is still empty in state.
    pub fn supplement_from_page1_body(
        &mut self,
        artifact: &BootstrapArtifact,
        page1_body: &str,
    ) -> Result<(), HttpError> {
        let fixture_replay = !artifact_requires_live_replay(artifact);
        if self.next_cursor.as_ref().is_none_or(|c| c.is_empty()) {
            let pagination =
                extract_scoped_pagination_from_response(page1_body).map_err(HttpError::Build)?;
            if let Some(cursor) = token_from_page1_for_replay(pagination.end_cursor, fixture_replay)
            {
                self.next_cursor = Some(cursor);
            }
        }
        if self.spin_r.as_ref().is_none_or(|s| s.is_empty())
            || self.spin_t.as_ref().is_none_or(|s| s.is_empty())
        {
            let (spin_r, spin_t) =
                extract_spin_tokens_from_response(page1_body, &artifact.spin_field_paths)
                    .map_err(HttpError::Build)?;
            if self.spin_r.as_ref().is_none_or(|s| s.is_empty()) {
                if let Some(sr) = token_from_page1_for_replay(spin_r, fixture_replay) {
                    self.spin_r = Some(sr);
                }
            }
            if self.spin_t.as_ref().is_none_or(|s| s.is_empty()) {
                if let Some(st) = token_from_page1_for_replay(spin_t, fixture_replay) {
                    self.spin_t = Some(st);
                }
            }
        }
        if self.hsi.as_ref().is_none_or(|s| s.is_empty()) {
            let (hsi, _) = extract_hsi_rev_from_response(page1_body, &artifact.spin_field_paths)
                .map_err(HttpError::Build)?;
            if let Some(h) = token_from_page1_for_replay(hsi, fixture_replay) {
                self.hsi = Some(h);
            }
        }
        Ok(())
    }

    /// Merge parsed `Set-Cookie` directives into the harvest jar.
    pub fn apply_set_cookies(&mut self, directives: &[SetCookieDirective]) {
        for directive in directives {
            match directive {
                SetCookieDirective::Set { name, value } => {
                    self.cookies.insert(name.clone(), value.clone());
                }
                SetCookieDirective::Remove { name } => {
                    self.cookies.remove(name);
                }
            }
        }
    }

    /// Update spin/cursor/hsi/rev from a GraphQL response before building the next page.
    pub fn apply_response(
        &mut self,
        artifact: &BootstrapArtifact,
        body: &str,
    ) -> Result<(), HttpError> {
        classify_harvest_response_auth(body)?;
        let listing_count_zero = !response_has_listing_edges(body);
        if listing_count_zero {
            if extensions_is_final_false(body) {
                self.consecutive_empty_non_final =
                    self.consecutive_empty_non_final.saturating_add(1);
                if self.consecutive_empty_non_final >= SESSION_EXPIRED_EMPTY_STREAK {
                    return Err(HttpError::Auth);
                }
            } else if extensions_is_final_true(body) {
                self.consecutive_empty_non_final = 0;
            }
        } else {
            self.consecutive_empty_non_final = 0;
        }
        let (spin_r, spin_t) = extract_spin_tokens_from_response(body, &artifact.spin_field_paths)
            .map_err(HttpError::Build)?;
        let (hsi, rev) = extract_hsi_rev_from_response(body, &artifact.spin_field_paths)
            .map_err(HttpError::Build)?;
        let pagination = extract_scoped_pagination_from_response(body).map_err(HttpError::Build)?;
        let spin_missing_in_response = spin_r.as_ref().is_none_or(|s| s.is_empty())
            || spin_t.as_ref().is_none_or(|s| s.is_empty());
        let has_more_pages = pagination
            .end_cursor
            .as_ref()
            .is_some_and(|c| !c.is_empty())
            && pagination.has_next_page != Some(false);
        // Comet marketplace page-2+ often omits `extensions.__spin_*` while still returning edges + cursor.
        let allow_missing_spin = listing_count_zero
            || pagination_terminal_for_spin(&pagination)
            || (!listing_count_zero && spin_missing_in_response && has_more_pages);

        if allow_missing_spin {
            if let Some(sr) = spin_r.filter(|s| !s.is_empty()) {
                self.spin_r = Some(sr);
            }
            if let Some(st) = spin_t.filter(|s| !s.is_empty()) {
                self.spin_t = Some(st);
            }
        } else if spin_r.as_ref().is_none_or(|s| s.is_empty())
            || spin_t.as_ref().is_none_or(|s| s.is_empty())
        {
            return Err(HttpError::MissingSpin(
                "extensions missing __spin_r or __spin_t".into(),
            ));
        } else {
            self.spin_r = spin_r;
            self.spin_t = spin_t;
        }
        if let Some(h) = hsi.filter(|s| !s.is_empty()) {
            self.hsi = Some(h);
        }
        if let Some(r) = rev.filter(|s| !s.is_empty()) {
            self.rev = Some(r);
        }
        self.next_cursor = pagination.end_cursor;
        self.next_req = self.next_req.saturating_add(1);
        Ok(())
    }
}

/// Build the next GraphQL POST (harvest page uses `state.next_req` and `state.next_cursor`).
pub fn build_graphql_request(
    artifact: &BootstrapArtifact,
    state: &GraphqlReplayState,
) -> Result<BuiltGraphqlRequest, HttpError> {
    let cursor = replay_token(state.next_cursor.as_deref(), "end_cursor", artifact)?;
    let fb_dtsg = artifact
        .session_bundle
        .fb_dtsg
        .as_deref()
        .filter(|v| !v.is_empty() && !is_fixture_redacted_placeholder(v))
        .ok_or_else(|| HttpError::Build("sessionBundle.fbDtsg missing for replay".into()))?;
    let lsd = artifact
        .session_bundle
        .lsd
        .as_deref()
        .filter(|v| !v.is_empty() && !is_fixture_redacted_placeholder(v))
        .ok_or_else(|| HttpError::Build("sessionBundle.lsd missing for replay".into()))?;
    if artifact.doc_id == REDACTED_DOC_ID || is_fixture_redacted_placeholder(&artifact.doc_id) {
        return Err(HttpError::Build(
            "artifact docId must be live numeric id for replay".into(),
        ));
    }

    let mut fields = if let Some(live) = artifact.session_bundle.bootstrap_post_body.as_deref() {
        parse_urlencoded_post(live)
    } else {
        parse_urlencoded_post(&artifact.post_template_redacted.body)
    };
    if artifact.session_bundle.bootstrap_post_body.is_none() {
        for (k, v) in &artifact.session_bundle.replay_form_fields {
            if !v.trim().is_empty() {
                fields.insert(k.clone(), v.clone());
            }
        }
    }
    merge_live_post_fields(&mut fields, artifact, state, fb_dtsg, lsd, cursor)?;

    let body = encode_urlencoded_form(&fields);
    let headers = build_replay_headers(artifact, lsd)?;
    let cookie_header = build_cookie_header(&state.cookies);

    Ok(BuiltGraphqlRequest {
        url: artifact.post_template_redacted.url.clone(),
        headers,
        body,
        cookie_header,
    })
}

fn merge_live_post_fields(
    fields: &mut HashMap<String, String>,
    artifact: &BootstrapArtifact,
    state: &GraphqlReplayState,
    fb_dtsg: &str,
    lsd: &str,
    cursor: &str,
) -> Result<(), HttpError> {
    fields.insert("doc_id".into(), artifact.doc_id.clone());
    fields.insert("fb_dtsg".into(), fb_dtsg.to_string());
    fields.insert("lsd".into(), lsd.to_string());
    fields.insert(
        "__req".into(),
        fb_req_for_harvest_page(
            artifact.session_bundle.bootstrap_req.as_deref(),
            state.next_req,
        ),
    );

    let spin_r = replay_token(state.spin_r.as_deref(), "__spin_r", artifact)?;
    let spin_t = replay_token(state.spin_t.as_deref(), "__spin_t", artifact)?;
    fields.insert("__spin_r".into(), spin_r.to_string());
    fields.insert("__spin_t".into(), spin_t.to_string());

    if let Some(hsi) = state
        .hsi
        .as_deref()
        .filter(|s| !s.is_empty() && !is_fixture_redacted_placeholder(s))
    {
        fields.insert("__hsi".into(), hsi.to_string());
    }
    if let Some(rev) = state
        .rev
        .as_deref()
        .filter(|s| !s.is_empty() && !is_fixture_redacted_placeholder(s))
    {
        fields.insert("__rev".into(), rev.to_string());
    }

    if let Some(c_user) = artifact.session_bundle.cookies.get("c_user") {
        if !c_user.trim().is_empty() {
            fields.insert("__user".into(), c_user.clone());
        }
    }
    if fields
        .get("__a")
        .is_some_and(|v| v == REDACTED || is_fixture_redacted_placeholder(v))
    {
        fields.insert("__a".into(), "1".into());
    }
    fields.insert(
        "__s".into(),
        fb_s_for_harvest_page(artifact.session_bundle.bootstrap_s.as_deref(), state.next_req),
    );

    let keys_to_remove: Vec<String> = fields
        .iter()
        .filter(|(key, value)| {
            is_post_body_secret_key(key)
                && (*value == REDACTED || is_fixture_redacted_placeholder(value))
                && !matches!(
                    key.as_str(),
                    "doc_id"
                        | "fb_dtsg"
                        | "lsd"
                        | "__req"
                        | "__spin_r"
                        | "__spin_t"
                        | "__hsi"
                        | "__rev"
                )
        })
        .map(|(k, _)| k.clone())
        .collect();
    for key in keys_to_remove {
        fields.remove(&key);
    }

    let variables = fields
        .get("variables")
        .ok_or_else(|| HttpError::Build("POST template missing variables".into()))?;
    let updated = inject_cursor_into_variables(variables, cursor, state.page_size)?;
    fields.insert("variables".into(), updated);
    Ok(())
}

/// Inject `cursor` (replacing any `after`) and optionally a larger `count` page size into the
/// captured variables skeleton. A larger `count` is best-effort: Facebook may cap it server-side.
pub fn inject_cursor_into_variables(
    variables_json: &str,
    cursor: &str,
    page_size: Option<u32>,
) -> Result<String, HttpError> {
    if variables_json == REDACTED || is_fixture_redacted_placeholder(variables_json) {
        return Err(HttpError::Build(
            "variables skeleton is redacted; need captured JSON in post template".into(),
        ));
    }
    let mut value: Value =
        serde_json::from_str(variables_json).map_err(|e| HttpError::Build(e.to_string()))?;
    let Value::Object(ref mut map) = value else {
        return Err(HttpError::Build("variables must be a JSON object".into()));
    };
    // Comet marketplace expects `cursor` as a JSON *string*, not a nested object.
    map.insert("cursor".into(), Value::String(cursor.to_string()));
    map.remove("after");
    if let Some(count) = page_size {
        map.insert("count".into(), Value::Number(count.into()));
    }
    serde_json::to_string(&value).map_err(|e| HttpError::Build(e.to_string()))
}

fn insert_replay_header(headers: &mut HashMap<String, String>, key: &str, value: String) {
    let remove: Vec<String> = headers
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(key))
        .cloned()
        .collect();
    for k in remove {
        headers.remove(&k);
    }
    headers.insert(key.to_string(), value);
}

fn replay_headers_contains(headers: &HashMap<String, String>, key: &str) -> bool {
    headers.keys().any(|k| k.eq_ignore_ascii_case(key))
}

fn build_replay_headers(
    artifact: &BootstrapArtifact,
    lsd: &str,
) -> Result<HashMap<String, String>, HttpError> {
    let mut headers: HashMap<String, String> = HashMap::new();
    for (k, v) in &artifact.session_bundle.replay_headers {
        if !v.trim().is_empty() {
            insert_replay_header(&mut headers, k, v.clone());
        }
    }
    for (k, v) in &artifact.post_template_redacted.headers {
        let kl = k.to_ascii_lowercase();
        let value = if kl == "cookie" {
            continue;
        } else if kl == "x-fb-lsd" {
            lsd.to_string()
        } else if kl == "x-fb-friendly-name" {
            if v == REDACTED || is_fixture_redacted_placeholder(v) {
                artifact.friendly_name.clone()
            } else {
                v.clone()
            }
        } else if v == REDACTED || is_fixture_redacted_placeholder(v) {
            continue;
        } else {
            v.clone()
        };
        insert_replay_header(&mut headers, k, value);
    }
    if !replay_headers_contains(&headers, "content-type") {
        return Err(HttpError::Build(
            "post template missing content-type header".into(),
        ));
    }
    insert_replay_header(&mut headers, "x-fb-lsd", lsd.to_string());
    if !replay_headers_contains(&headers, "x-fb-friendly-name") {
        insert_replay_header(
            &mut headers,
            "x-fb-friendly-name",
            artifact.friendly_name.clone(),
        );
    }
    if !replay_headers_contains(&headers, "accept") {
        insert_replay_header(&mut headers, "accept", "*/*".into());
    }
    if !replay_headers_contains(&headers, "origin") {
        insert_replay_header(&mut headers, "origin", "https://www.facebook.com".into());
    }
    if !replay_headers_contains(&headers, "referer") {
        insert_replay_header(&mut headers, "referer", artifact.search_url.clone());
    }
    Ok(headers)
}

/// Parsed `Set-Cookie` directive for the harvest cookie jar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetCookieDirective {
    Set { name: String, value: String },
    Remove { name: String },
}

/// Parse all `Set-Cookie` response headers into jar directives.
pub fn parse_set_cookie_headers(headers: &reqwest::header::HeaderMap) -> Vec<SetCookieDirective> {
    let mut out = Vec::new();
    for value in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(s) = value.to_str() else {
            continue;
        };
        if let Some(directive) = parse_set_cookie_header(s) {
            out.push(directive);
        }
    }
    out
}

/// Parse one `Set-Cookie` header (name=value; attributes).
pub fn parse_set_cookie_header(header: &str) -> Option<SetCookieDirective> {
    let mut segments = header.split(';').map(str::trim);
    let first = segments.next()?;
    let (name, value) = first.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let name = name.to_string();
    let value = value.trim().to_string();

    let mut max_age: Option<u64> = None;
    let mut expires: Option<DateTime<Utc>> = None;
    for attr in segments {
        let (key, val) = if let Some((k, v)) = attr.split_once('=') {
            (k.trim().to_ascii_lowercase(), Some(v.trim()))
        } else {
            (attr.to_ascii_lowercase(), None)
        };
        match key.as_str() {
            "max-age" => max_age = val.and_then(|v| v.parse().ok()),
            "expires" => expires = val.and_then(parse_cookie_expires),
            _ => {}
        }
    }

    if value.is_empty() || max_age == Some(0) || expires.is_some_and(|e| e < Utc::now()) {
        Some(SetCookieDirective::Remove { name })
    } else {
        Some(SetCookieDirective::Set { name, value })
    }
}

fn parse_cookie_expires(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc2822(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Terminal pagination for spin relaxation: explicit last page, or omitted `has_next_page` with no cursor.
fn pagination_terminal_for_spin(pagination: &ScopedPagination) -> bool {
    if pagination.has_next_page == Some(false) {
        return true;
    }
    pagination.has_next_page.is_none() && pagination.end_cursor.is_none()
}

/// `name=value; …` sorted by name for stable tests.
pub fn build_cookie_header(cookies: &HashMap<String, String>) -> String {
    let mut pairs: Vec<_> = cookies
        .iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    pairs.sort_by_key(|(k, _)| *k);
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn live_or_none(value: Option<&str>) -> Option<String> {
    value
        .filter(|v| !v.is_empty() && !is_fixture_redacted_placeholder(v))
        .map(str::to_string)
}

fn token_from_page1_for_replay(value: Option<String>, fixture_replay: bool) -> Option<String> {
    value.filter(|s| !s.is_empty() && (fixture_replay || !is_fixture_redacted_placeholder(s)))
}

fn replay_token<'a>(
    value: Option<&'a str>,
    field: &str,
    artifact: &BootstrapArtifact,
) -> Result<&'a str, HttpError> {
    if artifact_requires_live_replay(artifact) {
        require_live_replay_token(value, field)
    } else {
        value
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HttpError::Build(format!("missing {field} for GraphQL replay")))
    }
}

/// True when harvest must use live session/replay material (not committed fixture doc_id).
pub fn artifact_requires_live_replay(artifact: &BootstrapArtifact) -> bool {
    artifact.doc_id != REDACTED_DOC_ID && !is_fixture_redacted_placeholder(&artifact.doc_id)
}

fn require_live_replay_token<'a>(
    value: Option<&'a str>,
    field: &str,
) -> Result<&'a str, HttpError> {
    match value.filter(|s| !s.is_empty()) {
        Some(s) if is_fixture_redacted_placeholder(s) => Err(HttpError::Build(format!(
            "{field} is a redacted placeholder; sessionBundle must hold live values for replay"
        ))),
        Some(s) => Ok(s),
        None => Err(HttpError::Build(format!(
            "missing {field} for GraphQL replay"
        ))),
    }
}

/// After supplement, ensure live artifacts have non-placeholder replay tokens (exit 4).
pub fn ensure_live_replay_tokens(
    artifact: &BootstrapArtifact,
    state: &GraphqlReplayState,
) -> Result<(), HttpError> {
    if !artifact_requires_live_replay(artifact) {
        return Ok(());
    }
    require_live_replay_token(state.next_cursor.as_deref(), "end_cursor")?;
    require_live_replay_token(state.spin_r.as_deref(), "__spin_r")?;
    require_live_replay_token(state.spin_t.as_deref(), "__spin_t")?;
    Ok(())
}

fn page1_field_mismatch_message(field: &str, expected: &str, actual: &str) -> String {
    if std::env::var_os("SCRAPE_DEBUG_VALIDATION").is_some() {
        format!("page1 {field} mismatch: artifact has {expected:?}, response_page1 has {actual:?}")
    } else {
        format!(
            "page1 {field} mismatch between artifact sessionBundle and response_page1 (set SCRAPE_DEBUG_VALIDATION=1 for token values)"
        )
    }
}

/// Ensure page-1 JSON pagination/spin matches the bootstrap artifact (live artifacts only).
pub fn validate_page1_matches_artifact(
    artifact: &BootstrapArtifact,
    page1_body: &str,
) -> Result<(), HttpError> {
    let expected_cursor = live_or_none(artifact.session_bundle.end_cursor.as_deref());
    let expected_spin_r = live_or_none(artifact.session_bundle.spin_r.as_deref());
    let expected_spin_t = live_or_none(artifact.session_bundle.spin_t.as_deref());
    if expected_cursor.is_none() && expected_spin_r.is_none() && expected_spin_t.is_none() {
        return Ok(());
    }

    let pagination =
        extract_scoped_pagination_from_response(page1_body).map_err(HttpError::Build)?;
    if let Some(expected) = expected_cursor {
        let actual = pagination.end_cursor.as_deref().unwrap_or("");
        if !is_fixture_redacted_placeholder(actual) && actual != expected.as_str() {
            return Err(HttpError::Build(page1_field_mismatch_message(
                "end_cursor",
                &expected,
                actual,
            )));
        }
    }

    let (spin_r, spin_t) =
        extract_spin_tokens_from_response(page1_body, &artifact.spin_field_paths)
            .map_err(HttpError::Build)?;
    if let Some(expected) = expected_spin_r {
        let actual = spin_r.as_deref().unwrap_or("");
        // Live bootstrap may seed spin from the captured POST when page-1 JSON omits extensions.__spin_*.
        if !actual.is_empty()
            && !is_fixture_redacted_placeholder(actual)
            && actual != expected.as_str()
        {
            return Err(HttpError::Build(page1_field_mismatch_message(
                "__spin_r", &expected, actual,
            )));
        }
    }
    if let Some(expected) = expected_spin_t {
        let actual = spin_t.as_deref().unwrap_or("");
        if !actual.is_empty()
            && !is_fixture_redacted_placeholder(actual)
            && actual != expected.as_str()
        {
            return Err(HttpError::Build(page1_field_mismatch_message(
                "__spin_t", &expected, actual,
            )));
        }
    }
    Ok(())
}

/// True when an HTTP 200 body looks like an HTML login/checkpoint interstitial.
pub fn body_looks_like_login_html(body: &str) -> bool {
    let trimmed = body.trim_start();
    if !trimmed.starts_with('<') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("login")
        || lower.contains("checkpoint")
        || lower.contains("not logged")
        || lower.contains("logged out")
}

/// Harvest auth gate: HTML interstitial heuristic, then GraphQL `errors[]` login/checkpoint text.
pub fn classify_harvest_response_auth(body: &str) -> Result<(), HttpError> {
    if body_looks_like_login_html(body) {
        return Err(HttpError::Auth);
    }
    classify_graphql_auth(body)
}

/// Detect login/checkpoint messaging in GraphQL JSON (`errors` array).
pub fn classify_graphql_auth(body: &str) -> Result<(), HttpError> {
    let value = parse_fb_json_value(body).map_err(HttpError::Build)?;
    if value.get("__ar").is_some() || value.get("errorSummary").is_some() {
        return Err(HttpError::Build(
            "Facebook GraphQL request rejected (__ar error payload)".into(),
        ));
    }
    let Some(errors) = value.get("errors").and_then(Value::as_array) else {
        return Ok(());
    };
    for err in errors {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if msg.contains("login")
            || msg.contains("log in")
            || msg.contains("checkpoint")
            || msg.contains("not logged")
            || msg.contains("logged out")
            || msg.contains("authenticate")
        {
            return Err(HttpError::Auth);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::artifact::{artifact_from_fixtures, BootstrapArtifact};
    use crate::bootstrap::graphql_parse::{self, parse_urlencoded_post};
    use std::path::PathBuf;

    fn fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graphql")
    }

    fn operator_artifact() -> BootstrapArtifact {
        let post = std::fs::read_to_string(fixtures().join("request_post.txt")).unwrap();
        let response = std::fs::read_to_string(fixtures().join("response_page1.json")).unwrap();
        let mut artifact = artifact_from_fixtures(
            "https://www.facebook.com/marketplace/103095296397919/search?query=dewalt",
            &post,
            &response,
        )
        .unwrap();
        artifact.doc_id = "12345678901234567".into();
        artifact.session_bundle.fb_dtsg = Some("live-fb-dtsg-token".into());
        artifact.session_bundle.lsd = Some("live-lsd-token".into());
        artifact.session_bundle.end_cursor = Some("CURSOR_PAGE1_LIVE".into());
        artifact.session_bundle.spin_r = Some("SPIN_R_PAGE1".into());
        artifact.session_bundle.spin_t = Some("SPIN_T_PAGE1".into());
        artifact.session_bundle.cookies = [
            ("c_user".into(), "100001".into()),
            ("xs".into(), "session-xs-value".into()),
        ]
        .into_iter()
        .collect();
        artifact
    }

    fn simulated_page2_response() -> String {
        serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [{
                            "node": {
                                "listing": {
                                    "id": "112233445566778",
                                    "marketplace_listing_title": "Item"
                                }
                            }
                        }],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "CURSOR_PAGE2_LIVE"
                        }
                    }
                }
            },
            "extensions": {
                "__spin_r": "SPIN_R_PAGE2",
                "__spin_t": "SPIN_T_PAGE2",
                "__hsi": "HSI_PAGE2",
                "__rev": "REV_PAGE2"
            }
        })
        .to_string()
    }

    #[test]
    fn supplement_from_page1_seeds_redacted_cursor_for_fixture_artifact() {
        let artifact = artifact_from_fixtures(
            "https://www.facebook.com/marketplace/103095296397919/search?query=dewalt",
            &std::fs::read_to_string(fixtures().join("request_post.txt")).unwrap(),
            &std::fs::read_to_string(fixtures().join("response_page1.json")).unwrap(),
        )
        .unwrap();
        let page1 = std::fs::read_to_string(fixtures().join("response_page1.json")).unwrap();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        state.supplement_from_page1_body(&artifact, &page1).unwrap();
        assert_eq!(state.next_cursor.as_deref(), Some("REDACTED_CURSOR_PAGE1"));
    }

    #[test]
    fn supplement_from_page1_does_not_seed_redacted_tokens_for_live_artifact() {
        let artifact = operator_artifact();
        let page1 = std::fs::read_to_string(fixtures().join("response_page1.json")).unwrap();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        state.supplement_from_page1_body(&artifact, &page1).unwrap();
        assert_eq!(state.next_cursor.as_deref(), Some("CURSOR_PAGE1_LIVE"));
        assert_eq!(state.spin_r.as_deref(), Some("SPIN_R_PAGE1"));
        assert_eq!(state.spin_t.as_deref(), Some("SPIN_T_PAGE1"));
    }

    #[test]
    fn supplement_does_not_overwrite_live_spin_r_with_redacted_page1() {
        let mut artifact = operator_artifact();
        artifact.session_bundle.spin_t = None;
        let page1 = std::fs::read_to_string(fixtures().join("response_page1.json")).unwrap();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        assert_eq!(state.spin_r.as_deref(), Some("SPIN_R_PAGE1"));
        state.supplement_from_page1_body(&artifact, &page1).unwrap();
        assert_eq!(state.spin_r.as_deref(), Some("SPIN_R_PAGE1"));
        assert!(state.spin_t.is_none());
    }

    #[test]
    fn ensure_live_replay_tokens_rejects_redacted_cursor_in_state() {
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        state.next_cursor = Some("REDACTED_CURSOR_PAGE1".into());
        let err = ensure_live_replay_tokens(&artifact, &state).unwrap_err();
        assert!(matches!(err, HttpError::Build(ref m) if m.contains("redacted placeholder")));
    }

    #[test]
    fn build_replay_errors_on_redacted_spin_placeholder() {
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        state.spin_r = Some("REDACTED_SPIN_R".into());
        let err = build_graphql_request(&artifact, &state).unwrap_err();
        assert!(matches!(err, HttpError::Build(ref m) if m.contains("redacted placeholder")));
    }

    #[test]
    fn validate_page1_accepts_redacted_response_with_live_artifact() {
        let artifact = operator_artifact();
        let page1 = std::fs::read_to_string(fixtures().join("response_page1.json")).unwrap();
        validate_page1_matches_artifact(&artifact, &page1)
            .expect("redacted page-1 vs live artifact");
    }

    #[test]
    fn page1_field_mismatch_message_omits_tokens_without_debug() {
        // SAFETY: single-threaded test; clears debug flag for deterministic message shape.
        unsafe { std::env::remove_var("SCRAPE_DEBUG_VALIDATION") };
        let msg =
            super::page1_field_mismatch_message("end_cursor", "CURSOR_PAGE1_LIVE", "CURSOR_OTHER");
        assert!(msg.contains("end_cursor mismatch"));
        assert!(!msg.contains("CURSOR_PAGE1_LIVE"));
        assert!(!msg.contains("CURSOR_OTHER"));
    }

    #[test]
    fn validate_page1_rejects_cursor_mismatch() {
        // SAFETY: single-threaded test; clears debug flag so stderr omits token values.
        unsafe { std::env::remove_var("SCRAPE_DEBUG_VALIDATION") };
        let artifact = operator_artifact();
        let page1 = std::fs::read_to_string(fixtures().join("response_page1.json"))
            .unwrap()
            .replace("REDACTED_CURSOR_PAGE1", "CURSOR_MISMATCH_LIVE");
        let err = validate_page1_matches_artifact(&artifact, &page1).unwrap_err();
        assert!(matches!(err, HttpError::Build(ref m) if m.contains("end_cursor mismatch")));
        let msg = err.operator_message();
        assert!(!msg.contains("CURSOR_PAGE1_LIVE"));
        assert!(!msg.contains("CURSOR_MISMATCH_LIVE"));
        assert!(msg.contains("withheld"));
    }

    #[test]
    fn validate_page1_rejects_spin_r_mismatch() {
        let artifact = operator_artifact();
        let page1 = std::fs::read_to_string(fixtures().join("response_page1.json"))
            .unwrap()
            .replace("REDACTED_SPIN_R", "SPIN_R_MISMATCH_LIVE");
        let err = validate_page1_matches_artifact(&artifact, &page1).unwrap_err();
        assert!(matches!(err, HttpError::Build(ref m) if m.contains("__spin_r mismatch")));
    }

    #[test]
    fn validate_page1_rejects_spin_t_mismatch() {
        let artifact = operator_artifact();
        let page1 = std::fs::read_to_string(fixtures().join("response_page1.json"))
            .unwrap()
            .replace("REDACTED_SPIN_T", "SPIN_T_MISMATCH_LIVE");
        let err = validate_page1_matches_artifact(&artifact, &page1).unwrap_err();
        assert!(matches!(err, HttpError::Build(ref m) if m.contains("__spin_t mismatch")));
    }

    #[test]
    fn validate_page1_allows_post_seeded_spin_when_response_omits_spin() {
        let mut artifact = operator_artifact();
        artifact.session_bundle.spin_r = Some("POST_SPIN_R".into());
        artifact.session_bundle.spin_t = Some("POST_SPIN_T".into());
        artifact.session_bundle.end_cursor = Some("C1".into());
        let page1 = r#"{"data":{"marketplace_search":{"feed_units":{"edges":[],"page_info":{"has_next_page":true,"end_cursor":"C1"}}}},"extensions":{"server_metadata":{"request_start_time_ms":1}}}"#;
        validate_page1_matches_artifact(&artifact, page1).expect("POST-only spin");
    }

    #[test]
    fn validate_page1_accepts_matching_live_values() {
        let mut artifact = operator_artifact();
        let page1 = std::fs::read_to_string(fixtures().join("response_page1.json"))
            .unwrap()
            .replace("REDACTED_CURSOR_PAGE1", "CURSOR_PAGE1_LIVE")
            .replace("REDACTED_SPIN_R", "SPIN_R_PAGE1")
            .replace("REDACTED_SPIN_T", "SPIN_T_PAGE1");
        artifact.session_bundle.end_cursor = Some("CURSOR_PAGE1_LIVE".into());
        validate_page1_matches_artifact(&artifact, &page1).expect("live page-1 matches artifact");
    }

    #[test]
    fn build_page2_post_injects_cursor_req_tokens_and_cookie_header() {
        let artifact = operator_artifact();
        let state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        assert_eq!(state.next_req, 2);
        let built = build_graphql_request(&artifact, &state).unwrap();
        assert_eq!(built.cookie_header, "c_user=100001; xs=session-xs-value");
        let fields = parse_urlencoded_post(&built.body);
        assert_eq!(fields.get("__req").map(String::as_str), Some("2"));
        assert_eq!(
            fields.get("doc_id").map(String::as_str),
            Some("12345678901234567")
        );
        assert_eq!(
            fields.get("fb_dtsg").map(String::as_str),
            Some("live-fb-dtsg-token")
        );
        assert_eq!(
            fields.get("lsd").map(String::as_str),
            Some("live-lsd-token")
        );
        assert_eq!(
            fields.get("__spin_r").map(String::as_str),
            Some("SPIN_R_PAGE1")
        );
        assert_eq!(
            fields.get("__spin_t").map(String::as_str),
            Some("SPIN_T_PAGE1")
        );
        let vars: Value = serde_json::from_str(fields.get("variables").unwrap()).unwrap();
        assert_eq!(
            vars.get("cursor").and_then(Value::as_str),
            Some("CURSOR_PAGE1_LIVE")
        );
        assert!(vars.get("query").is_some());
        assert_eq!(
            built.headers.get("x-fb-friendly-name").map(String::as_str),
            Some("MarketplaceSearchQuery")
        );
        assert_eq!(
            built.headers.get("x-fb-lsd").map(String::as_str),
            Some("live-lsd-token")
        );
    }

    #[test]
    fn after_page2_response_page3_uses_new_spin_and_req_3() {
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        state
            .apply_response(&artifact, &simulated_page2_response())
            .unwrap();
        assert_eq!(state.next_req, 3);
        assert_eq!(state.spin_r.as_deref(), Some("SPIN_R_PAGE2"));
        assert_eq!(state.next_cursor.as_deref(), Some("CURSOR_PAGE2_LIVE"));
        let built = build_graphql_request(&artifact, &state).unwrap();
        let fields = parse_urlencoded_post(&built.body);
        assert_eq!(fields.get("__req").map(String::as_str), Some("3"));
        assert_eq!(
            fields.get("__spin_r").map(String::as_str),
            Some("SPIN_R_PAGE2")
        );
        assert_eq!(
            fields.get("__spin_t").map(String::as_str),
            Some("SPIN_T_PAGE2")
        );
        assert_eq!(fields.get("__hsi").map(String::as_str), Some("HSI_PAGE2"));
        let vars: Value = serde_json::from_str(fields.get("variables").unwrap()).unwrap();
        assert_eq!(
            vars.get("cursor").and_then(Value::as_str),
            Some("CURSOR_PAGE2_LIVE")
        );
    }

    #[test]
    fn build_cookie_header_omits_empty_cookie_values() {
        let cookies = [
            ("c_user".into(), "".into()),
            ("xs".into(), "   ".into()),
            ("fr".into(), "valid".into()),
        ]
        .into_iter()
        .collect();
        assert_eq!(build_cookie_header(&cookies), "fr=valid");
        assert!(build_cookie_header(&HashMap::new()).is_empty());
    }

    #[test]
    fn classify_graphql_auth_detects_login_errors() {
        let body = r#"{"errors":[{"message":"Please log in to continue"}]}"#;
        assert!(matches!(classify_graphql_auth(body), Err(HttpError::Auth)));
    }

    #[test]
    fn classify_graphql_auth_ignores_benign_session_substring() {
        let body = r#"{"errors":[{"message":"Invalid session parameter in filter"}]}"#;
        assert!(classify_graphql_auth(body).is_ok());
    }

    #[test]
    fn classify_harvest_response_auth_detects_html_login() {
        let body = "<html><body>Please login to Facebook</body></html>";
        assert!(matches!(
            classify_harvest_response_auth(body),
            Err(HttpError::Auth)
        ));
    }

    #[test]
    fn classify_harvest_response_auth_ignores_benign_html() {
        let body =
            "<html><head><title>Marketplace</title></head><body><div>Loading…</div></body></html>";
        assert!(matches!(
            classify_harvest_response_auth(body),
            Err(HttpError::Json(_) | HttpError::Build(_))
        ));
    }

    #[test]
    fn classify_harvest_response_auth_non_html_still_uses_json_errors() {
        let body = r#"{"errors":[{"message":"checkpoint required"}]}"#;
        assert!(matches!(
            classify_harvest_response_auth(body),
            Err(HttpError::Auth)
        ));
    }

    #[test]
    fn apply_response_empty_is_final_true_resets_session_streak() {
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        let probe = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [],
                        "page_info": { "has_next_page": true, "end_cursor": "CURSOR" }
                    }
                }
            },
            "extensions": { "is_final": false, "__spin_r": "R", "__spin_t": "T" }
        })
        .to_string();
        state.apply_response(&artifact, &probe).unwrap();
        assert_eq!(state.consecutive_empty_non_final, 1);
        let terminal_empty = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [],
                        "page_info": { "has_next_page": false, "end_cursor": "" }
                    }
                }
            },
            "extensions": { "is_final": true }
        })
        .to_string();
        state.apply_response(&artifact, &terminal_empty).unwrap();
        assert_eq!(state.consecutive_empty_non_final, 0);
    }

    #[test]
    fn apply_response_session_expired_after_two_empty_non_final_pages() {
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        let body = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "CURSOR_STALE"
                        }
                    }
                }
            },
            "extensions": {
                "is_final": false,
                "__spin_r": "SPIN_R",
                "__spin_t": "SPIN_T"
            }
        })
        .to_string();
        state.apply_response(&artifact, &body).unwrap();
        assert_eq!(state.consecutive_empty_non_final, 1);
        assert!(matches!(
            state.apply_response(&artifact, &body),
            Err(HttpError::Auth)
        ));
    }

    #[test]
    fn apply_response_keeps_bootstrap_spin_when_page_omits_spin_with_next_page() {
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        let body = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [{
                            "node": {
                                "listing": {
                                    "id": "112233445566778",
                                    "marketplace_listing_title": "Item"
                                }
                            }
                        }],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "CURSOR_PAGE2_LIVE"
                        }
                    }
                }
            },
            "extensions": { "is_final": false, "server_metadata": {} }
        })
        .to_string();
        state.apply_response(&artifact, &body).unwrap();
        assert_eq!(state.spin_r.as_deref(), Some("SPIN_R_PAGE1"));
        assert_eq!(state.spin_t.as_deref(), Some("SPIN_T_PAGE1"));
        assert_eq!(state.next_cursor.as_deref(), Some("CURSOR_PAGE2_LIVE"));
    }

    #[test]
    fn apply_response_terminal_page_allows_missing_spin_and_empty_cursor() {
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        let body = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [{
                            "node": {
                                "listing": {
                                    "id": "112233445566778",
                                    "marketplace_listing_title": "Item"
                                }
                            }
                        }],
                        "page_info": {
                            "has_next_page": false,
                            "end_cursor": ""
                        }
                    }
                }
            },
            "extensions": {}
        })
        .to_string();
        state.apply_response(&artifact, &body).unwrap();
        assert_eq!(state.next_cursor, None);
        assert_eq!(state.spin_r.as_deref(), Some("SPIN_R_PAGE1"));
    }

    #[test]
    fn build_replay_headers_dedupes_case_insensitive_fb_headers() {
        let mut artifact = operator_artifact();
        artifact
            .session_bundle
            .replay_headers
            .insert("x-fb-lsd".into(), "lowercase-lsd".into());
        artifact
            .post_template_redacted
            .headers
            .insert("X-FB-LSD".into(), graphql_parse::REDACTED.into());
        artifact
            .post_template_redacted
            .headers
            .insert("X-FB-Friendly-Name".into(), graphql_parse::REDACTED.into());
        let built = build_graphql_request(
            &artifact,
            &GraphqlReplayState::from_artifact(&artifact).unwrap(),
        )
        .unwrap();
        let lsd_keys: Vec<_> = built
            .headers
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("x-fb-lsd"))
            .collect();
        assert_eq!(lsd_keys.len(), 1);
        assert_eq!(
            built.headers.get("x-fb-lsd").map(String::as_str),
            Some("live-lsd-token")
        );
        let friendly_keys: Vec<_> = built
            .headers
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("x-fb-friendly-name"))
            .collect();
        assert_eq!(friendly_keys.len(), 1);
    }

    #[test]
    fn build_replay_headers_preserves_non_secret_x_fb_headers() {
        let mut artifact = operator_artifact();
        artifact
            .post_template_redacted
            .headers
            .insert("x-fb-app-id".into(), "123456789".into());
        artifact
            .post_template_redacted
            .headers
            .insert("x-fb-lsd".into(), graphql_parse::REDACTED.into());
        let built = build_graphql_request(
            &artifact,
            &GraphqlReplayState::from_artifact(&artifact).unwrap(),
        )
        .unwrap();
        assert_eq!(
            built.headers.get("x-fb-app-id").map(String::as_str),
            Some("123456789")
        );
        assert_eq!(
            built.headers.get("x-fb-lsd").map(String::as_str),
            Some("live-lsd-token")
        );
    }

    #[test]
    fn inject_cursor_sets_count_when_page_size_given() {
        let vars = r#"{"query":"dewalt","cursor":"old","after":"x"}"#;
        let out = inject_cursor_into_variables(vars, "NEXT", Some(48)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["cursor"], "NEXT");
        assert_eq!(v["count"], 48);
        assert!(v.get("after").is_none(), "after must be dropped");
    }

    #[test]
    fn inject_cursor_omits_count_when_page_size_none() {
        let vars = r#"{"query":"dewalt"}"#;
        let out = inject_cursor_into_variables(vars, "NEXT", None).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["cursor"], "NEXT");
        assert!(v.get("count").is_none());
    }

    #[test]
    fn apply_set_cookies_updates_jar_for_next_post() {
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        state.apply_set_cookies(&[SetCookieDirective::Set {
            name: "xs".into(),
            value: "rotated-xs".into(),
        }]);
        let built = build_graphql_request(&artifact, &state).unwrap();
        assert!(built.cookie_header.contains("xs=rotated-xs"));
    }

    #[test]
    fn apply_response_omitted_has_next_page_empty_cursor_allows_missing_spin() {
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        let body = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [{
                            "node": {
                                "listing": {
                                    "id": "112233445566778",
                                    "marketplace_listing_title": "Item"
                                }
                            }
                        }],
                        "page_info": { "end_cursor": "" }
                    }
                }
            },
            "extensions": {}
        })
        .to_string();
        state.apply_response(&artifact, &body).unwrap();
        assert_eq!(state.next_cursor, None);
        assert_eq!(state.spin_r.as_deref(), Some("SPIN_R_PAGE1"));
    }

    #[test]
    fn parse_set_cookie_max_age_zero_removes_from_jar() {
        let directive = parse_set_cookie_header("xs=still-here; Max-Age=0; Path=/").unwrap();
        assert_eq!(directive, SetCookieDirective::Remove { name: "xs".into() });
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        state.apply_set_cookies(&[directive]);
        assert!(!state.cookies.contains_key("xs"));
        assert!(state.cookies.contains_key("c_user"));
    }

    #[test]
    #[ignore = "manual: diff live bootstrap page-2 POST vs scripts/replay_proof_page2.py"]
    fn dump_page2_post_for_operator_bootstrap() {
        let path = std::env::var("BOOTSTRAP_ARTIFACT")
            .unwrap_or_else(|_| "bootstrap-largo-dewalt-2026-06-04T20-27-06-297Z.json".into());
        let artifact: BootstrapArtifact =
            crate::bootstrap::artifact::read_json(std::path::Path::new(&path))
                .expect("bootstrap json");
        let state = GraphqlReplayState::from_artifact(&artifact).expect("state");
        let built = build_graphql_request(&artifact, &state).expect("built");
        let fields = parse_urlencoded_post(&built.body);
        eprintln!("artifact={path}");
        eprintln!("__req={}", fields.get("__req").map(String::as_str).unwrap_or(""));
        eprintln!("__s={}", fields.get("__s").map(String::as_str).unwrap_or(""));
        eprintln!("body_bytes={}", built.body.len());
        eprintln!("cookie_header={}", built.cookie_header);
        for (k, v) in &built.headers {
            eprintln!("header {k}: {v}");
        }
        std::fs::write("/tmp/rust-page2.body", &built.body).expect("write body");
    }

    #[test]
    fn parse_set_cookie_past_expires_removes_from_jar() {
        let directive =
            parse_set_cookie_header("fr=old; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/")
                .unwrap();
        assert_eq!(directive, SetCookieDirective::Remove { name: "fr".into() });
        let mut state = GraphqlReplayState::from_artifact(&operator_artifact()).unwrap();
        state.cookies.insert("fr".into(), "stale".into());
        state.apply_set_cookies(&[directive]);
        assert!(!state.cookies.contains_key("fr"));
    }
}
