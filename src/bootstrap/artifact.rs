//! Bootstrap artifact serde types, disk I/O, and schema validation (PR4).
//!
//! **Validation split:** [`BootstrapArtifact::validate`] is the operator contract (schema shape,
//! replay version, HTTPS Facebook GraphQL POST URL, non-empty paths). [`read_json`] and
//! [`write_json`] call it so live captures with session material pass disk I/O.
//!
//! [`BootstrapArtifact::validate_fixture_safe`] adds redaction invariants for committed fixtures
//! and unit tests only; it is intentionally not invoked from [`read_json`] / [`write_json`].
//!
//! **Secrets:** Operator `bootstrap-*.json` files contain live `sessionBundle` material (cookies,
//! `fbDtsg`, `lsd`, cursors). Treat like credentials; restrict filesystem permissions (see
//! [`write_json`] on Unix).

use crate::bootstrap::capture::{has_nonempty_auth_cookie, is_live_doc_id_shape};
use crate::bootstrap::graphql_parse::{
    self, collect_live_replay_form_fields, collect_live_replay_headers, extract_session_fields,
    is_post_body_secret_key, parse_page1_response,
    parse_post_template, parse_urlencoded_post, redact_post_body,
    variables_json_is_fixture_redacted, ParsedPage1, ParsedPostTemplate, REDACTED_DOC_ID,
    REPLAY_CONTRACT_VERSION,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use thiserror::Error;

pub const BOOTSTRAP_VERSION: u32 = 1;

/// True when the search URL carries Facebook price-filter query params (parallel bucket slice).
pub fn is_price_bucket_search_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("minprice=")
}

#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error("invalid bootstrap artifact: {0}")]
    Invalid(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl ArtifactError {
    /// Exit codes for `--bootstrap` disk read/validate. Live `--bootstrap-only` capture maps
    /// [`ArtifactError::Invalid`] → [`CaptureError::CaptureFailed`] (exit **4**) instead.
    ///
    /// Intentional: corrupt/missing artifact on `--bootstrap` / `--http-only` inspect uses exit **1**
    /// (CLI usage class per DESIGN.md), distinct from harvest failure **4**.
    pub fn exit_code(&self) -> i32 {
        // `--bootstrap` offline inspect: usage/schema class (1), not harvest/capture (4).
        match self {
            ArtifactError::Invalid(_) | ArtifactError::Io(_) | ArtifactError::Json(_) => 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostTemplateRedacted {
    pub method: String,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionBundleFields {
    pub fb_dtsg: Option<String>,
    pub lsd: Option<String>,
    pub cookies: HashMap<String, String>,
    pub end_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spin_r: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spin_t: Option<String>,
    /// Live urlencoded POST fields from capture (e.g. `__dyn`, `__hs`) needed for HTTP replay.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub replay_form_fields: HashMap<String, String>,
    /// `__req` from the bootstrap GraphQL POST (page-1); harvest increments from this seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_req: Option<String>,
    /// `__s` from the bootstrap POST; harvest regenerates colon segments from this seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_s: Option<String>,
    /// Non-secret request headers from capture (`x-asbd-id`, `sec-fetch-*`, etc.).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub replay_headers: HashMap<String, String>,
    /// Full live urlencoded POST body from bootstrap (operator artifact only; not in fixtures).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_post_body: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapArtifact {
    pub bootstrap_version: u32,
    pub replay_contract_version: String,
    pub captured_at: String,
    pub search_url: String,
    pub doc_id: String,
    pub friendly_name: String,
    pub cursor_json_path: String,
    pub spin_field_paths: Vec<String>,
    pub listing_json_paths: Vec<String>,
    pub post_template_redacted: PostTemplateRedacted,
    pub session_bundle: SessionBundleFields,
    pub page1_listing_count: u32,
}

impl BootstrapArtifact {
    pub fn from_capture(
        search_url: &str,
        post: &ParsedPostTemplate,
        page1: &ParsedPage1,
        cookies: &[(String, String)],
    ) -> Self {
        let tokens = extract_session_fields(&post.form_fields, cookies);
        let mut cookie_map = HashMap::new();
        for (k, v) in tokens.cookies {
            cookie_map.insert(k, v);
        }
        Self {
            bootstrap_version: BOOTSTRAP_VERSION,
            replay_contract_version: REPLAY_CONTRACT_VERSION.to_string(),
            captured_at: chrono::Utc::now().to_rfc3339(),
            search_url: search_url.to_string(),
            doc_id: page1.meta.doc_id.clone(),
            friendly_name: page1.meta.friendly_name.clone(),
            cursor_json_path: page1.meta.cursor_json_path.clone(),
            spin_field_paths: page1.meta.spin_field_paths.clone(),
            listing_json_paths: page1.meta.listing_json_paths.clone(),
            post_template_redacted: PostTemplateRedacted {
                method: "POST".into(),
                url: "https://www.facebook.com/api/graphql".into(),
                headers: redact_headers(&post.headers),
                body: redact_post_body(&post.post_body),
            },
            session_bundle: SessionBundleFields {
                fb_dtsg: tokens.fb_dtsg,
                lsd: tokens.lsd,
                cookies: cookie_map,
                end_cursor: page1.end_cursor.clone(),
                spin_r: page1.spin_r.clone(),
                spin_t: page1.spin_t.clone(),
                replay_form_fields: collect_live_replay_form_fields(&post.form_fields),
                bootstrap_req: post.form_fields.get("__req").cloned(),
                bootstrap_s: post.form_fields.get("__s").cloned(),
                replay_headers: collect_live_replay_headers(&post.headers),
                bootstrap_post_body: Some(post.post_body.clone()),
            },
            page1_listing_count: page1.listing_count,
        }
    }

    /// Validates required fields and replay contract alignment (operator artifacts).
    pub fn validate(&self) -> Result<(), ArtifactError> {
        if self.bootstrap_version != BOOTSTRAP_VERSION {
            return Err(ArtifactError::Invalid(format!(
                "bootstrapVersion must be {BOOTSTRAP_VERSION}, got {}",
                self.bootstrap_version
            )));
        }
        if self.replay_contract_version != REPLAY_CONTRACT_VERSION {
            return Err(ArtifactError::Invalid(format!(
                "replayContractVersion must be {REPLAY_CONTRACT_VERSION}, got {}",
                self.replay_contract_version
            )));
        }
        if self.search_url.trim().is_empty() {
            return Err(ArtifactError::Invalid("searchUrl must be non-empty".into()));
        }
        if self.doc_id.trim().is_empty() {
            return Err(ArtifactError::Invalid("docId must be non-empty".into()));
        }
        if self.friendly_name.trim().is_empty() {
            return Err(ArtifactError::Invalid(
                "friendlyName must be non-empty".into(),
            ));
        }
        if self.cursor_json_path.trim().is_empty() {
            return Err(ArtifactError::Invalid(
                "cursorJsonPath must be non-empty".into(),
            ));
        }
        if self.page1_listing_count == 0 && !is_price_bucket_search_url(&self.search_url) {
            return Err(ArtifactError::Invalid(
                "page1ListingCount must be greater than 0".into(),
            ));
        }
        let method = self.post_template_redacted.method.to_ascii_uppercase();
        if method != "POST" {
            return Err(ArtifactError::Invalid(format!(
                "postTemplateRedacted.method must be POST, got {}",
                self.post_template_redacted.method
            )));
        }
        validate_post_url(&self.post_template_redacted.url)?;
        if self.post_template_redacted.headers.is_empty() {
            return Err(ArtifactError::Invalid(
                "postTemplateRedacted.headers must be non-empty".into(),
            ));
        }
        if !self
            .post_template_redacted
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-type"))
        {
            return Err(ArtifactError::Invalid(
                "postTemplateRedacted.headers must include content-type".into(),
            ));
        }
        validate_non_empty_path_list(&self.spin_field_paths, "spinFieldPaths")?;
        validate_non_empty_path_list(&self.listing_json_paths, "listingJsonPaths")?;
        if self.post_template_redacted.body.trim().is_empty() {
            return Err(ArtifactError::Invalid(
                "postTemplateRedacted.body must be non-empty".into(),
            ));
        }
        chrono::DateTime::parse_from_rfc3339(&self.captured_at)
            .map_err(|_| ArtifactError::Invalid("capturedAt must be valid RFC3339".into()))?;
        validate_operator_session_bundle(&self.session_bundle, &self.doc_id)?;
        Ok(())
    }

    /// Redaction and fixture-safety checks for committed fixtures and tests (not operator runs).
    pub fn validate_fixture_safe(&self) -> Result<(), ArtifactError> {
        if is_live_doc_id_shape(&self.doc_id) {
            return Err(ArtifactError::Invalid(
                "fixture docId must not be a live numeric doc_id".into(),
            ));
        }
        if self.doc_id != REDACTED_DOC_ID {
            return Err(ArtifactError::Invalid(
                "fixture docId must be REDACTED_DOC_ID".into(),
            ));
        }
        if !self.session_bundle.cookies.is_empty() {
            return Err(ArtifactError::Invalid(
                "fixture sessionBundle.cookies must be empty".into(),
            ));
        }
        for (label, value) in [
            ("fbDtsg", self.session_bundle.fb_dtsg.as_deref()),
            ("lsd", self.session_bundle.lsd.as_deref()),
            ("endCursor", self.session_bundle.end_cursor.as_deref()),
            ("spinR", self.session_bundle.spin_r.as_deref()),
            ("spinT", self.session_bundle.spin_t.as_deref()),
        ] {
            if let Some(v) = value {
                if !is_fixture_redacted_token(v) {
                    return Err(ArtifactError::Invalid(format!(
                        "fixture sessionBundle.{label} must be a REDACTED placeholder"
                    )));
                }
            }
        }
        for (key, value) in &self.post_template_redacted.headers {
            if is_fixture_sensitive_header_key(key) && value != graphql_parse::REDACTED {
                return Err(ArtifactError::Invalid(format!(
                    "fixture postTemplateRedacted.headers.{key} must be REDACTED"
                )));
            }
        }
        let body_fields = parse_urlencoded_post(&self.post_template_redacted.body);
        let mut sorted_fields: Vec<_> = body_fields.iter().collect();
        sorted_fields.sort_by(|a, b| a.0.cmp(b.0));
        for (key, value) in sorted_fields {
            if is_post_body_secret_key(key) && !is_redacted_body_value(key, value) {
                return Err(ArtifactError::Invalid(format!(
                    "fixture postTemplateRedacted.body field {key} must be redacted"
                )));
            }
        }
        if let Some(variables) = body_fields.get("variables") {
            if !variables_json_is_fixture_redacted(variables) {
                return Err(ArtifactError::Invalid(
                    "fixture postTemplateRedacted.body variables must have redacted cursor/token fields"
                        .into(),
                ));
            }
        }
        Ok(())
    }
}

fn validate_operator_session_bundle(
    sb: &SessionBundleFields,
    doc_id: &str,
) -> Result<(), ArtifactError> {
    if sb.fb_dtsg.as_ref().is_none_or(|v| v.trim().is_empty()) {
        return Err(ArtifactError::Invalid(
            "sessionBundle.fbDtsg must be present".into(),
        ));
    }
    if sb.lsd.as_ref().is_none_or(|v| v.trim().is_empty()) {
        return Err(ArtifactError::Invalid(
            "sessionBundle.lsd must be present".into(),
        ));
    }
    let has_auth_cookie =
        has_nonempty_auth_cookie(sb.cookies.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let is_fixture_like = sb.cookies.is_empty()
        && (doc_id == REDACTED_DOC_ID || !is_live_doc_id_shape(doc_id))
        && sb
            .fb_dtsg
            .as_deref()
            .is_some_and(graphql_parse::is_fixture_redacted_placeholder)
        && sb
            .lsd
            .as_deref()
            .is_some_and(graphql_parse::is_fixture_redacted_placeholder);
    if !has_auth_cookie && !is_fixture_like {
        return Err(ArtifactError::Invalid(
            "sessionBundle.cookies must include non-empty c_user or xs".into(),
        ));
    }
    Ok(())
}

fn validate_non_empty_path_list(paths: &[String], name: &str) -> Result<(), ArtifactError> {
    if paths.is_empty() {
        return Err(ArtifactError::Invalid(format!("{name} must be non-empty")));
    }
    for (i, path) in paths.iter().enumerate() {
        if path.trim().is_empty() {
            return Err(ArtifactError::Invalid(format!(
                "{name} entry {i} must be non-empty"
            )));
        }
    }
    Ok(())
}

fn validate_post_url(raw: &str) -> Result<(), ArtifactError> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(ArtifactError::Invalid(
            "postTemplateRedacted.url must be non-empty".into(),
        ));
    }
    let parsed = url::Url::parse(url).map_err(|_| {
        ArtifactError::Invalid("postTemplateRedacted.url must be a valid URL".into())
    })?;
    if parsed.scheme() != "https" {
        return Err(ArtifactError::Invalid(
            "postTemplateRedacted.url must use https".into(),
        ));
    }
    let host = parsed.host_str().unwrap_or("");
    if !is_allowed_facebook_graphql_host(host) {
        return Err(ArtifactError::Invalid(
            "postTemplateRedacted.url host must be facebook.com or a *.facebook.com subdomain"
                .into(),
        ));
    }
    if !parsed.path().contains("/api/graphql") {
        return Err(ArtifactError::Invalid(
            "postTemplateRedacted.url path must contain /api/graphql".into(),
        ));
    }
    Ok(())
}

fn is_allowed_facebook_graphql_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "facebook.com" || host.ends_with(".facebook.com")
}

/// Headers redacted in operator artifacts (true secrets only).
fn header_redact_for_artifact(key: &str) -> bool {
    let kl = key.to_ascii_lowercase();
    kl == "cookie" || kl == "x-fb-lsd" || kl == "authorization"
}

/// Headers that must be REDACTED placeholders in committed fixtures (same as artifact redaction).
fn is_fixture_sensitive_header_key(key: &str) -> bool {
    header_redact_for_artifact(key)
}

fn is_fixture_redacted_token(value: &str) -> bool {
    graphql_parse::is_fixture_redacted_placeholder(value)
}

fn is_redacted_body_value(key: &str, value: &str) -> bool {
    if key.eq_ignore_ascii_case("doc_id") {
        value == REDACTED_DOC_ID
    } else {
        value == graphql_parse::REDACTED
    }
}

fn redact_headers(headers: &HashMap<String, String>) -> HashMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| {
            let redacted = header_redact_for_artifact(k);
            let value = if redacted {
                graphql_parse::REDACTED.into()
            } else {
                v.clone()
            };
            (k.clone(), value)
        })
        .collect()
}

/// Write operator secret material with owner-only permissions on Unix (`0o600`).
pub fn write_secret_file(path: &Path, contents: impl AsRef<[u8]>) -> Result<(), ArtifactError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, contents.as_ref())?;
    restrict_secret_file_permissions(path)?;
    Ok(())
}

#[cfg(unix)]
fn restrict_secret_file_permissions(path: &Path) -> Result<(), ArtifactError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_secret_file_permissions(_path: &Path) -> Result<(), ArtifactError> {
    Ok(())
}

pub fn write_json(path: &Path, artifact: &BootstrapArtifact) -> Result<(), ArtifactError> {
    artifact.validate()?;
    let mut json = serde_json::to_string_pretty(artifact)?;
    json.push('\n');
    write_secret_file(path, json.as_bytes())
}

pub fn read_json(path: &Path) -> Result<BootstrapArtifact, ArtifactError> {
    let raw = std::fs::read_to_string(path)?;
    let artifact: BootstrapArtifact = serde_json::from_str(&raw)?;
    artifact.validate()?;
    Ok(artifact)
}

/// Build artifact from committed GraphQL fixtures (unit tests / offline validation).
pub fn artifact_from_fixtures(
    search_url: &str,
    post_body: &str,
    response_body: &str,
) -> Result<BootstrapArtifact, ArtifactError> {
    let post = parse_post_template(post_body, fixture_graphql_headers())
        .map_err(ArtifactError::Invalid)?;
    let page1 = parse_page1_response(response_body, &post.doc_id, &post.friendly_name)
        .map_err(ArtifactError::Invalid)?;
    Ok(BootstrapArtifact::from_capture(
        search_url,
        &post,
        &page1,
        &[],
    ))
}

fn fixture_graphql_headers() -> HashMap<String, String> {
    let mut h = HashMap::new();
    h.insert("x-fb-friendly-name".into(), "MarketplaceSearchQuery".into());
    h.insert(
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    );
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io;
    use std::path::PathBuf;

    const EXPECTED_SPIN_FIELD_PATHS: &[&str] = &["extensions.__spin_r", "extensions.__spin_t"];
    const EXPECTED_CURSOR_JSON_PATH: &str = "/data/marketplace_search/feed_units/page_info";
    const EXPECTED_LISTING_JSON_PATHS: &[&str] = &["data.marketplace_search.feed_units.edges"];

    fn fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graphql")
    }

    fn committed_fixture_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/bootstrap_artifact_fixture.json")
    }

    fn fixture_search_url() -> &'static str {
        "https://www.facebook.com/marketplace/103095296397919/search?query=dewalt"
    }

    fn fixture_artifact() -> BootstrapArtifact {
        let post = std::fs::read_to_string(fixtures().join("request_post.txt")).unwrap();
        let response = std::fs::read_to_string(fixtures().join("response_page1.json")).unwrap();
        artifact_from_fixtures(fixture_search_url(), &post, &response).unwrap()
    }

    fn invalid_message(err: ArtifactError) -> String {
        match err {
            ArtifactError::Invalid(msg) => msg,
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    fn assert_redacted_fixture_shape(artifact: &BootstrapArtifact) {
        artifact.validate_fixture_safe().unwrap();
        assert_eq!(artifact.doc_id, REDACTED_DOC_ID);
        assert!(!is_live_doc_id_shape(&artifact.doc_id));
        assert_eq!(
            artifact.spin_field_paths,
            EXPECTED_SPIN_FIELD_PATHS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            artifact.listing_json_paths,
            EXPECTED_LISTING_JSON_PATHS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(artifact.cursor_json_path, EXPECTED_CURSOR_JSON_PATH);
        assert_eq!(artifact.session_bundle.fb_dtsg.as_deref(), Some("REDACTED"));
        assert_eq!(artifact.session_bundle.lsd.as_deref(), Some("REDACTED"));
        assert_eq!(
            artifact.session_bundle.end_cursor.as_deref(),
            Some("REDACTED_CURSOR_PAGE1")
        );
        assert_eq!(
            artifact.session_bundle.spin_r.as_deref(),
            Some("REDACTED_SPIN_R")
        );
        assert_eq!(
            artifact.session_bundle.spin_t.as_deref(),
            Some("REDACTED_SPIN_T")
        );
        assert!(artifact.session_bundle.cookies.is_empty());
        let friendly_header = artifact
            .post_template_redacted
            .headers
            .get("x-fb-friendly-name")
            .map(String::as_str);
        assert!(
            friendly_header == Some(graphql_parse::REDACTED)
                || friendly_header == Some(artifact.friendly_name.as_str()),
            "x-fb-friendly-name must be REDACTED or match friendlyName"
        );
        let fields = redacted_body_fields(&artifact.post_template_redacted.body);
        assert_eq!(
            fields.get("doc_id").map(String::as_str),
            Some(REDACTED_DOC_ID)
        );
        assert_eq!(
            fields.get("fb_dtsg").map(String::as_str),
            Some(graphql_parse::REDACTED)
        );
        assert_eq!(
            fields.get("lsd").map(String::as_str),
            Some(graphql_parse::REDACTED)
        );
        assert_eq!(
            fields.get("__spin_r").map(String::as_str),
            Some(graphql_parse::REDACTED)
        );
    }

    fn redacted_body_fields(body: &str) -> BTreeMap<String, String> {
        parse_urlencoded_post(body).into_iter().collect()
    }

    fn assert_headers_semantically_eq(
        a: &HashMap<String, String>,
        b: &HashMap<String, String>,
        friendly_name: &str,
    ) {
        for (key, av) in a {
            let bv = b
                .get(key)
                .unwrap_or_else(|| panic!("missing header {key} in b"));
            if key.eq_ignore_ascii_case("x-fb-friendly-name") {
                let norm = |v: &str| {
                    if v == graphql_parse::REDACTED {
                        friendly_name.to_string()
                    } else {
                        v.to_string()
                    }
                };
                assert_eq!(norm(av), norm(bv), "header {key}");
            } else {
                assert_eq!(av, bv, "header {key}");
            }
        }
        assert_eq!(a.len(), b.len());
    }

    fn assert_semantic_eq_ignore_captured_at(a: &BootstrapArtifact, b: &BootstrapArtifact) {
        assert_eq!(a.bootstrap_version, b.bootstrap_version);
        assert_eq!(a.replay_contract_version, b.replay_contract_version);
        assert_eq!(a.search_url, b.search_url);
        assert_eq!(a.doc_id, b.doc_id);
        assert_eq!(a.friendly_name, b.friendly_name);
        assert_eq!(a.cursor_json_path, b.cursor_json_path);
        assert_eq!(a.spin_field_paths, b.spin_field_paths);
        assert_eq!(a.listing_json_paths, b.listing_json_paths);
        assert_eq!(
            a.post_template_redacted.method,
            b.post_template_redacted.method
        );
        assert_eq!(a.post_template_redacted.url, b.post_template_redacted.url);
        assert_headers_semantically_eq(
            &a.post_template_redacted.headers,
            &b.post_template_redacted.headers,
            &a.friendly_name,
        );
        assert_eq!(
            redacted_body_fields(&a.post_template_redacted.body),
            redacted_body_fields(&b.post_template_redacted.body),
        );
        assert_eq!(a.session_bundle.fb_dtsg, b.session_bundle.fb_dtsg);
        assert_eq!(a.session_bundle.lsd, b.session_bundle.lsd);
        assert_eq!(a.session_bundle.cookies, b.session_bundle.cookies);
        assert_eq!(a.session_bundle.end_cursor, b.session_bundle.end_cursor);
        assert_eq!(a.session_bundle.spin_r, b.session_bundle.spin_r);
        assert_eq!(a.session_bundle.spin_t, b.session_bundle.spin_t);
        assert_eq!(a.page1_listing_count, b.page1_listing_count);
    }

    #[test]
    fn write_disk_round_trip_from_fixtures() {
        let original = fixture_artifact();
        assert_redacted_fixture_shape(&original);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap.json");
        write_json(&path, &original).unwrap();
        let loaded = read_json(&path).unwrap();
        assert_semantic_eq_ignore_captured_at(&loaded, &original);
        assert_redacted_fixture_shape(&loaded);
    }

    #[test]
    fn committed_bootstrap_fixture_loads_and_validates() {
        let raw = std::fs::read(committed_fixture_path()).unwrap();
        assert!(
            raw.ends_with(b"\n"),
            "committed fixture must end with trailing newline"
        );
        let from_disk = read_json(&committed_fixture_path()).unwrap();
        let generated = fixture_artifact();
        assert_redacted_fixture_shape(&from_disk);
        assert_semantic_eq_ignore_captured_at(&from_disk, &generated);
    }

    #[test]
    fn read_json_missing_file_errors() {
        let err = read_json(Path::new("/nonexistent/bootstrap_artifact.json")).unwrap_err();
        assert!(matches!(err, ArtifactError::Io(_)));
    }

    #[test]
    fn read_json_malformed_json_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap.json");
        std::fs::write(&path, "{not json").unwrap();
        let err = read_json(&path).unwrap_err();
        assert!(matches!(err, ArtifactError::Json(_)));
    }

    #[test]
    fn read_json_valid_json_failing_validate_errors() {
        let mut artifact = fixture_artifact();
        artifact.bootstrap_version = 0;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap.json");
        let json = serde_json::to_string_pretty(&artifact).unwrap();
        std::fs::write(&path, json).unwrap();
        let err = read_json(&path).unwrap_err();
        assert!(matches!(err, ArtifactError::Invalid(_)));
        assert_eq!(invalid_message(err), "bootstrapVersion must be 1, got 0");
    }

    #[test]
    fn write_json_appends_trailing_newline() {
        let artifact = fixture_artifact();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap.json");
        write_json(&path, &artifact).unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert!(raw.ends_with(b"\n"));
    }

    #[test]
    fn artifact_error_exit_codes() {
        assert_eq!(ArtifactError::Invalid("x".into()).exit_code(), 1);
        assert_eq!(
            ArtifactError::Io(io::Error::new(io::ErrorKind::NotFound, "missing")).exit_code(),
            1
        );
        assert_eq!(
            ArtifactError::Json(serde_json::from_str::<()>("x").unwrap_err()).exit_code(),
            1
        );
    }

    #[test]
    fn validate_rejects_invalid_artifacts() {
        struct Case {
            name: &'static str,
            mutate: fn(&mut BootstrapArtifact),
            expect: fn(&BootstrapArtifact) -> String,
        }

        let cases = [
            Case {
                name: "wrong bootstrapVersion",
                mutate: |a| a.bootstrap_version = 2,
                expect: |_| "bootstrapVersion must be 1, got 2".into(),
            },
            Case {
                name: "wrong replayContractVersion",
                mutate: |a| a.replay_contract_version = "wrong-contract".into(),
                expect: |_| {
                    format!(
                        "replayContractVersion must be {REPLAY_CONTRACT_VERSION}, got wrong-contract"
                    )
                },
            },
            Case {
                name: "empty searchUrl",
                mutate: |a| a.search_url = "   ".into(),
                expect: |_| "searchUrl must be non-empty".into(),
            },
            Case {
                name: "empty docId",
                mutate: |a| a.doc_id.clear(),
                expect: |_| "docId must be non-empty".into(),
            },
            Case {
                name: "whitespace-only friendlyName",
                mutate: |a| a.friendly_name = "  \t".into(),
                expect: |_| "friendlyName must be non-empty".into(),
            },
            Case {
                name: "empty cursorJsonPath",
                mutate: |a| a.cursor_json_path.clear(),
                expect: |_| "cursorJsonPath must be non-empty".into(),
            },
            Case {
                name: "zero page1ListingCount",
                mutate: |a| a.page1_listing_count = 0,
                expect: |_| "page1ListingCount must be greater than 0".into(),
            },
            Case {
                name: "bad POST method GET",
                mutate: |a| a.post_template_redacted.method = "GET".into(),
                expect: |_| "postTemplateRedacted.method must be POST, got GET".into(),
            },
            Case {
                name: "bad POST method PUT",
                mutate: |a| a.post_template_redacted.method = "PUT".into(),
                expect: |_| "postTemplateRedacted.method must be POST, got PUT".into(),
            },
            Case {
                name: "empty post url",
                mutate: |a| a.post_template_redacted.url = "  ".into(),
                expect: |_| "postTemplateRedacted.url must be non-empty".into(),
            },
            Case {
                name: "bad graphql url host",
                mutate: |a| a.post_template_redacted.url = "https://example.com/api/graphql".into(),
                expect: |_| {
                    "postTemplateRedacted.url host must be facebook.com or a *.facebook.com subdomain".into()
                },
            },
            Case {
                name: "evilfacebook host suffix",
                mutate: |a| {
                    a.post_template_redacted.url = "https://evilfacebook.com/api/graphql".into();
                },
                expect: |_| {
                    "postTemplateRedacted.url host must be facebook.com or a *.facebook.com subdomain".into()
                },
            },
            Case {
                name: "facebook host with evil suffix",
                mutate: |a| {
                    a.post_template_redacted.url =
                        "https://www.facebook.com.evil.example/api/graphql".into();
                },
                expect: |_| {
                    "postTemplateRedacted.url host must be facebook.com or a *.facebook.com subdomain".into()
                },
            },
            Case {
                name: "non-https graphql url",
                mutate: |a| {
                    a.post_template_redacted.url = "http://www.facebook.com/api/graphql".into();
                },
                expect: |_| "postTemplateRedacted.url must use https".into(),
            },
            Case {
                name: "url without api graphql path",
                mutate: |a| {
                    a.post_template_redacted.url =
                        "https://www.facebook.com/marketplace/search".into();
                },
                expect: |_| "postTemplateRedacted.url path must contain /api/graphql".into(),
            },
            Case {
                name: "graphql path without api prefix",
                mutate: |a| {
                    a.post_template_redacted.url = "https://www.facebook.com/graphql".into();
                },
                expect: |_| "postTemplateRedacted.url path must contain /api/graphql".into(),
            },
            Case {
                name: "graphql only in query not path",
                mutate: |a| {
                    a.post_template_redacted.url =
                        "https://www.facebook.com/marketplace/search?graphql=1".into();
                },
                expect: |_| "postTemplateRedacted.url path must contain /api/graphql".into(),
            },
            Case {
                name: "empty headers",
                mutate: |a| a.post_template_redacted.headers.clear(),
                expect: |_| "postTemplateRedacted.headers must be non-empty".into(),
            },
            Case {
                name: "missing content-type header",
                mutate: |a| {
                    a.post_template_redacted.headers.remove("content-type");
                },
                expect: |_| "postTemplateRedacted.headers must include content-type".into(),
            },
            Case {
                name: "empty spinFieldPaths",
                mutate: |a| a.spin_field_paths.clear(),
                expect: |_| "spinFieldPaths must be non-empty".into(),
            },
            Case {
                name: "whitespace spinFieldPaths entry",
                mutate: |a| a.spin_field_paths = vec!["".into()],
                expect: |_| "spinFieldPaths entry 0 must be non-empty".into(),
            },
            Case {
                name: "empty listingJsonPaths",
                mutate: |a| a.listing_json_paths.clear(),
                expect: |_| "listingJsonPaths must be non-empty".into(),
            },
            Case {
                name: "whitespace listingJsonPaths entry",
                mutate: |a| a.listing_json_paths = vec!["  ".into()],
                expect: |_| "listingJsonPaths entry 0 must be non-empty".into(),
            },
            Case {
                name: "empty post body",
                mutate: |a| a.post_template_redacted.body.clear(),
                expect: |_| "postTemplateRedacted.body must be non-empty".into(),
            },
            Case {
                name: "invalid capturedAt",
                mutate: |a| a.captured_at = "not-a-timestamp".into(),
                expect: |_| "capturedAt must be valid RFC3339".into(),
            },
            Case {
                name: "missing fbDtsg",
                mutate: |a| a.session_bundle.fb_dtsg = None,
                expect: |_| "sessionBundle.fbDtsg must be present".into(),
            },
            Case {
                name: "missing lsd",
                mutate: |a| a.session_bundle.lsd = None,
                expect: |_| "sessionBundle.lsd must be present".into(),
            },
            Case {
                name: "missing auth cookies on operator artifact",
                mutate: |a| {
                    a.session_bundle.fb_dtsg = Some("live-dtsg".into());
                    a.session_bundle.lsd = Some("live-lsd".into());
                    a.doc_id = "123456789012345".into();
                    a.session_bundle.cookies.clear();
                },
                expect: |_| "sessionBundle.cookies must include non-empty c_user or xs".into(),
            },
            Case {
                name: "empty c_user value on operator artifact",
                mutate: |a| {
                    a.session_bundle.fb_dtsg = Some("live-dtsg".into());
                    a.session_bundle.lsd = Some("live-lsd".into());
                    a.doc_id = "123456789012345".into();
                    a.session_bundle
                        .cookies
                        .insert("c_user".into(), "  ".into());
                },
                expect: |_| "sessionBundle.cookies must include non-empty c_user or xs".into(),
            },
        ];

        for case in cases {
            let mut artifact = fixture_artifact();
            (case.mutate)(&mut artifact);
            let expected = (case.expect)(&artifact);
            let err = artifact.validate().unwrap_err();
            assert_eq!(invalid_message(err), expected, "case: {}", case.name);
        }
    }

    #[test]
    fn validate_fixture_safe_rejects_live_secrets() {
        let mut artifact = fixture_artifact();
        artifact.doc_id = "123456789012345".into();
        assert_eq!(
            invalid_message(artifact.validate().unwrap_err()),
            "sessionBundle.cookies must include non-empty c_user or xs"
        );
        assert_eq!(
            invalid_message(artifact.validate_fixture_safe().unwrap_err()),
            "fixture docId must not be a live numeric doc_id"
        );

        let mut artifact = fixture_artifact();
        artifact
            .session_bundle
            .cookies
            .insert("c_user".into(), "1".into());
        assert_eq!(
            invalid_message(artifact.validate_fixture_safe().unwrap_err()),
            "fixture sessionBundle.cookies must be empty"
        );

        let mut artifact = fixture_artifact();
        artifact.post_template_redacted.body = "doc_id=123456789012345&fb_dtsg=live".into();
        assert_eq!(
            invalid_message(artifact.validate_fixture_safe().unwrap_err()),
            "fixture postTemplateRedacted.body field doc_id must be redacted"
        );

        let mut artifact = fixture_artifact();
        artifact.post_template_redacted.body = artifact
            .post_template_redacted
            .body
            .replace("__hs=REDACTED", "__hs=live-hs-token");
        assert_eq!(
            invalid_message(artifact.validate_fixture_safe().unwrap_err()),
            "fixture postTemplateRedacted.body field __hs must be redacted"
        );

        let mut artifact = fixture_artifact();
        let live_cursor_vars = r#"{"buyLocation":{"latitude":0.0,"longitude":0.0},"commerce_search":true,"query":"dewalt","cursor":"live-page-cursor"}"#;
        let encoded = urlencoding_encode_fixture(live_cursor_vars);
        artifact.post_template_redacted.body = artifact
            .post_template_redacted
            .body
            .replace(
                "variables=%7B%22buyLocation%22%3A%7B%22latitude%22%3A0.0%2C%22longitude%22%3A0.0%7D%2C%22commerce_search%22%3Atrue%2C%22query%22%3A%22dewalt%22%7D",
                &format!("variables={encoded}"),
            );
        assert_eq!(
            invalid_message(artifact.validate_fixture_safe().unwrap_err()),
            "fixture postTemplateRedacted.body variables must have redacted cursor/token fields"
        );
    }

    fn urlencoding_encode_fixture(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    }

    #[test]
    fn write_json_rejects_invalid_artifact_before_write() {
        let mut artifact = fixture_artifact();
        artifact.friendly_name.clear();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap.json");
        let err = write_json(&path, &artifact).unwrap_err();
        assert_eq!(invalid_message(err), "friendlyName must be non-empty");
        assert!(!path.exists());
    }

    #[test]
    fn fixture_artifact_passes_validate_and_fixture_safe() {
        let artifact = fixture_artifact();
        artifact.validate().unwrap();
        artifact.validate_fixture_safe().unwrap();
    }

    #[test]
    fn zero_page1_listing_count_allowed_for_price_bucket_search_url() {
        let mut artifact = fixture_artifact();
        artifact.search_url =
            "https://www.facebook.com/marketplace/largo/search?query=dewalt&minPrice=0&maxPrice=100"
                .into();
        artifact.page1_listing_count = 0;
        artifact.validate().unwrap();
    }

    #[test]
    fn is_price_bucket_search_url_detects_min_price_param() {
        assert!(is_price_bucket_search_url(
            "https://www.facebook.com/marketplace/x/search?minPrice=100"
        ));
        assert!(!is_price_bucket_search_url(
            "https://www.facebook.com/marketplace/x/search?query=dewalt"
        ));
    }

    #[test]
    fn redact_headers_preserves_non_secret_x_fb_headers() {
        let mut headers = HashMap::new();
        headers.insert("x-fb-app-id".into(), "123456789".into());
        headers.insert("x-fb-lsd".into(), "secret-lsd".into());
        headers.insert("cookie".into(), "c_user=1".into());
        let redacted = super::redact_headers(&headers);
        assert_eq!(
            redacted.get("x-fb-app-id").map(String::as_str),
            Some("123456789")
        );
        assert_eq!(
            redacted.get("x-fb-lsd").map(String::as_str),
            Some(graphql_parse::REDACTED)
        );
        assert_eq!(
            redacted.get("cookie").map(String::as_str),
            Some(graphql_parse::REDACTED)
        );
    }

    #[test]
    fn from_capture_output_passes_validate_fixture_safe() {
        let artifact = fixture_artifact();
        artifact.validate().unwrap();
        artifact.validate_fixture_safe().unwrap();
        let fields = redacted_body_fields(&artifact.post_template_redacted.body);
        assert_eq!(fields.get("__user").map(String::as_str), Some("REDACTED"));
        assert_eq!(fields.get("__a").map(String::as_str), Some("REDACTED"));
        assert_eq!(fields.get("__req").map(String::as_str), Some("REDACTED"));
    }

    #[test]
    fn artifact_from_fixtures_invalid_post_errors() {
        let err = artifact_from_fixtures(fixture_search_url(), "not-urlencoded", "").unwrap_err();
        assert!(matches!(err, ArtifactError::Invalid(_)));
    }

    #[test]
    fn artifact_from_fixtures_invalid_response_errors() {
        let post = std::fs::read_to_string(fixtures().join("request_post.txt")).unwrap();
        let err = artifact_from_fixtures(fixture_search_url(), &post, "{}").unwrap_err();
        assert!(matches!(err, ArtifactError::Invalid(_)));
    }

    #[test]
    #[ignore = "run once: UPDATE_FIXTURES=1 cargo test write_committed_bootstrap_fixture -- --ignored"]
    fn write_committed_bootstrap_fixture() {
        if std::env::var("UPDATE_FIXTURES").ok().as_deref() != Some("1") {
            panic!(
                "set UPDATE_FIXTURES=1 to refresh tests/fixtures/bootstrap_artifact_fixture.json"
            );
        }
        let artifact = fixture_artifact();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/bootstrap_artifact_fixture.json");
        write_json(&path, &artifact).unwrap();
    }
}
