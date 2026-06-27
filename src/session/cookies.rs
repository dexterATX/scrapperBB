//! Cookie file parsing — parity with reference `lp.js:10–27` (`loadCookies`).

use chromiumoxide::cdp::browser_protocol::network::{CookieParam, CookieSameSite, TimeSinceEpoch};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

pub const FB_COOKIE_DOMAIN: &str = ".facebook.com";
pub const FB_COOKIE_PATH: &str = "/";

#[derive(Debug, Error)]
pub enum CookieError {
    #[error("failed to read cookies file: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid cookies JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cookies JSON must be an object map or an array")]
    InvalidShape,
    #[error("cookie entry missing name or value")]
    MissingField,
}

/// Parse `cookies.json` body (map or puppeteer-shaped array).
pub fn parse_cookies_json(raw: &str) -> Result<Vec<CookieParam>, CookieError> {
    let value: serde_json::Value = serde_json::from_str(raw)?;
    match value {
        serde_json::Value::Array(items) => parse_cookie_array(items),
        serde_json::Value::Object(map) => parse_cookie_map(map),
        _ => Err(CookieError::InvalidShape),
    }
}

/// Load cookies from disk (`COOKIES_PATH` / `cookies.json`).
pub fn load_cookies(path: impl AsRef<Path>) -> Result<Vec<CookieParam>, CookieError> {
    let raw = fs::read_to_string(path)?;
    parse_cookies_json(&raw)
}

/// Persist a refreshed name→value cookie jar back to `cookies.json`.
///
/// Facebook rotates session cookies (notably `xs`) via `Set-Cookie` during a run; this writes
/// those fresh values back so the next bootstrap does not start from a stale export. Existing
/// entries keep their metadata (domain, expiry, flags) and only have `value` refreshed; names not
/// already in the file are appended with Facebook defaults. The write is atomic (tmp + rename) and
/// owner-only (`0o600`) on Unix. A missing file is created from an empty array.
pub fn save_cookies_json(path: &Path, jar: &HashMap<String, String>) -> Result<(), CookieError> {
    let existing = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => "[]".to_string(),
        Err(e) => return Err(CookieError::Io(e)),
    };
    let merged = merge_cookie_jar_into_json(&existing, jar)?;
    write_cookies_atomic(path, merged.as_bytes())
}

/// Merge a name→value jar into existing `cookies.json` text (array or map shape).
///
/// Returns the new file contents (pretty JSON, trailing newline). Only cookie `value`s are
/// refreshed for known names; unknown names are appended (sorted for deterministic output).
pub fn merge_cookie_jar_into_json(
    existing: &str,
    jar: &HashMap<String, String>,
) -> Result<String, CookieError> {
    let mut value: serde_json::Value = serde_json::from_str(existing)?;
    match &mut value {
        serde_json::Value::Array(items) => {
            let mut present: HashSet<String> = HashSet::new();
            for item in items.iter_mut() {
                let obj = item.as_object_mut().ok_or(CookieError::InvalidShape)?;
                let name = obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or(CookieError::MissingField)?
                    .to_string();
                if let Some(fresh) = jar.get(&name) {
                    obj.insert("value".into(), serde_json::Value::String(fresh.clone()));
                }
                present.insert(name);
            }
            let mut appended: Vec<&String> =
                jar.keys().filter(|name| !present.contains(*name)).collect();
            appended.sort();
            for name in appended {
                items.push(default_cookie_entry(name, &jar[name]));
            }
        }
        serde_json::Value::Object(map) => {
            for (name, fresh) in jar {
                map.insert(name.clone(), serde_json::Value::String(fresh.clone()));
            }
        }
        _ => return Err(CookieError::InvalidShape),
    }
    let mut out = serde_json::to_string_pretty(&value)?;
    out.push('\n');
    Ok(out)
}

/// Browser-extension-shaped entry for a cookie not already present in the file.
fn default_cookie_entry(name: &str, value: &str) -> serde_json::Value {
    serde_json::json!({
        "domain": FB_COOKIE_DOMAIN,
        "name": name,
        "path": FB_COOKIE_PATH,
        "sameSite": "no_restriction",
        "secure": true,
        "value": value,
    })
}

/// Atomic owner-only write for the cookie secret file (tmp + rename, `0o600` on Unix).
///
/// The temp file name includes the pid and a process-unique counter so concurrent writers (e.g.
/// parallel bootstraps) never clobber each other's temp before the rename.
fn write_cookies_atomic(path: &Path, data: &[u8]) -> Result<(), CookieError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let nonce = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = PathBuf::from(format!(
        "{}.tmp.{}.{}",
        path.display(),
        std::process::id(),
        nonce
    ));
    fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn parse_cookie_map(
    map: serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<CookieParam>, CookieError> {
    let mut cookies = Vec::with_capacity(map.len());
    for (name, value) in map {
        let value = json_scalar_to_string(&value)?;
        cookies.push(fb_cookie_param(name, value)?);
    }
    Ok(cookies)
}

fn parse_cookie_array(items: Vec<serde_json::Value>) -> Result<Vec<CookieParam>, CookieError> {
    let mut cookies = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object().ok_or(CookieError::InvalidShape)?;
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or(CookieError::MissingField)?
            .to_string();
        let value = obj
            .get("value")
            .and_then(json_value_as_str)
            .ok_or(CookieError::MissingField)?;
        let domain = obj
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or(FB_COOKIE_DOMAIN)
            .to_string();
        let path = obj
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(FB_COOKIE_PATH)
            .to_string();
        let secure = obj.get("secure").and_then(|v| v.as_bool()).unwrap_or(true);
        let http_only = obj.get("httpOnly").and_then(|v| v.as_bool());
        let same_site = obj
            .get("sameSite")
            .and_then(|v| v.as_str())
            .and_then(parse_same_site);
        let expires = obj
            .get("expirationDate")
            .or_else(|| obj.get("expires"))
            .and_then(parse_expiration);

        let mut builder = CookieParam::builder()
            .name(name)
            .value(value)
            .domain(domain)
            .path(path)
            .secure(secure);
        if let Some(http_only) = http_only {
            builder = builder.http_only(http_only);
        }
        if let Some(same_site) = same_site {
            builder = builder.same_site(same_site);
        }
        if let Some(expires) = expires {
            builder = builder.expires(expires);
        }
        cookies.push(builder.build().map_err(|_| CookieError::MissingField)?);
    }
    Ok(cookies)
}

/// Simple map entry → FB defaults (`lp.js:21–27`).
pub fn fb_cookie_param(
    name: impl Into<String>,
    value: impl Into<String>,
) -> Result<CookieParam, CookieError> {
    CookieParam::builder()
        .name(name)
        .value(value)
        .domain(FB_COOKIE_DOMAIN)
        .path(FB_COOKIE_PATH)
        .secure(true)
        .build()
        .map_err(|_| CookieError::MissingField)
}

fn json_scalar_to_string(value: &serde_json::Value) -> Result<String, CookieError> {
    json_value_as_str(value).ok_or(CookieError::MissingField)
}

/// Browser extension export: `lax`, `no_restriction`, `strict`, `none`.
fn parse_same_site(raw: &str) -> Option<CookieSameSite> {
    match raw.to_ascii_lowercase().as_str() {
        "lax" => Some(CookieSameSite::Lax),
        "strict" => Some(CookieSameSite::Strict),
        "none" | "no_restriction" => Some(CookieSameSite::None),
        _ => None,
    }
}

fn parse_expiration(value: &serde_json::Value) -> Option<TimeSinceEpoch> {
    match value {
        serde_json::Value::Number(n) => n.as_f64().map(TimeSinceEpoch::new),
        _ => None,
    }
}

fn json_value_as_str(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_format_applies_fb_defaults() {
        let raw = r#"{"c_user":"123","xs":"abc"}"#;
        let cookies = parse_cookies_json(raw).expect("parse map");
        assert_eq!(cookies.len(), 2);
        for c in &cookies {
            assert_eq!(c.domain.as_deref(), Some(FB_COOKIE_DOMAIN));
            assert_eq!(c.path.as_deref(), Some(FB_COOKIE_PATH));
            assert_eq!(c.secure, Some(true));
        }
        let mut names: Vec<_> = cookies.iter().map(|c| c.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["c_user", "xs"]);
        let c_user = cookies.iter().find(|c| c.name == "c_user").unwrap();
        assert_eq!(c_user.value, "123");
    }

    #[test]
    fn map_coerces_numeric_values_to_string() {
        let raw = r#"{"c_user":12345}"#;
        let cookies = parse_cookies_json(raw).expect("parse map");
        assert_eq!(cookies[0].value, "12345");
    }

    #[test]
    fn array_format_merges_entries_over_defaults() {
        let raw = r#"[{"name":"c_user","value":"1"},{"name":"xs","value":"2","domain":"facebook.com","secure":false}]"#;
        let cookies = parse_cookies_json(raw).expect("parse array");
        assert_eq!(cookies[0].domain.as_deref(), Some(FB_COOKIE_DOMAIN));
        assert_eq!(cookies[1].domain.as_deref(), Some("facebook.com"));
        assert_eq!(cookies[1].secure, Some(false));
    }

    #[test]
    fn rejects_non_object_array_entries() {
        let raw = r#"["not-a-cookie"]"#;
        assert!(matches!(
            parse_cookies_json(raw),
            Err(CookieError::InvalidShape)
        ));
    }

    #[test]
    fn browser_extension_export_shape() {
        let path = std::path::Path::new("cookies.json");
        if !path.exists() {
            eprintln!("skip browser_extension_export_shape: cookies.json not in cwd");
            return;
        }
        let cookies = load_cookies(path).expect("parse real cookies.json");
        assert_eq!(cookies.len(), 10);
        let c_user = cookies.iter().find(|c| c.name == "c_user").unwrap();
        assert_eq!(c_user.value, "61585587732088");
        assert!(
            c_user.expires.as_ref().map(|t| *t.inner()).unwrap_or(0.0) > 1_800_000_000.0,
            "c_user should have a far-future expiry"
        );
        assert_eq!(c_user.same_site, Some(CookieSameSite::None));
    }

    #[test]
    fn rejects_scalar_json() {
        assert!(matches!(
            parse_cookies_json("null"),
            Err(CookieError::InvalidShape)
        ));
    }

    #[test]
    fn merge_refreshes_existing_value_preserving_metadata() {
        let existing = r#"[
            {"name":"xs","value":"old","domain":".facebook.com","path":"/","httpOnly":true,"expirationDate":111.0},
            {"name":"c_user","value":"123","domain":".facebook.com","path":"/"}
        ]"#;
        let mut jar = HashMap::new();
        jar.insert("xs".to_string(), "rotated".to_string());
        let merged = merge_cookie_jar_into_json(existing, &jar).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&merged).unwrap();
        let arr = parsed.as_array().unwrap();
        let xs = arr.iter().find(|c| c["name"] == "xs").unwrap();
        assert_eq!(xs["value"], "rotated");
        assert_eq!(xs["httpOnly"], true, "metadata must be preserved");
        assert_eq!(xs["expirationDate"], 111.0);
        let c_user = arr.iter().find(|c| c["name"] == "c_user").unwrap();
        assert_eq!(c_user["value"], "123", "untouched cookie keeps its value");
    }

    #[test]
    fn merge_appends_unknown_cookie_with_fb_defaults() {
        let existing = r#"[{"name":"c_user","value":"1","domain":".facebook.com","path":"/"}]"#;
        let mut jar = HashMap::new();
        jar.insert("new_one".to_string(), "v".to_string());
        let merged = merge_cookie_jar_into_json(existing, &jar).unwrap();
        let cookies = parse_cookies_json(&merged).unwrap();
        let added = cookies.iter().find(|c| c.name == "new_one").unwrap();
        assert_eq!(added.value, "v");
        assert_eq!(added.domain.as_deref(), Some(FB_COOKIE_DOMAIN));
        assert_eq!(added.same_site, Some(CookieSameSite::None));
    }

    #[test]
    fn save_cookies_json_roundtrips_and_is_reloadable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        std::fs::write(
            &path,
            r#"[{"name":"xs","value":"old","domain":".facebook.com","path":"/"}]"#,
        )
        .unwrap();
        let mut jar = HashMap::new();
        jar.insert("xs".to_string(), "fresh".to_string());
        save_cookies_json(&path, &jar).unwrap();
        assert!(!dir.path().join("cookies.json.tmp").exists());
        let reloaded = load_cookies(&path).unwrap();
        assert_eq!(
            reloaded.iter().find(|c| c.name == "xs").unwrap().value,
            "fresh"
        );
    }

    #[test]
    fn save_cookies_json_creates_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        let mut jar = HashMap::new();
        jar.insert("c_user".to_string(), "42".to_string());
        save_cookies_json(&path, &jar).unwrap();
        let reloaded = load_cookies(&path).unwrap();
        assert_eq!(reloaded[0].name, "c_user");
        assert_eq!(reloaded[0].value, "42");
    }

    #[cfg(unix)]
    #[test]
    fn save_cookies_json_sets_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        let mut jar = HashMap::new();
        jar.insert("c_user".to_string(), "1".to_string());
        save_cookies_json(&path, &jar).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
