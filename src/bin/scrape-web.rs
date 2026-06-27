//! Local web UI for scrapperv1 (`scrape-web`).

use scrapperv1::config::{warn_ignored_reference_env, AppConfig};
use scrapperv1::web::{resolve_scrape_binary, ui_port, AppState};
#[tokio::main]
async fn main() -> Result<(), std::io::Error> {
    warn_ignored_reference_env();
    let config = AppConfig::load();
    let scrape_bin = resolve_scrape_binary();
    if !scrape_bin.is_file() {
        eprintln!(
            "scrape-web: scrape binary not found at {} — run: cargo build --release",
            scrape_bin.display()
        );
    }
    let state = AppState::new(config, scrape_bin);
    scrapperv1::web::serve(state, ui_port()).await
}