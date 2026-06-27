//! Live Lightpanda CDP smoke test. Run manually when a session is available:
//! `cargo test --test cdp_smoke -- --ignored --nocapture`
//! (reads `LIGHTPANDA_WS` or `.token` via `AppConfig`)

use scrapperv1::bootstrap::cdp;
use scrapperv1::config::AppConfig;
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires live Lightpanda CDP endpoint (LIGHTPANDA_WS or .token)"]
async fn lightpanda_connect_navigate_about_blank() {
    let cfg = AppConfig::load();
    let ws = cfg
        .lightpanda_ws
        .expect("set LIGHTPANDA_WS or TOKEN_PATH with a valid token");
    cdp::smoke_lightpanda(&ws)
        .await
        .expect("CDP smoke against Lightpanda");
}
