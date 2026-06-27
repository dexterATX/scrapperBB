//! One-time stderr warnings for reference env vars ignored in HTTP v1.

use std::env;
use std::sync::Once;

static WARN_ONCE: Once = Once::new();

pub fn warn_ignored_reference_env() {
    WARN_ONCE.call_once(|| {
        if env::var("SCRAPE_NUM_BROWSERS").is_ok() {
            eprintln!(
                "scrape: SCRAPE_NUM_BROWSERS is ignored (single HTTP cursor chain; reference used 3 browsers)"
            );
        }
        if env::var("SCRAPE_POLL_MS").is_ok() {
            eprintln!(
                "scrape: SCRAPE_POLL_MS is ignored for HTTP harvest (DOM poll only in reference scrape.js)"
            );
        }
    });
}