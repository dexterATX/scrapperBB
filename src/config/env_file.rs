use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

/// Scrape-related keys managed via `.env`; absent from the file they are removed from child env.
pub const MANAGED_DOTENV_KEYS: &[&str] = &[
    "TOKEN_PATH",
    "COOKIES_PATH",
    "COOKIES_PERSIST",
    "LIGHTPANDA_WS",
    "HARVEST_UA",
    "UA",
    "SCRAPE_HARD_CAP",
    "SCRAPE_MAX_PAGES",
    "SCRAPE_MIN_RUN_MS",
    "SCRAPE_SETTLE_MS",
    "SCRAPE_CHECKPOINT_EVERY",
    "SCRAPE_CHECKPOINT_EVERY_LISTINGS",
    "SCRAPE_USE_SEARCH_TEMPLATE",
    "OUTPUT_DIR",
    "SCRAPE_HTTP_CONCURRENCY",
    "SCRAPE_HTTP_MAX_RPS",
    "SCRAPE_BOOTSTRAP_TIMEOUT_MS",
    "SCRAPE_HTTP_ERROR_BUDGET",
    "SCRAPE_HTTP_5XX_BUDGET",
    "SCRAPE_POLL_MS",
    "SCRAPE_PAGE_SIZE",
    "SCRAPE_PRICE_BUCKETS",
    "SCRAPE_PARALLEL_MAX",
    "SCRAPE_BOOTSTRAP_PARALLEL_MAX",
    "SCRAPE_PARALLEL_HTTP_MAX",
    "SCRAPE_CHECKPOINT_SECS",
    "SCRAPE_DEBUG_HTTP",
    "FB_MARKETPLACE_SEARCH_TEMPLATE",
    "RUST_LOG",
];

/// Parse active (uncommented) `KEY=value` pairs from a dotenv file.
pub fn parse_dotenv_file(path: &Path) -> HashMap<String, String> {
    let Ok(text) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() {
            continue;
        }
        let mut v = v.trim().to_string();
        if (v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')) {
            v = v[1..v.len() - 1].to_string();
        }
        out.insert(k.to_string(), v);
    }
    out
}

/// Environment for a scrape child: inherit process env, overlay `.env`, drop managed keys removed from file.
///
/// Parent processes (e.g. long-running `scrape-web`) keep stale vars after `.env` edits because
/// [`load_dotenv_if_present`] never overrides existing keys. Child jobs must read the current file.
pub fn environment_for_scrape_child(project_dir: &Path) -> HashMap<String, String> {
    let dotenv_path = project_dir.join(".env");
    let file_vars = parse_dotenv_file(&dotenv_path);
    let file_keys: HashSet<String> = file_vars.keys().cloned().collect();
    let mut env: HashMap<String, String> = std::env::vars().collect();
    for key in MANAGED_DOTENV_KEYS {
        if !file_keys.contains(*key) {
            env.remove(*key);
        }
    }
    env.extend(file_vars);
    env
}

/// Minimal `.env` loader (reference `config.js:11–28`): only sets keys not already in the environment.
pub fn load_dotenv_if_present(path: &Path) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() {
            continue;
        }
        if std::env::var(k).is_ok() {
            continue;
        }
        let mut v = v.trim().to_string();
        if (v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')) {
            v = v[1..v.len() - 1].to_string();
        }
        std::env::set_var(k, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn dotenv_does_not_override_existing() {
        let _guard = crate::config::env_lock();
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "SCRAPE_HARD_CAP=42").unwrap();
        env::set_var("SCRAPE_HARD_CAP", "99");
        load_dotenv_if_present(f.path());
        assert_eq!(env::var("SCRAPE_HARD_CAP").unwrap(), "99");
        env::remove_var("SCRAPE_HARD_CAP");
    }

    #[test]
    fn dotenv_fills_unset_keys() {
        let _guard = crate::config::env_lock();
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "SCRAPE_HARD_CAP=42").unwrap();
        env::remove_var("SCRAPE_HARD_CAP");
        load_dotenv_if_present(f.path());
        assert_eq!(env::var("SCRAPE_HARD_CAP").unwrap(), "42");
        env::remove_var("SCRAPE_HARD_CAP");
    }

    #[test]
    fn child_env_drops_managed_keys_removed_from_dotenv() {
        let _guard = crate::config::env_lock();
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(&dotenv, "SCRAPE_HARD_CAP=42\n").unwrap();
        env::set_var("SCRAPE_PRICE_BUCKETS", "0,100,300");
        let child = environment_for_scrape_child(dir.path());
        assert_eq!(child.get("SCRAPE_HARD_CAP").map(String::as_str), Some("42"));
        assert!(!child.contains_key("SCRAPE_PRICE_BUCKETS"));
        env::remove_var("SCRAPE_PRICE_BUCKETS");
    }
}
