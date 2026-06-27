mod env_file;
mod scrape;
mod warn;

pub use env_file::environment_for_scrape_child;
pub use scrape::ScrapeConfig;
pub use warn::warn_ignored_reference_env;

use std::env;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[cfg(test)]
pub fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub token_path: PathBuf,
    pub cookies_path: PathBuf,
    pub lightpanda_ws: Option<String>,
    pub user_agent: String,
    pub output_dir: PathBuf,
    pub scrape: ScrapeConfig,
    pub search_template: String,
    /// Persist session cookies refreshed by Facebook back to `cookies_path` (`COOKIES_PATH`).
    pub cookies_persist: bool,
}

impl AppConfig {
    pub fn load() -> Self {
        env_file::load_dotenv_if_present(Path::new(".env"));
        Self::from_env()
    }

    pub fn from_env() -> Self {
        let token_path = env_path("TOKEN_PATH", ".token");
        let cookies_path = env_path("COOKIES_PATH", "cookies.json");
        let lightpanda_ws = resolve_lightpanda_ws(&token_path);
        let user_agent = env::var("UA").unwrap_or_else(|_| {
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36".into()
        });
        let output_dir = env_path("OUTPUT_DIR", ".");
        let search_template = env::var("FB_MARKETPLACE_SEARCH_TEMPLATE").unwrap_or_else(|_| {
            "https://www.facebook.com/marketplace/103095296397919/search?daysSinceListed=1&deliveryMethod=local_pick_up&query={QUERY}&exact=false".into()
        });
        let cookies_persist = env_flag_default_true("COOKIES_PERSIST");

        Self {
            token_path,
            cookies_path,
            lightpanda_ws,
            user_agent,
            output_dir,
            scrape: ScrapeConfig::from_env(),
            search_template,
            cookies_persist,
        }
    }

    /// `leads-{location}-{query}-{timestamp}` (reference `config.js:85–88`).
    pub fn make_base_name(&self, location: &str, query: &str) -> String {
        Self::make_prefixed_base_name("leads", location, query)
    }

    /// `bootstrap-{location}-{query}-{timestamp}` (DESIGN bootstrap artifact).
    pub fn make_bootstrap_base_name(&self, location: &str, query: &str) -> String {
        Self::make_prefixed_base_name("bootstrap", location, query)
    }

    fn make_prefixed_base_name(prefix: &str, location: &str, query: &str) -> String {
        let q = query.trim();
        let q = if q.is_empty() { "search" } else { q };
        let q = q.split_whitespace().collect::<Vec<_>>().join("_");
        format!("{prefix}-{}-{}-{}", location.trim(), q, make_timestamp())
    }

    pub fn output_path_for_base(&self, base: &str, ext: &str) -> PathBuf {
        let mut p = self.output_dir.clone();
        p.push(format!("{base}.{ext}"));
        p
    }
}

fn env_path(key: &str, default: &str) -> PathBuf {
    env::var(key)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(default))
}

/// Boolean env flag that defaults to enabled; only explicit falsy values turn it off.
fn env_flag_default_true(key: &str) -> bool {
    match env::var(key) {
        Ok(v) => !matches!(v.trim(), "0" | "false" | "FALSE" | "no" | "NO" | "off" | "OFF" | ""),
        Err(_) => true,
    }
}

fn resolve_lightpanda_ws(token_path: &Path) -> Option<String> {
    if let Ok(ws) = env::var("LIGHTPANDA_WS") {
        let ws = ws.trim().to_string();
        if !ws.is_empty() {
            return Some(ws);
        }
    }
    let token = std::fs::read_to_string(token_path).ok()?;
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    Some(format!("wss://euwest.cloud.lightpanda.io/ws?token={token}"))
}

pub fn make_timestamp() -> String {
    chrono::Utc::now()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        .replace([':', '.'], "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clear_scrape_env() {
        for key in [
            "SCRAPE_HARD_CAP",
            "SCRAPE_MAX_PAGES",
            "SCRAPE_USE_SEARCH_TEMPLATE",
            "OUTPUT_DIR",
            "SCRAPE_MIN_RUN_MS",
            "SCRAPE_HTTP_CONCURRENCY",
            "LIGHTPANDA_WS",
            "TOKEN_PATH",
            "COOKIES_PERSIST",
            "SCRAPE_PRICE_BUCKETS",
            "SCRAPE_PARALLEL_MAX",
            "SCRAPE_PAGE_SIZE",
        ] {
            env::remove_var(key);
        }
    }

    #[test]
    fn scrape_defaults_match_design() {
        let _guard = crate::config::env_lock();
        clear_scrape_env();
        let s = ScrapeConfig::from_env();
        assert_eq!(s.hard_cap, 2000);
        assert_eq!(s.max_pages, None);
        assert!(!s.use_search_template);
        assert_eq!(s.min_run_ms, 0);
        assert_eq!(s.http_concurrency, 2);
    }

    #[test]
    fn output_dir_and_max_pages_from_env() {
        let _guard = crate::config::env_lock();
        clear_scrape_env();
        env::set_var("OUTPUT_DIR", "/tmp/runs");
        env::set_var("SCRAPE_MAX_PAGES", "200");
        let cfg = AppConfig::from_env();
        assert_eq!(cfg.output_dir, PathBuf::from("/tmp/runs"));
        assert_eq!(cfg.scrape.max_pages, Some(200));
    }

    #[test]
    fn cookies_persist_defaults_on_and_respects_falsy() {
        let _guard = crate::config::env_lock();
        clear_scrape_env();
        assert!(AppConfig::from_env().cookies_persist);
        env::set_var("COOKIES_PERSIST", "0");
        assert!(!AppConfig::from_env().cookies_persist);
        env::set_var("COOKIES_PERSIST", "1");
        assert!(AppConfig::from_env().cookies_persist);
        env::remove_var("COOKIES_PERSIST");
    }

    #[test]
    fn use_search_template_flag() {
        let _guard = crate::config::env_lock();
        clear_scrape_env();
        env::set_var("SCRAPE_USE_SEARCH_TEMPLATE", "1");
        let cfg = AppConfig::from_env();
        assert!(cfg.scrape.use_search_template);
    }

    #[test]
    fn make_base_name_format() {
        let _guard = crate::config::env_lock();
        clear_scrape_env();
        let cfg = AppConfig::from_env();
        let base = cfg.make_base_name("largo", "dewalt drill");
        assert!(base.starts_with("leads-largo-dewalt_drill-"));
        assert!(!base.contains(' '));
    }

    #[test]
    fn make_bootstrap_base_name_format() {
        let _guard = crate::config::env_lock();
        clear_scrape_env();
        let cfg = AppConfig::from_env();
        let base = cfg.make_bootstrap_base_name("largo", "dewalt drill");
        assert!(base.starts_with("bootstrap-largo-dewalt_drill-"));
        assert!(!base.contains(' '));
    }
}
