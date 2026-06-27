//! Full bootstrap → harvest E2E (PR10a acceptance).
//!
//! Run: `cargo test --test integration_full_scrape -- --ignored --nocapture`

use scrapperv1::config::AppConfig;
use scrapperv1::pipeline::run_full_scrape;

#[tokio::test]
#[ignore = "requires live Lightpanda CDP, cookies.json, and Facebook session"]
async fn full_scrape_marketplace_url_e2e() {
    let config = AppConfig::load();
    if config.lightpanda_ws.is_none() {
        panic!("LIGHTPANDA_WS or TOKEN_PATH required for E2E");
    }
    let url = std::env::var("SCRAPE_E2E_URL").unwrap_or_else(|_| {
        "https://www.facebook.com/marketplace/largo/search?query=dewalt".into()
    });
    let result = run_full_scrape(&config, &url, Some(3))
        .await
        .expect("full scrape E2E");
    assert!(result.output.count > 0);
    assert!(result.export_paths.json.is_file());
    assert!(result.bootstrap_path.is_file());
}