//! Live bootstrap GraphQL capture (requires Lightpanda token + cookies).
//!
//! Run: `cargo test --test bootstrap_capture_smoke -- --ignored --nocapture`

use scrapperv1::bootstrap::{is_live_doc_id_shape, run_bootstrap_capture};
use scrapperv1::config::AppConfig;
use std::path::Path;

const DEFAULT_SEARCH_URL: &str = "https://www.facebook.com/marketplace/103095296397919/search?daysSinceListed=1&deliveryMethod=local_pick_up&query=dewalt&exact=false";

fn has_live_credentials() -> bool {
    let token = Path::new(".token");
    let cookies = Path::new("cookies.json");
    token.exists() && cookies.exists()
}

fn require_live_credentials() {
    if !has_live_credentials() {
        panic!(
            "bootstrap_capture_smoke requires .token and cookies.json in the project cwd.\n\
             Copy credentials or unset --ignored; silent skip is not allowed when this test is run."
        );
    }
}

#[test]
#[ignore = "live Lightpanda + Facebook; run manually after PR3"]
fn bootstrap_capture_writes_artifact() {
    require_live_credentials();
    let config = AppConfig::load();
    if config.lightpanda_ws.is_none() {
        panic!("bootstrap_capture_smoke: LIGHTPANDA_WS / .token did not resolve to a WS URL");
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let url = std::env::var("SCRAPE_TEST_SEARCH_URL").unwrap_or_else(|_| DEFAULT_SEARCH_URL.into());
    let path = rt
        .block_on(run_bootstrap_capture(&config, &url))
        .expect("bootstrap capture");
    assert!(path.exists());
    let raw = std::fs::read_to_string(&path).expect("read artifact");
    let v: serde_json::Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(v.get("bootstrapVersion").and_then(|x| x.as_u64()), Some(1));
    let doc_id = v
        .get("docId")
        .and_then(|x| x.as_str())
        .expect("docId field");
    assert!(
        is_live_doc_id_shape(doc_id),
        "live docId should be numeric FB shape, got: {doc_id}"
    );
    eprintln!("wrote {}", path.display());
}
