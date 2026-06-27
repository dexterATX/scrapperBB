//! Live Lightpanda session smoke (UA + cookies). Run manually:
//! `cargo test --test session_smoke -- --ignored --nocapture`

use scrapperv1::config::AppConfig;
use scrapperv1::session::SessionBundle;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires live Lightpanda CDP endpoint and cookies.json"]
async fn session_bundle_open_and_close() {
    let cfg = AppConfig::load();
    if cfg.lightpanda_ws.is_none() {
        panic!("set LIGHTPANDA_WS or TOKEN_PATH with a valid token");
    }
    let bundle = SessionBundle::open(&cfg)
        .await
        .expect("open authenticated session");
    assert!(!bundle.user_agent().is_empty());
    bundle.close().await.expect("close session");
}
