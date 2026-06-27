//! v1.0 benchmark profile notes and throughput helper (PR11).

use scrapperv1::ops::sustained_listings_per_sec;

/// Pinned in DESIGN.md — use with `SCRAPE_USE_SEARCH_TEMPLATE=1` for exact parity.
pub const BENCHMARK_SEARCH_URL: &str = "https://www.facebook.com/marketplace/103095296397919/search?daysSinceListed=1&deliveryMethod=local_pick_up&query=gold&exact=false";

/// DESIGN v1.0 harvest-phase gate (reference ~3–4 listings/sec).
pub const V1_SUSTAINED_LISTINGS_PER_SEC: f64 = 30.0;

#[test]
fn sustained_listings_per_sec_formula() {
    // 1000 listings in 20s → 50/sec (passes v1 gate)
    let rate = sustained_listings_per_sec(1000, 20_000);
    assert!((rate - 50.0).abs() < 0.01);
    assert!(rate >= V1_SUSTAINED_LISTINGS_PER_SEC);
}

#[test]
fn sustained_listings_per_sec_reference_baseline_order_of_magnitude() {
    // ~1200 listings in 204s ≈ 5.9/sec (observed dewalt run — below v1 gate, informational)
    let rate = sustained_listings_per_sec(1200, 204_000);
    assert!(rate > 5.0 && rate < 7.0);
}

#[tokio::test]
#[ignore = "live benchmark on DESIGN gold URL; requires Lightpanda, cookies, long run"]
async fn benchmark_profile_harvest_throughput() {
    use scrapperv1::config::AppConfig;
    use scrapperv1::pipeline::run_full_scrape;
    use std::time::Instant;

    let config = AppConfig::load();
    if config.lightpanda_ws.is_none() {
        panic!("LIGHTPANDA_WS or TOKEN_PATH required");
    }
    let url = std::env::var("SCRAPE_BENCH_URL").unwrap_or_else(|_| BENCHMARK_SEARCH_URL.to_string());
    let start = Instant::now();
    let result = run_full_scrape(&config, &url, None)
        .await
        .expect("benchmark full scrape");
    let ms = start.elapsed().as_millis() as u64;
    let rate = sustained_listings_per_sec(result.output.count, ms);
    eprintln!(
        "benchmark: {} listings in {}ms → {:.2} listings/sec (gate ≥ {:.0})",
        result.output.count, ms, rate, V1_SUSTAINED_LISTINGS_PER_SEC
    );
    eprintln!("export: {}", result.export_paths.json.display());
    assert!(
        rate >= V1_SUSTAINED_LISTINGS_PER_SEC,
        "v1.0 sustained_listings_per_sec below gate"
    );
}