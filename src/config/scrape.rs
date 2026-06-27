use std::env;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrapeConfig {
    /// Global unique listing cap (KD14); reference uses per-browser scroll iterations.
    pub hard_cap: u32,
    pub max_pages: Option<u32>,
    pub use_search_template: bool,
    pub min_run_ms: u64,
    pub settle_ms: u64,
    pub checkpoint_every: u32,
    pub checkpoint_every_listings: Option<u32>,
    /// Pipeline depth (distinct cursors in flight); clamped 1–4.
    pub http_concurrency: u8,
    pub http_max_rps: u32,
    pub bootstrap_timeout_ms: u64,
    pub http_error_budget: u32,
    pub http_5xx_budget: u32,
    pub poll_ms: u64,
    /// Sorted price-bucket edges (dollars) for parallel slicing; empty = single cursor chain.
    pub price_buckets: Vec<u32>,
    /// Max concurrent bootstrap/harvest chains in parallel mode.
    pub parallel_max: usize,
    /// Max concurrent Lightpanda bootstrap sessions (default 1 — concurrent CDP fights one account).
    pub bootstrap_parallel_max: usize,
    /// Max in-flight GraphQL POSTs across all parallel harvest slices (default 1).
    pub parallel_http_max: usize,
}

impl ScrapeConfig {
    pub fn from_env() -> Self {
        let hard_cap = parse_u32("SCRAPE_HARD_CAP", 2000);
        let max_pages = env::var("SCRAPE_MAX_PAGES")
            .ok()
            .and_then(|v| v.parse().ok());
        let use_search_template = env_truthy("SCRAPE_USE_SEARCH_TEMPLATE");
        let min_run_ms = parse_u64("SCRAPE_MIN_RUN_MS", 0);
        let settle_ms = parse_u64("SCRAPE_SETTLE_MS", 10_000);
        let checkpoint_every = parse_u32("SCRAPE_CHECKPOINT_EVERY", 8);
        let checkpoint_every_listings = env::var("SCRAPE_CHECKPOINT_EVERY_LISTINGS")
            .ok()
            .and_then(|v| v.parse().ok());
        let http_concurrency = parse_http_concurrency();
        let price_buckets = parse_price_buckets("SCRAPE_PRICE_BUCKETS");
        let http_max_rps_default = if price_buckets.is_empty() { 25 } else { 40 };
        let http_max_rps = parse_u32("SCRAPE_HTTP_MAX_RPS", http_max_rps_default);
        let bootstrap_timeout_ms = parse_u64("SCRAPE_BOOTSTRAP_TIMEOUT_MS", 30_000);
        let http_error_budget = parse_u32("SCRAPE_HTTP_ERROR_BUDGET", 10);
        let http_5xx_budget = parse_u32("SCRAPE_HTTP_5XX_BUDGET", 5);
        let poll_ms = parse_u64("SCRAPE_POLL_MS", 1000);
        let parallel_max = parse_u32("SCRAPE_PARALLEL_MAX", 4).clamp(1, 16) as usize;
        let bootstrap_parallel_max =
            parse_u32("SCRAPE_BOOTSTRAP_PARALLEL_MAX", 1).clamp(1, 16) as usize;
        let parallel_http_max = parse_u32("SCRAPE_PARALLEL_HTTP_MAX", 1).clamp(1, 16) as usize;

        Self {
            hard_cap,
            max_pages,
            use_search_template,
            min_run_ms,
            settle_ms,
            checkpoint_every,
            checkpoint_every_listings,
            http_concurrency,
            http_max_rps,
            bootstrap_timeout_ms,
            http_error_budget,
            http_5xx_budget,
            poll_ms,
            price_buckets,
            parallel_max,
            bootstrap_parallel_max,
            parallel_http_max,
        }
    }
}

/// Parse `SCRAPE_PRICE_BUCKETS` CSV of dollar edges into sorted, deduped, ascending edges.
///
/// Each edge starts a bucket; the final edge is the start of an open-ended `minPrice` bucket
/// (e.g. `0,100,300,600` -> `[0,100) [100,300) [300,600) [600,inf)`). Returns empty on unset,
/// blank, fewer than 2 valid edges, or any parse error (falls back to a single cursor chain).
fn parse_price_buckets(key: &str) -> Vec<u32> {
    let Ok(raw) = env::var(key) else {
        return Vec::new();
    };
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let mut edges: Vec<u32> = raw
        .split(',')
        .filter_map(|s| s.trim().parse::<u32>().ok())
        .collect();
    edges.sort_unstable();
    edges.dedup();
    if edges.len() < 2 {
        return Vec::new();
    }
    edges
}

fn parse_u32(key: &str, default: u32) -> u32 {
    env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn parse_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_truthy(key: &str) -> bool {
    match env::var(key) {
        Ok(v) => matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"),
        Err(_) => false,
    }
}

fn parse_http_concurrency() -> u8 {
    let raw = parse_u32("SCRAPE_HTTP_CONCURRENCY", 2);
    if raw == 0 {
        2
    } else {
        raw.clamp(1, 4) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn http_concurrency_clamped() {
        let _guard = crate::config::env_lock();
        env::set_var("SCRAPE_HTTP_CONCURRENCY", "99");
        let s = ScrapeConfig::from_env();
        assert_eq!(s.http_concurrency, 4);
        env::remove_var("SCRAPE_HTTP_CONCURRENCY");
    }

    #[test]
    fn http_concurrency_zero_uses_default() {
        let _guard = crate::config::env_lock();
        env::set_var("SCRAPE_HTTP_CONCURRENCY", "0");
        let s = ScrapeConfig::from_env();
        assert_eq!(s.http_concurrency, 2);
        env::remove_var("SCRAPE_HTTP_CONCURRENCY");
    }

    #[test]
    fn bootstrap_timeout_ms_from_env() {
        let _guard = crate::config::env_lock();
        env::set_var("SCRAPE_BOOTSTRAP_TIMEOUT_MS", "45000");
        let s = ScrapeConfig::from_env();
        assert_eq!(s.bootstrap_timeout_ms, 45_000);
        env::remove_var("SCRAPE_BOOTSTRAP_TIMEOUT_MS");
    }

    #[test]
    fn price_buckets_parses_sorted_deduped() {
        let _guard = crate::config::env_lock();
        env::set_var("SCRAPE_PRICE_BUCKETS", "300, 0, 100, 100, 300");
        let s = ScrapeConfig::from_env();
        assert_eq!(s.price_buckets, vec![0, 100, 300]);
        env::remove_var("SCRAPE_PRICE_BUCKETS");
    }

    #[test]
    fn price_buckets_empty_when_unset_or_single_edge() {
        let _guard = crate::config::env_lock();
        env::remove_var("SCRAPE_PRICE_BUCKETS");
        assert!(ScrapeConfig::from_env().price_buckets.is_empty());
        env::set_var("SCRAPE_PRICE_BUCKETS", "100");
        assert!(ScrapeConfig::from_env().price_buckets.is_empty());
        env::remove_var("SCRAPE_PRICE_BUCKETS");
    }

    #[test]
    fn parallel_max_defaults_to_four_and_clamps() {
        let _guard = crate::config::env_lock();
        env::remove_var("SCRAPE_PARALLEL_MAX");
        assert_eq!(ScrapeConfig::from_env().parallel_max, 4);
        env::set_var("SCRAPE_PARALLEL_MAX", "99");
        assert_eq!(ScrapeConfig::from_env().parallel_max, 16);
        env::set_var("SCRAPE_PARALLEL_MAX", "0");
        assert_eq!(ScrapeConfig::from_env().parallel_max, 1);
        env::remove_var("SCRAPE_PARALLEL_MAX");
    }

    #[test]
    fn bootstrap_parallel_max_defaults_to_one() {
        let _guard = crate::config::env_lock();
        env::remove_var("SCRAPE_BOOTSTRAP_PARALLEL_MAX");
        assert_eq!(ScrapeConfig::from_env().bootstrap_parallel_max, 1);
        env::set_var("SCRAPE_BOOTSTRAP_PARALLEL_MAX", "3");
        assert_eq!(ScrapeConfig::from_env().bootstrap_parallel_max, 3);
        env::remove_var("SCRAPE_BOOTSTRAP_PARALLEL_MAX");
    }

    #[test]
    fn http_max_rps_defaults_higher_when_price_buckets_set() {
        let _guard = crate::config::env_lock();
        env::remove_var("SCRAPE_HTTP_MAX_RPS");
        env::remove_var("SCRAPE_PRICE_BUCKETS");
        assert_eq!(ScrapeConfig::from_env().http_max_rps, 25);
        env::set_var("SCRAPE_PRICE_BUCKETS", "0,100,300,600");
        assert_eq!(ScrapeConfig::from_env().http_max_rps, 40);
        env::set_var("SCRAPE_HTTP_MAX_RPS", "12");
        assert_eq!(ScrapeConfig::from_env().http_max_rps, 12);
        env::remove_var("SCRAPE_HTTP_MAX_RPS");
        env::remove_var("SCRAPE_PRICE_BUCKETS");
    }

    #[test]
    fn http_max_rps_stays_25_for_single_price_bucket_edge() {
        let _guard = crate::config::env_lock();
        env::remove_var("SCRAPE_HTTP_MAX_RPS");
        env::set_var("SCRAPE_PRICE_BUCKETS", "100");
        assert!(
            ScrapeConfig::from_env().price_buckets.is_empty(),
            "single edge must not enable parallel mode"
        );
        assert_eq!(ScrapeConfig::from_env().http_max_rps, 25);
        env::remove_var("SCRAPE_PRICE_BUCKETS");
    }

    #[test]
    fn parallel_http_max_defaults_to_one() {
        let _guard = crate::config::env_lock();
        env::remove_var("SCRAPE_PARALLEL_HTTP_MAX");
        assert_eq!(ScrapeConfig::from_env().parallel_http_max, 1);
        env::set_var("SCRAPE_PARALLEL_HTTP_MAX", "2");
        assert_eq!(ScrapeConfig::from_env().parallel_http_max, 2);
        env::remove_var("SCRAPE_PARALLEL_HTTP_MAX");
    }
}
