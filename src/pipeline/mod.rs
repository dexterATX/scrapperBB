//! HTTP harvest pipeline (PR7 cursor chain; PR8 rate limits; PR9 export; PR10 orchestration).

pub mod cursor_chain;
pub mod fixture_client;
pub mod limiter;
pub mod mock_client;
pub mod orchestrator;

pub use cursor_chain::{
    run_harvest, run_harvest_shared, run_harvest_with_options, CookieSink, HarvestCallbacks,
    HarvestProgress, HarvestTransport,
};
pub use fixture_client::FixtureReplayClient;
pub use limiter::{FixedDelayLimiter, SharedLimiter};
pub use mock_client::MockHarvestClient;
pub use orchestrator::{
    apply_max_pages_override, build_search_url_from_query_location, is_full_search_url,
    price_bucket_urls, run_full_scrape, run_full_scrape_parallel, run_harvest_for_artifact_path,
    FullScrapeResult, OrchestratorError,
};
