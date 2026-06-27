//! Ordered GraphQL cursor harvest with global dedup and fixed-delay throttle (PR7).
//!
//! **Throttle:** [`SharedLimiter`] runs only before page 2+ HTTP/fixture fetches; page 1 is
//! read from disk (`response_page1.json`) and is intentionally not throttled.
//!
//! **Replay on partial page failure:** [`fetch_page`] advances [`GraphqlReplayState`] before loop
//! ingest. A page-2+ ingest failure after a successful fetch leaves replay state ahead of ingested
//! listings; recovery requires re-bootstrap (state rollback deferred — see DESIGN harvest notes).
//!
//! **Consecutive error budgets:** Sub-budget fetch/ingest failures increment per-streak counters;
//! counters **reset after each successful page** (fetch + ingest). Only auth, missing spin,
//! [`HttpError::ErrorBudget`], [`HttpError::ServerExhausted`], and
//! [`HttpError::RateLimitCapExceeded`] abort harvest.

use crate::bootstrap::artifact::BootstrapArtifact;
use crate::bootstrap::capture::has_nonempty_auth_cookie;
use crate::export::{scrape_output_from_dedup, CheckpointGate};
use crate::bootstrap::graphql_parse::{
    extensions_is_final_false, page1_has_collapsed_legacy_listing_ids, response_has_listing_edges,
};
use crate::config::ScrapeConfig;
use crate::http::client::FacebookGraphqlClient;
use crate::http::error::{HarvestBudgetSnapshot, HttpError};
use crate::http::graphql::{
    artifact_requires_live_replay, classify_harvest_response_auth, ensure_live_replay_tokens,
    validate_page1_matches_artifact, GraphqlReplayState, SESSION_EXPIRED_EMPTY_STREAK,
};
use crate::parse::graphql::parse_listings_from_response;
use crate::parse::{Listing, ScrapeOutput};
use crate::pipeline::fixture_client::FixtureReplayClient;
use crate::pipeline::limiter::SharedLimiter;
use crate::pipeline::mock_client::MockHarvestClient;
use crate::session::save_cookies_json;
use dashmap::DashMap;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Progress snapshot for stderr logging during `--http-only`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarvestProgress {
    pub pages: u32,
    pub unique_listings: usize,
}

/// Optional harvest hooks (checkpoints, cooperative shutdown, cookie persistence).
#[derive(Default)]
pub struct HarvestCallbacks<'a> {
    pub on_progress: Option<&'a mut dyn FnMut(HarvestProgress)>,
    pub checkpoint: Option<&'a mut CheckpointGate>,
    pub stop_requested: Option<&'a AtomicBool>,
    pub cookie_sink: Option<&'a mut CookieSink>,
    /// Shared across parallel price-bucket slices (one writer for harvest `Set-Cookie` rotation).
    pub shared_cookie_sink: Option<Arc<Mutex<CookieSink>>>,
}

/// Persists the live cookie jar (refreshed via `Set-Cookie`) back to `cookies.json`.
///
/// Facebook rotates `xs` mid-run; without write-back the on-disk export goes stale within ~30
/// minutes and the next bootstrap fails auth. This writes only when the jar changed since the last
/// persist and still carries a valid auth cookie, so a logout response (which clears `xs`) never
/// clobbers a working `cookies.json`.
pub struct CookieSink {
    path: PathBuf,
    last_written: Option<BTreeMap<String, String>>,
}

impl CookieSink {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_written: None,
        }
    }

    fn persist(&mut self, jar: &HashMap<String, String>) {
        if !has_nonempty_auth_cookie(jar.iter().map(|(k, v)| (k.as_str(), v.as_str()))) {
            return;
        }
        let snapshot: BTreeMap<String, String> =
            jar.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        if self.last_written.as_ref() == Some(&snapshot) {
            return;
        }
        match save_cookies_json(&self.path, jar) {
            Ok(()) => {
                eprintln!(
                    "harvest: persisted refreshed session cookies to {}",
                    self.path.display()
                );
                self.last_written = Some(snapshot);
            }
            Err(e) => eprintln!(
                "warning: failed to persist refreshed cookies to {}: {e}",
                self.path.display()
            ),
        }
    }
}

fn persist_cookies(callbacks: &mut HarvestCallbacks<'_>, state: &GraphqlReplayState) {
    match &mut callbacks.cookie_sink {
        Some(sink) => sink.persist(&state.cookies),
        None => {
            if let Some(shared) = &callbacks.shared_cookie_sink {
                if let Ok(mut guard) = shared.lock() {
                    guard.persist(&state.cookies);
                }
            }
        }
    }
}

/// Harvest transport: live HTTP, in-process fixture replay, or scripted mock (tests).
pub enum HarvestTransport<'a> {
    Http(&'a FacebookGraphqlClient),
    Fixture(&'a FixtureReplayClient),
    Mock(&'a MockHarvestClient),
}

/// Result of ingesting one GraphQL page (single JSON parse via listing paths).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageIngest {
    added: usize,
    listing_count: usize,
}

/// Max tolerated harvest-level 429 continues after per-request client retries (DESIGN §429).
pub const HARVEST_RATE_LIMIT_CONTINUE_CAP: u32 = 32;

/// Per-streak non-auth failure counters (reset after each successful page ingest).
#[derive(Debug, Default)]
struct HarvestBudgets {
    errors: u32,
    five_xx: u32,
    rate_limit_continues: u32,
}

impl HarvestBudgets {
    fn reset(&mut self) {
        self.errors = 0;
        self.five_xx = 0;
        self.rate_limit_continues = 0;
    }

    fn snapshot(&self, config: &ScrapeConfig) -> HarvestBudgetSnapshot {
        HarvestBudgetSnapshot {
            five_xx: self.five_xx,
            errors: self.errors,
            http_5xx_budget: config.http_5xx_budget,
            http_error_budget: config.http_error_budget,
        }
    }
}

/// Run cursor-chain harvest from page-1 body through terminal cursor / caps.
pub async fn run_harvest(
    transport: HarvestTransport<'_>,
    artifact: &BootstrapArtifact,
    config: &ScrapeConfig,
    page1_body: &str,
    on_progress: Option<&mut dyn FnMut(HarvestProgress)>,
) -> Result<ScrapeOutput, HttpError> {
    run_harvest_with_options(
        transport,
        artifact,
        config,
        page1_body,
        HarvestCallbacks {
            on_progress,
            ..HarvestCallbacks::default()
        },
    )
    .await
}

/// Run harvest with checkpoint flush and shutdown flag (PR9). Owns a fresh dedup + limiter.
pub async fn run_harvest_with_options(
    transport: HarvestTransport<'_>,
    artifact: &BootstrapArtifact,
    config: &ScrapeConfig,
    page1_body: &str,
    callbacks: HarvestCallbacks<'_>,
) -> Result<ScrapeOutput, HttpError> {
    let dedup: Arc<DashMap<String, Listing>> = Arc::new(DashMap::new());
    let limiter = SharedLimiter::from_max_rps(config.http_max_rps);
    run_harvest_shared(transport, artifact, config, page1_body, callbacks, dedup, limiter).await
}

/// Harvest a single cursor chain into a caller-provided dedup + shared rate limiter.
///
/// Parallel price-bucket slices call this with the SAME `dedup` and `limiter` so they merge into one
/// result set and collectively honor `SCRAPE_HTTP_MAX_RPS`. The `hard_cap` then applies globally.
pub async fn run_harvest_shared(
    transport: HarvestTransport<'_>,
    artifact: &BootstrapArtifact,
    config: &ScrapeConfig,
    page1_body: &str,
    mut callbacks: HarvestCallbacks<'_>,
    dedup: Arc<DashMap<String, Listing>>,
    limiter: SharedLimiter,
) -> Result<ScrapeOutput, HttpError> {
    let mut state = GraphqlReplayState::from_artifact(artifact)?;
    classify_harvest_response_auth(page1_body)?;
    state.supplement_from_page1_body(artifact, page1_body)?;
    validate_page1_matches_artifact(artifact, page1_body)?;
    if page1_has_collapsed_legacy_listing_ids(page1_body).map_err(HttpError::Build)? {
        return Err(HttpError::Build(
            "response_page1 uses legacy REDACTED_LISTING_ID on multiple listings; re-run --bootstrap-only to refresh sibling export".into(),
        ));
    }
    ensure_live_replay_tokens(artifact, &state)?;
    let mut budgets = HarvestBudgets::default();

    if artifact.page1_listing_count == 0 {
        return Ok(scrape_output_from_dedup(&artifact.search_url, &dedup));
    }

    // Page 1 listings only; validate against this page's parsed count (robust to a shared dedup).
    let page1_ingest = ingest_page(artifact, page1_body, &dedup, None)?;
    validate_page1_listing_count(artifact, page1_ingest.listing_count)?;
    let mut pages: u32 = 1;
    emit_progress(&mut callbacks.on_progress, pages, &dedup);
    maybe_checkpoint(&mut callbacks.checkpoint, pages, &dedup)?;

    let harvest_result = if config.http_concurrency >= 2 {
        run_harvest_pipelined(
            transport,
            artifact,
            config,
            &mut state,
            &mut budgets,
            &limiter,
            &dedup,
            &mut pages,
            &mut callbacks,
        )
        .await
    } else {
        run_harvest_sequential(
            transport,
            artifact,
            config,
            &mut state,
            &mut budgets,
            &limiter,
            &dedup,
            &mut pages,
            &mut callbacks,
        )
        .await
    };

    if harvest_result.is_err() {
        flush_checkpoint_on_failure(&mut callbacks.checkpoint, &dedup)?;
    } else if callbacks
        .stop_requested
        .is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst))
    {
        flush_checkpoint_on_failure(&mut callbacks.checkpoint, &dedup)?;
    }
    persist_cookies(&mut callbacks, &state);

    harvest_result?;
    finish_harvest(artifact, &dedup)
}

fn flush_checkpoint_on_failure(
    gate: &mut Option<&mut CheckpointGate>,
    dedup: &DashMap<String, Listing>,
) -> Result<(), HttpError> {
    if let Some(checkpoint) = gate {
        checkpoint.flush_now(dedup)?;
        eprintln!(
            "harvest: checkpoint flush ({} unique listings)",
            dedup.len()
        );
    }
    Ok(())
}

async fn run_harvest_sequential(
    transport: HarvestTransport<'_>,
    artifact: &BootstrapArtifact,
    config: &ScrapeConfig,
    state: &mut GraphqlReplayState,
    budgets: &mut HarvestBudgets,
    limiter: &SharedLimiter,
    dedup: &DashMap<String, Listing>,
    pages: &mut u32,
    callbacks: &mut HarvestCallbacks<'_>,
) -> Result<(), HttpError> {
    loop {
        if harvest_should_stop(*pages, config, dedup, state, callbacks.stop_requested) {
            break;
        }

        let _permit = limiter.begin_request().await;
        let body = match fetch_page(&transport, artifact, state).await {
            Ok(body) => body,
            Err(e) => {
                handle_harvest_page_error(e, budgets, config, pages.saturating_add(1))?;
                continue;
            }
        };

        match process_harvest_page(
            ingest_page(artifact, &body, dedup, None),
            &body,
            state,
            pages,
            budgets,
            config,
            &mut callbacks.on_progress,
            dedup,
        )? {
            HarvestPageOutcome::Continue => {}
            HarvestPageOutcome::Stop => break,
            HarvestPageOutcome::IngestFailed => continue,
        }
        if maybe_checkpoint(&mut callbacks.checkpoint, *pages, dedup)? {
            persist_cookies(callbacks, state);
        }
    }
    Ok(())
}

/// Overlap JSON ingest of page N with GraphQL fetch of page N+1 (DESIGN pipeline depth ≥ 2).
async fn run_harvest_pipelined(
    transport: HarvestTransport<'_>,
    artifact: &BootstrapArtifact,
    config: &ScrapeConfig,
    state: &mut GraphqlReplayState,
    budgets: &mut HarvestBudgets,
    limiter: &SharedLimiter,
    dedup: &DashMap<String, Listing>,
    pages: &mut u32,
    callbacks: &mut HarvestCallbacks<'_>,
) -> Result<(), HttpError> {
    if harvest_should_stop(*pages, config, dedup, state, callbacks.stop_requested) {
        return Ok(());
    }

    let mut body = fetch_page_with_retry(
        &transport,
        artifact,
        state,
        budgets,
        config,
        *pages,
        limiter,
    )
    .await?;

    loop {
        if harvest_should_stop(*pages, config, dedup, state, callbacks.stop_requested) {
            break;
        }

        let fetch_permit = limiter.begin_request().await;
        let (fetch_result, ingest_result) = tokio::join!(
            async {
                let body = fetch_page(&transport, artifact, state).await;
                drop(fetch_permit);
                body
            },
            async { ingest_page(artifact, &body, dedup, None) },
        );

        match process_harvest_page(
            ingest_result,
            &body,
            state,
            pages,
            budgets,
            config,
            &mut callbacks.on_progress,
            dedup,
        )? {
            HarvestPageOutcome::Continue => {}
            HarvestPageOutcome::Stop => break,
            HarvestPageOutcome::IngestFailed => {}
        }
        if maybe_checkpoint(&mut callbacks.checkpoint, *pages, dedup)? {
            persist_cookies(callbacks, state);
        }

        if harvest_should_stop(*pages, config, dedup, state, callbacks.stop_requested) {
            break;
        }

        body = match fetch_result {
            Ok(next) => next,
            Err(e) => {
                handle_harvest_page_error(e, budgets, config, pages.saturating_add(1))?;
                fetch_page_with_retry(
                    &transport,
                    artifact,
                    state,
                    budgets,
                    config,
                    *pages,
                    limiter,
                )
                .await?
            }
        };
    }

    if !harvest_should_stop(*pages, config, dedup, state, callbacks.stop_requested) {
        let _ = process_harvest_page(
            ingest_page(artifact, &body, dedup, None),
            &body,
            state,
            pages,
            budgets,
            config,
            &mut callbacks.on_progress,
            dedup,
        )?;
        if maybe_checkpoint(&mut callbacks.checkpoint, *pages, dedup)? {
            persist_cookies(callbacks, state);
        }
    }

    Ok(())
}

enum HarvestPageOutcome {
    Continue,
    Stop,
    IngestFailed,
}

fn harvest_should_stop(
    pages: u32,
    config: &ScrapeConfig,
    dedup: &DashMap<String, Listing>,
    state: &GraphqlReplayState,
    stop_requested: Option<&AtomicBool>,
) -> bool {
    if stop_requested.is_some_and(|f| f.load(Ordering::SeqCst)) {
        return true;
    }
    if let Some(max) = config.max_pages {
        if pages >= max {
            if let Some(f) = stop_requested {
                f.store(true, Ordering::SeqCst);
            }
            return true;
        }
    }
    if dedup.len() >= config.hard_cap as usize {
        if let Some(f) = stop_requested {
            f.store(true, Ordering::SeqCst);
        }
        return true;
    }
    state.next_cursor.as_ref().is_none_or(|c| c.is_empty())
}

fn maybe_checkpoint(
    gate: &mut Option<&mut CheckpointGate>,
    pages: u32,
    dedup: &DashMap<String, Listing>,
) -> Result<bool, HttpError> {
    if let Some(checkpoint) = gate {
        if checkpoint.maybe_checkpoint(pages, dedup)? {
            eprintln!("harvest: checkpoint @ page {pages} ({} unique listings)", dedup.len());
            return Ok(true);
        }
    }
    Ok(false)
}

fn finish_harvest(
    artifact: &BootstrapArtifact,
    dedup: &DashMap<String, Listing>,
) -> Result<ScrapeOutput, HttpError> {
    Ok(scrape_output_from_dedup(&artifact.search_url, dedup))
}

fn process_harvest_page(
    ingest_result: Result<PageIngest, HttpError>,
    body: &str,
    state: &GraphqlReplayState,
    pages: &mut u32,
    budgets: &mut HarvestBudgets,
    config: &ScrapeConfig,
    on_progress: &mut Option<&mut dyn FnMut(HarvestProgress)>,
    dedup: &DashMap<String, Listing>,
) -> Result<HarvestPageOutcome, HttpError> {
    let page = match ingest_result {
        Ok(p) => p,
        Err(e) => {
            handle_harvest_page_error(e, budgets, config, pages.saturating_add(1))?;
            return Ok(HarvestPageOutcome::IngestFailed);
        }
    };
    *pages = pages.saturating_add(1);
    budgets.reset();
    emit_progress(on_progress, *pages, dedup);

    if page.listing_count == 0 && should_break_harvest_after_empty_page(body, state) {
        return Ok(HarvestPageOutcome::Stop);
    }
    if page.added == 0 && state.next_cursor.as_ref().is_none_or(|c| c.is_empty()) {
        return Ok(HarvestPageOutcome::Stop);
    }
    Ok(HarvestPageOutcome::Continue)
}

/// Map fetch/ingest errors to immediate auth exit or budget exhaustion (DESIGN exit 4/5).
fn apply_harvest_error(
    err: HttpError,
    budgets: &mut HarvestBudgets,
    config: &ScrapeConfig,
) -> HttpError {
    match &err {
        HttpError::Auth | HttpError::MissingSpin(_) => return err,
        HttpError::HttpStatus { status, .. } if *status == 429 => {
            budgets.rate_limit_continues = budgets.rate_limit_continues.saturating_add(1);
            if budgets.rate_limit_continues >= HARVEST_RATE_LIMIT_CONTINUE_CAP {
                return HttpError::RateLimitCapExceeded {
                    continues: budgets.rate_limit_continues,
                    limit: HARVEST_RATE_LIMIT_CONTINUE_CAP,
                };
            }
            return err;
        }
        HttpError::HttpStatus { status, .. } if *status >= 500 => {
            budgets.five_xx = budgets.five_xx.saturating_add(1);
            if budgets.five_xx >= config.http_5xx_budget {
                return HttpError::ServerExhausted {
                    five_xx: budgets.five_xx,
                    limit: config.http_5xx_budget,
                };
            }
        }
        _ => {
            budgets.errors = budgets.errors.saturating_add(1);
            if budgets.errors >= config.http_error_budget {
                return HttpError::ErrorBudget {
                    errors: budgets.errors,
                    limit: config.http_error_budget,
                };
            }
        }
    }
    err
}

/// Apply budget rules; continue harvest unless auth, spin, or a budget is exhausted.
fn handle_harvest_page_error(
    err: HttpError,
    budgets: &mut HarvestBudgets,
    config: &ScrapeConfig,
    next_page: u32,
) -> Result<(), HttpError> {
    if std::env::var_os("SCRAPE_DEBUG_HTTP").is_some() {
        if let Some(detail) = err.debug_detail() {
            eprintln!("SCRAPE_DEBUG_HTTP: page {next_page} error detail: {detail}");
        }
    }
    let mapped = apply_harvest_error(err, budgets, config);
    match &mapped {
        HttpError::Auth | HttpError::MissingSpin(_) => Err(mapped),
        HttpError::ErrorBudget { .. }
        | HttpError::ServerExhausted { .. }
        | HttpError::RateLimitCapExceeded { .. } => Err(mapped),
        _ => {
            log_sub_budget_continue(&mapped, budgets, config, next_page);
            Ok(())
        }
    }
}

/// One-line stderr when a sub-budget failure is tolerated (kind + budget counters only).
fn log_sub_budget_continue(
    err: &HttpError,
    budgets: &HarvestBudgets,
    config: &ScrapeConfig,
    next_page: u32,
) {
    eprintln!(
        "{}",
        err.tolerated_continue_line(next_page, budgets.snapshot(config))
    );
}

async fn fetch_page(
    transport: &HarvestTransport<'_>,
    artifact: &BootstrapArtifact,
    state: &mut GraphqlReplayState,
) -> Result<String, HttpError> {
    match transport {
        HarvestTransport::Http(client) => client.fetch_page(artifact, state).await,
        HarvestTransport::Fixture(fixture) => fixture.fetch_page(artifact, state).await,
        HarvestTransport::Mock(mock) => mock.fetch_page(artifact, state).await,
    }
}

/// Retry page fetch after sub-budget errors (matches sequential harvest `continue` behavior).
async fn fetch_page_with_retry(
    transport: &HarvestTransport<'_>,
    artifact: &BootstrapArtifact,
    state: &mut GraphqlReplayState,
    budgets: &mut HarvestBudgets,
    config: &ScrapeConfig,
    pages: u32,
    limiter: &SharedLimiter,
) -> Result<String, HttpError> {
    loop {
        let _permit = limiter.begin_request().await;
        match fetch_page(transport, artifact, state).await {
            Ok(body) => return Ok(body),
            Err(e) => {
                handle_harvest_page_error(e, budgets, config, pages.saturating_add(1))?;
            }
        }
    }
}

fn validate_page1_listing_count(
    artifact: &BootstrapArtifact,
    unique_listings: usize,
) -> Result<(), HttpError> {
    if !artifact_requires_live_replay(artifact) {
        return Ok(());
    }
    let expected = artifact.page1_listing_count as usize;
    if unique_listings != expected {
        return Err(HttpError::Build(format!(
            "page1 listing count mismatch: artifact page1ListingCount is {expected}, parsed {unique_listings} unique listings from response_page1"
        )));
    }
    Ok(())
}

fn ingest_page(
    artifact: &BootstrapArtifact,
    body: &str,
    dedup: &DashMap<String, Listing>,
    state: Option<&mut GraphqlReplayState>,
) -> Result<PageIngest, HttpError> {
    if let Some(state) = state {
        state.apply_response(artifact, body)?;
    }
    let listings = parse_listings_from_response(body, &artifact.listing_json_paths)
        .map_err(HttpError::Build)?;
    let listing_count = listings.len();
    let mut added = 0usize;
    for listing in listings {
        if dedup.insert(listing.id.clone(), listing).is_none() {
            added += 1;
        }
    }
    Ok(PageIngest {
        added,
        listing_count,
    })
}

/// Stop on empty terminal pages; continue when probing session expiry (empty + `is_final` false).
fn should_break_harvest_after_empty_page(body: &str, state: &GraphqlReplayState) -> bool {
    if response_has_listing_edges(body) {
        return false;
    }
    if extensions_is_final_false(body)
        && state.consecutive_empty_non_final < SESSION_EXPIRED_EMPTY_STREAK
        && state.next_cursor.as_ref().is_some_and(|c| !c.is_empty())
    {
        return false;
    }
    true
}

fn emit_progress(
    on_progress: &mut Option<&mut dyn FnMut(HarvestProgress)>,
    pages: u32,
    dedup: &DashMap<String, Listing>,
) {
    if let Some(cb) = on_progress {
        cb(HarvestProgress {
            pages,
            unique_listings: dedup.len(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::artifact::{artifact_from_fixtures, BootstrapArtifact};
    use crate::bootstrap::graphql_parse::{
        is_fixture_redacted_placeholder, redact_graphql_response_body, LEGACY_UNIFORM_LISTING_ID,
        REDACTED_DOC_ID,
    };
    use crate::http::graphql::{ensure_live_replay_tokens, validate_page1_matches_artifact};
    use std::path::PathBuf;

    fn graphql_fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graphql")
    }

    fn operator_artifact() -> BootstrapArtifact {
        let post = std::fs::read_to_string(graphql_fixtures().join("request_post.txt")).unwrap();
        let response =
            std::fs::read_to_string(graphql_fixtures().join("response_page1.json")).unwrap();
        let mut artifact = artifact_from_fixtures(
            "https://www.facebook.com/marketplace/103095296397919/search?query=dewalt",
            &post,
            &response,
        )
        .unwrap();
        artifact.doc_id = "12345678901234567".into();
        artifact.session_bundle.fb_dtsg = Some("live-fb-dtsg-token".into());
        artifact.session_bundle.lsd = Some("live-lsd-token".into());
        artifact.session_bundle.end_cursor = Some("CURSOR_PAGE1_LIVE".into());
        artifact.session_bundle.spin_r = Some("SPIN_R_PAGE1".into());
        artifact.session_bundle.spin_t = Some("SPIN_T_PAGE1".into());
        artifact.session_bundle.cookies = [
            ("c_user".into(), "100001".into()),
            ("xs".into(), "session-xs-value".into()),
        ]
        .into_iter()
        .collect();
        artifact
    }

    fn page1_body() -> String {
        std::fs::read_to_string(graphql_fixtures().join("response_page1.json")).unwrap()
    }

    fn test_scrape_config() -> ScrapeConfig {
        ScrapeConfig {
            hard_cap: 10_000,
            max_pages: Some(10),
            use_search_template: false,
            min_run_ms: 0,
            settle_ms: 10_000,
            checkpoint_every: 8,
            checkpoint_every_listings: None,
            http_concurrency: 1,
            http_max_rps: 10,
            bootstrap_timeout_ms: 30_000,
            http_error_budget: 10,
            http_5xx_budget: 5,
            poll_ms: 1000,
            price_buckets: Vec::new(),
            parallel_max: 4,
            bootstrap_parallel_max: 1,
            parallel_http_max: 1,
        }
    }

    #[test]
    fn redacted_page1_listings_dedup_per_edge() {
        let artifact = operator_artifact();
        let page1_live = page1_body();
        let page1 = redact_graphql_response_body(&page1_live).unwrap();
        let dedup = DashMap::new();
        ingest_page(&artifact, &page1, &dedup, None).unwrap();
        assert_eq!(
            dedup.len(),
            artifact.page1_listing_count as usize,
            "each redacted listing id must dedup separately"
        );
    }

    #[test]
    fn page1_ingest_leaves_next_req_2_for_first_harvest_post() {
        let mut artifact = operator_artifact();
        artifact.session_bundle.spin_r = Some("SPIN_R_PAGE1".into());
        artifact.session_bundle.spin_t = Some("SPIN_T_PAGE1".into());
        let page1 = page1_body();
        let mut state = crate::http::graphql::GraphqlReplayState::from_artifact(&artifact).unwrap();
        state.supplement_from_page1_body(&artifact, &page1).unwrap();
        let dedup = DashMap::new();
        ingest_page(&artifact, &page1, &dedup, None).unwrap();
        assert_eq!(state.next_req, 2);
        let built = crate::http::graphql::build_graphql_request(&artifact, &state).unwrap();
        let fields = crate::bootstrap::graphql_parse::parse_urlencoded_post(&built.body);
        assert_eq!(fields.get("__req").map(String::as_str), Some("2"));
    }

    #[tokio::test]
    async fn committed_fixture_artifact_replays_three_pages_via_cli_path() {
        let post = std::fs::read_to_string(graphql_fixtures().join("request_post.txt")).unwrap();
        let page1 = page1_body();
        let artifact = artifact_from_fixtures(
            "https://www.facebook.com/marketplace/103095296397919/search?query=dewalt",
            &post,
            &page1,
        )
        .unwrap();
        let fixture = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();
        let config = test_scrape_config();
        let output = run_harvest(
            HarvestTransport::Fixture(&fixture),
            &artifact,
            &config,
            &page1,
            None,
        )
        .await
        .expect("fixture harvest");
        assert_eq!(output.count, 6);
    }

    #[tokio::test]
    async fn fixture_replay_harvests_three_plus_pages() {
        let artifact = operator_artifact();
        let fixture = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();
        let config = test_scrape_config();
        let mut pages_seen = Vec::new();
        let output = run_harvest(
            HarvestTransport::Fixture(&fixture),
            &artifact,
            &config,
            &page1_body(),
            Some(&mut |p: HarvestProgress| pages_seen.push(p.pages)),
        )
        .await
        .expect("harvest");
        assert!(pages_seen.len() >= 3);
        assert_eq!(pages_seen.last().copied(), Some(3));
        assert_eq!(output.count, 6, "fixture pages 1–3 yield six unique ids");
        assert_eq!(output.query, "dewalt");
        assert_eq!(output.location, "103095296397919");
        let ids: std::collections::HashSet<_> = output.listings.iter().map(|l| &l.id).collect();
        assert_eq!(ids.len(), 6);
    }

    #[test]
    fn redacted_artifact_uses_fixture_replay_eligibility() {
        let artifact = operator_artifact();
        assert!(!is_fixture_redacted_placeholder(&artifact.doc_id));
        let mut redacted = artifact;
        redacted.doc_id = REDACTED_DOC_ID.into();
        assert!(is_fixture_redacted_placeholder(&redacted.doc_id));
    }

    #[tokio::test]
    async fn harvest_stops_when_shared_stop_already_set() {
        let artifact = operator_artifact();
        let dedup: Arc<DashMap<String, Listing>> = Arc::new(DashMap::new());
        let limiter = SharedLimiter::from_max_rps(1000);
        let stop = Arc::new(AtomicBool::new(true));
        let fixture = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();
        let output = run_harvest_shared(
            HarvestTransport::Fixture(&fixture),
            &artifact,
            &test_scrape_config(),
            &page1_body(),
            HarvestCallbacks {
                stop_requested: Some(stop.as_ref()),
                ..HarvestCallbacks::default()
            },
            dedup,
            limiter,
        )
        .await
        .expect("stop before page 2");
        assert_eq!(
            output.count, artifact.page1_listing_count as usize,
            "shared stop must halt before fetching page 2+"
        );
    }

    #[tokio::test]
    async fn hard_cap_sets_shared_stop_flag() {
        let artifact = operator_artifact();
        let dedup: Arc<DashMap<String, Listing>> = Arc::new(DashMap::new());
        let limiter = SharedLimiter::from_max_rps(1000);
        let stop = Arc::new(AtomicBool::new(false));
        let mut config = test_scrape_config();
        config.hard_cap = 2;
        let fixture = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();
        run_harvest_shared(
            HarvestTransport::Fixture(&fixture),
            &artifact,
            &config,
            &page1_body(),
            HarvestCallbacks {
                stop_requested: Some(stop.as_ref()),
                ..HarvestCallbacks::default()
            },
            Arc::clone(&dedup),
            limiter,
        )
        .await
        .expect("hard cap harvest");
        assert!(
            stop.load(Ordering::SeqCst),
            "global hard_cap must set shared stop for sibling slices"
        );
        assert!(dedup.len() <= config.hard_cap as usize);
    }

    #[tokio::test]
    async fn parallel_auth_failure_sets_stop_before_sibling_fetches_page2() {
        let artifact = operator_artifact();
        let dedup: Arc<DashMap<String, Listing>> = Arc::new(DashMap::new());
        let limiter = SharedLimiter::from_max_rps(1000);
        let stop = Arc::new(AtomicBool::new(false));
        let config = test_scrape_config();

        let mock_fail = MockHarvestClient::new(vec![Err(HttpError::Auth)]);
        let fail_result = run_harvest_shared(
            HarvestTransport::Mock(&mock_fail),
            &artifact,
            &config,
            &page1_body(),
            HarvestCallbacks {
                stop_requested: Some(stop.as_ref()),
                ..HarvestCallbacks::default()
            },
            Arc::clone(&dedup),
            limiter.clone(),
        )
        .await;
        assert!(fail_result.is_err());
        stop.store(true, Ordering::SeqCst);

        let fixture = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();
        let sibling = run_harvest_shared(
            HarvestTransport::Fixture(&fixture),
            &artifact,
            &config,
            &page1_body(),
            HarvestCallbacks {
                stop_requested: Some(stop.as_ref()),
                ..HarvestCallbacks::default()
            },
            dedup,
            limiter,
        )
        .await
        .expect("sibling with stop set");
        assert_eq!(
            sibling.count, artifact.page1_listing_count as usize,
            "sibling slice must not fetch page 2+ after shared stop"
        );
    }

    #[tokio::test]
    async fn parallel_slices_share_one_dedup_and_limiter() {
        let artifact = operator_artifact();
        let dedup: Arc<DashMap<String, Listing>> = Arc::new(DashMap::new());
        let limiter = SharedLimiter::from_max_rps(1000);
        let config = test_scrape_config();

        let fixture_a = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();
        let fixture_b = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();

        let page1 = page1_body();
        let slice_a = run_harvest_shared(
            HarvestTransport::Fixture(&fixture_a),
            &artifact,
            &config,
            &page1,
            HarvestCallbacks::default(),
            Arc::clone(&dedup),
            limiter.clone(),
        );
        let slice_b = run_harvest_shared(
            HarvestTransport::Fixture(&fixture_b),
            &artifact,
            &config,
            &page1,
            HarvestCallbacks::default(),
            Arc::clone(&dedup),
            limiter.clone(),
        );
        let (ra, rb) = tokio::join!(slice_a, slice_b);
        ra.expect("slice a");
        rb.expect("slice b");
        assert_eq!(
            dedup.len(),
            6,
            "two slices over identical fixtures must merge+dedup into one shared map"
        );
    }

    #[tokio::test]
    async fn harvest_auth_error_maps_to_exit_3() {
        let artifact = operator_artifact();
        let mock = MockHarvestClient::new(vec![Err(HttpError::Auth)]);
        let config = test_scrape_config();
        let err = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 3);
    }

    #[tokio::test]
    async fn harvest_5xx_budget_maps_to_exit_5() {
        let artifact = operator_artifact();
        let mock = MockHarvestClient::new(vec![Err(HttpError::HttpStatus {
            status: 502,
            detail: "bad gateway".into(),
        })]);
        let mut config = test_scrape_config();
        config.http_5xx_budget = 1;
        let err = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 5);
        assert!(matches!(
            err,
            HttpError::ServerExhausted {
                five_xx: 1,
                limit: 1
            }
        ));
    }

    #[tokio::test]
    async fn harvest_error_budget_maps_to_exit_4() {
        let artifact = operator_artifact();
        let mock = MockHarvestClient::new(vec![Err(HttpError::Build(
            "simulated transport failure".into(),
        ))]);
        let mut config = test_scrape_config();
        config.http_error_budget = 1;
        let err = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(
            err,
            HttpError::ErrorBudget {
                errors: 1,
                limit: 1
            }
        ));
    }

    #[tokio::test]
    async fn harvest_tolerates_three_consecutive_5xx_under_budget() {
        let artifact = operator_artifact();
        let page2 =
            std::fs::read_to_string(graphql_fixtures().join("response_page2.json")).unwrap();
        let mock = MockHarvestClient::new(vec![
            Err(HttpError::HttpStatus {
                status: 503,
                detail: "unavailable".into(),
            }),
            Err(HttpError::HttpStatus {
                status: 503,
                detail: "unavailable".into(),
            }),
            Err(HttpError::HttpStatus {
                status: 503,
                detail: "unavailable".into(),
            }),
            Ok(page2),
        ]);
        let mut config = test_scrape_config();
        config.http_5xx_budget = 5;
        config.max_pages = Some(2);
        let output = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .expect("harvest continues after sub-budget 5xx");
        assert!(
            output.count > artifact.page1_listing_count as usize,
            "page 2 should append listings after tolerated 5xx"
        );
    }

    #[tokio::test]
    async fn pipelined_harvest_retries_prefetch_fetch_after_tolerated_5xx() {
        let artifact = operator_artifact();
        let page2 =
            std::fs::read_to_string(graphql_fixtures().join("response_page2.json")).unwrap();
        let mut page3 =
            std::fs::read_to_string(graphql_fixtures().join("response_page3.json")).unwrap();
        page3 = page3.replace("\"has_next_page\": false", "\"has_next_page\": true");
        page3 = page3.replace("\"end_cursor\": \"\"", "\"end_cursor\": \"CURSOR_AFTER_PAGE3\"");
        let mock = MockHarvestClient::new(vec![
            Ok(page2),
            Err(HttpError::HttpStatus {
                status: 503,
                detail: "unavailable".into(),
            }),
            Ok(page3),
        ]);
        let mut config = test_scrape_config();
        config.http_concurrency = 2;
        config.http_5xx_budget = 5;
        config.max_pages = Some(3);
        let output = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .expect("pipelined prefetch 5xx must retry, not stop early");
        assert_eq!(output.count, 6, "pages 1–3 fixture ids");
    }

    fn empty_non_final_harvest_body(cursor: &str) -> String {
        serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": cursor
                        }
                    }
                }
            },
            "extensions": {
                "is_final": false,
                "__spin_r": "SPIN_R_PAGE2",
                "__spin_t": "SPIN_T_PAGE2"
            }
        })
        .to_string()
    }

    #[tokio::test]
    async fn harvest_session_expiry_exit_3_after_two_empty_non_final() {
        let artifact = operator_artifact();
        let empty = empty_non_final_harvest_body("CURSOR_STALE_A");
        let mock = MockHarvestClient::new(vec![Ok(empty.clone()), Ok(empty)]);
        let err = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &test_scrape_config(),
            &page1_body(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(matches!(err, HttpError::Auth));
    }

    #[tokio::test]
    async fn harvest_continues_after_first_empty_non_final_then_page2() {
        let artifact = operator_artifact();
        let page2 =
            std::fs::read_to_string(graphql_fixtures().join("response_page2.json")).unwrap();
        let mock = MockHarvestClient::new(vec![
            Ok(empty_non_final_harvest_body("CURSOR_PROBE")),
            Ok(page2),
        ]);
        let mut config = test_scrape_config();
        config.max_pages = Some(3);
        let output = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .expect("first empty non-final must not stop harvest");
        assert!(output.count > artifact.page1_listing_count as usize);
    }

    #[tokio::test]
    async fn harvest_page1_html_login_maps_to_exit_3() {
        let artifact = operator_artifact();
        let html = "<html><body>Please login to Facebook checkpoint</body></html>";
        let err = run_harvest(
            HarvestTransport::Mock(&MockHarvestClient::new(vec![])),
            &artifact,
            &test_scrape_config(),
            html,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(matches!(err, HttpError::Auth));
    }

    #[tokio::test]
    async fn harvest_tolerates_429_under_continue_cap() {
        let artifact = operator_artifact();
        let page2 =
            std::fs::read_to_string(graphql_fixtures().join("response_page2.json")).unwrap();
        let mut responses: Vec<Result<String, HttpError>> = (0..31)
            .map(|_| {
                Err(HttpError::HttpStatus {
                    status: 429,
                    detail: "rate limited".into(),
                })
            })
            .collect();
        responses.push(Ok(page2));
        let mock = MockHarvestClient::new(responses);
        let mut config = test_scrape_config();
        config.max_pages = Some(2);
        let output = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .expect("31 tolerated 429s then success");
        assert!(output.count > artifact.page1_listing_count as usize);
    }

    #[test]
    fn harvest_budgets_reset_clears_streak_counters() {
        let mut budgets = HarvestBudgets {
            errors: 2,
            five_xx: 4,
            rate_limit_continues: 7,
        };
        budgets.reset();
        assert_eq!(budgets.errors, 0);
        assert_eq!(budgets.five_xx, 0);
        assert_eq!(budgets.rate_limit_continues, 0);
    }

    #[test]
    fn apply_harvest_error_consecutive_streak_resets_after_success() {
        let mut budgets = HarvestBudgets::default();
        let mut config = test_scrape_config();
        config.http_error_budget = 3;
        let _ = apply_harvest_error(HttpError::Build("first".into()), &mut budgets, &config);
        assert_eq!(budgets.errors, 1);
        budgets.reset();
        let _ = apply_harvest_error(HttpError::Build("second".into()), &mut budgets, &config);
        assert_eq!(budgets.errors, 1);
        let err = apply_harvest_error(HttpError::Build("third".into()), &mut budgets, &config);
        assert_eq!(budgets.errors, 2);
        assert!(matches!(err, HttpError::Build(_)));
    }

    #[tokio::test]
    async fn harvest_fail_success_fail_does_not_exhaust_error_budget() {
        let artifact = operator_artifact();
        let page2 =
            std::fs::read_to_string(graphql_fixtures().join("response_page2.json")).unwrap();
        let page3 =
            std::fs::read_to_string(graphql_fixtures().join("response_page3.json")).unwrap();
        let mock = MockHarvestClient::new(vec![
            Err(HttpError::Build("streak page2 fetch".into())),
            Ok(page2),
            Err(HttpError::Build("streak page3 fetch".into())),
            Ok(page3),
        ]);
        let mut config = test_scrape_config();
        config.http_error_budget = 3;
        let output = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .expect("fail-success-fail streak must not exhaust budget of 3 alone");
        assert_eq!(output.count, 6);
    }

    #[tokio::test]
    async fn harvest_mixed_5xx_and_build_errors_hit_5xx_budget_first() {
        let artifact = operator_artifact();
        let mock = MockHarvestClient::new(vec![
            Err(HttpError::HttpStatus {
                status: 502,
                detail: "bad gateway".into(),
            }),
            Err(HttpError::Build("transport".into())),
            Err(HttpError::HttpStatus {
                status: 503,
                detail: "unavailable".into(),
            }),
        ]);
        let mut config = test_scrape_config();
        config.http_5xx_budget = 2;
        config.http_error_budget = 10;
        let err = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 5);
        assert!(matches!(
            err,
            HttpError::ServerExhausted {
                five_xx: 2,
                limit: 2
            }
        ));
    }

    #[test]
    fn apply_harvest_error_mixed_counters_5xx_budget_precedence() {
        let mut budgets = HarvestBudgets::default();
        let mut config = test_scrape_config();
        config.http_5xx_budget = 2;
        config.http_error_budget = 10;
        let _ = apply_harvest_error(
            HttpError::HttpStatus {
                status: 502,
                detail: "a".into(),
            },
            &mut budgets,
            &config,
        );
        let _ = apply_harvest_error(HttpError::Build("b".into()), &mut budgets, &config);
        assert_eq!(budgets.five_xx, 1);
        assert_eq!(budgets.errors, 1);
        let err = apply_harvest_error(
            HttpError::HttpStatus {
                status: 503,
                detail: "c".into(),
            },
            &mut budgets,
            &config,
        );
        assert!(matches!(
            err,
            HttpError::ServerExhausted {
                five_xx: 2,
                limit: 2
            }
        ));
    }

    #[tokio::test]
    async fn harvest_three_build_errors_exhaust_error_budget() {
        let artifact = operator_artifact();
        let mock = MockHarvestClient::new(vec![
            Err(HttpError::Build("page2 failure".into())),
            Err(HttpError::Build("page3 failure".into())),
            Err(HttpError::Build("page4 failure".into())),
        ]);
        let mut config = test_scrape_config();
        config.http_error_budget = 3;
        let err = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(
            err,
            HttpError::ErrorBudget {
                errors: 3,
                limit: 3
            }
        ));
    }

    #[tokio::test]
    async fn harvest_accepts_fully_redacted_page1_with_live_artifact() {
        let artifact = operator_artifact();
        let page1 = redact_graphql_response_body(&page1_body()).unwrap();
        validate_page1_matches_artifact(&artifact, &page1).expect("validate");
        let mut state = crate::http::graphql::GraphqlReplayState::from_artifact(&artifact).unwrap();
        state.supplement_from_page1_body(&artifact, &page1).unwrap();
        ensure_live_replay_tokens(&artifact, &state).expect("live tokens from artifact");
        let fixture = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();
        let output = run_harvest(
            HarvestTransport::Fixture(&fixture),
            &artifact,
            &test_scrape_config(),
            &page1,
            None,
        )
        .await
        .expect("redacted page-1 harvest");
        assert_eq!(output.count, 6);
    }

    #[tokio::test]
    async fn harvest_fails_exit_4_on_page1_listing_count_mismatch() {
        let mut artifact = operator_artifact();
        artifact.page1_listing_count = 99;
        let err = run_harvest(
            HarvestTransport::Mock(&MockHarvestClient::new(vec![])),
            &artifact,
            &test_scrape_config(),
            &page1_body(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(
            err,
            HttpError::Build(ref m) if m.contains("listing count mismatch")
        ));
    }

    #[tokio::test]
    async fn harvest_fails_exit_4_on_page1_spin_r_mismatch() {
        let artifact = operator_artifact();
        let page1 = page1_body().replace("REDACTED_SPIN_R", "SPIN_R_MISMATCH_LIVE");
        let err = run_harvest(
            HarvestTransport::Mock(&MockHarvestClient::new(vec![])),
            &artifact,
            &test_scrape_config(),
            &page1,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(err, HttpError::Build(ref m) if m.contains("__spin_r mismatch")));
    }

    #[tokio::test]
    async fn harvest_fails_exit_4_on_page1_spin_t_mismatch() {
        let artifact = operator_artifact();
        let page1 = page1_body().replace("REDACTED_SPIN_T", "SPIN_T_MISMATCH_LIVE");
        let err = run_harvest(
            HarvestTransport::Mock(&MockHarvestClient::new(vec![])),
            &artifact,
            &test_scrape_config(),
            &page1,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(err, HttpError::Build(ref m) if m.contains("__spin_t mismatch")));
    }

    #[tokio::test]
    async fn harvest_fails_exit_4_on_page1_cursor_mismatch() {
        let artifact = operator_artifact();
        let page1 = page1_body().replace("REDACTED_CURSOR_PAGE1", "CURSOR_MISMATCH_LIVE");
        let err = run_harvest(
            HarvestTransport::Mock(&MockHarvestClient::new(vec![])),
            &artifact,
            &test_scrape_config(),
            &page1,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(err, HttpError::Build(ref m) if m.contains("end_cursor mismatch")));
    }

    #[tokio::test]
    async fn harvest_fails_exit_4_on_collapsed_legacy_listing_ids() {
        let artifact = operator_artifact();
        let page1 = page1_body()
            .replace("112233445566778", LEGACY_UNIFORM_LISTING_ID)
            .replace("998877665544332", LEGACY_UNIFORM_LISTING_ID);
        let err = run_harvest(
            HarvestTransport::Mock(&MockHarvestClient::new(vec![])),
            &artifact,
            &test_scrape_config(),
            &page1,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(
            err,
            HttpError::Build(ref m) if m.contains("legacy REDACTED_LISTING_ID")
        ));
    }

    #[test]
    fn apply_harvest_error_5xx_increments_five_xx_not_error_counter() {
        let mut budgets = HarvestBudgets::default();
        let config = test_scrape_config();
        let err = apply_harvest_error(
            HttpError::HttpStatus {
                status: 503,
                detail: "unavailable".into(),
            },
            &mut budgets,
            &config,
        );
        assert_eq!(budgets.five_xx, 1);
        assert_eq!(budgets.errors, 0);
        assert!(matches!(err, HttpError::HttpStatus { status: 503, .. }));
    }

    #[test]
    fn apply_harvest_error_accumulates_5xx_until_server_exhausted() {
        let mut budgets = HarvestBudgets::default();
        let mut config = test_scrape_config();
        config.http_5xx_budget = 3;
        for _ in 0..2 {
            let err = apply_harvest_error(
                HttpError::HttpStatus {
                    status: 502,
                    detail: "bad gateway".into(),
                },
                &mut budgets,
                &config,
            );
            assert!(matches!(err, HttpError::HttpStatus { status: 502, .. }));
        }
        assert_eq!(budgets.five_xx, 2);
        let err = apply_harvest_error(
            HttpError::HttpStatus {
                status: 502,
                detail: "bad gateway".into(),
            },
            &mut budgets,
            &config,
        );
        assert_eq!(budgets.five_xx, 3);
        assert!(matches!(
            err,
            HttpError::ServerExhausted {
                five_xx: 3,
                limit: 3
            }
        ));
    }

    #[test]
    fn apply_harvest_error_auth_does_not_increment_budgets() {
        let mut budgets = HarvestBudgets::default();
        let config = test_scrape_config();
        let err = apply_harvest_error(HttpError::Auth, &mut budgets, &config);
        assert!(matches!(err, HttpError::Auth));
        assert_eq!(budgets.five_xx, 0);
        assert_eq!(budgets.errors, 0);
        let err = apply_harvest_error(HttpError::MissingSpin("spin".into()), &mut budgets, &config);
        assert!(matches!(err, HttpError::MissingSpin(_)));
        assert_eq!(budgets.five_xx, 0);
        assert_eq!(budgets.errors, 0);
    }

    #[test]
    fn apply_harvest_error_429_does_not_increment_error_or_5xx_budgets() {
        let mut budgets = HarvestBudgets::default();
        let config = test_scrape_config();
        let err = apply_harvest_error(
            HttpError::HttpStatus {
                status: 429,
                detail: "rate limited".into(),
            },
            &mut budgets,
            &config,
        );
        assert!(matches!(err, HttpError::HttpStatus { status: 429, .. }));
        assert_eq!(budgets.five_xx, 0);
        assert_eq!(budgets.errors, 0);
        assert_eq!(budgets.rate_limit_continues, 1);
    }

    #[test]
    fn apply_harvest_error_429_cap_maps_to_rate_limit_cap_exceeded() {
        let mut budgets = HarvestBudgets::default();
        let config = test_scrape_config();
        for _ in 0..HARVEST_RATE_LIMIT_CONTINUE_CAP - 1 {
            apply_harvest_error(
                HttpError::HttpStatus {
                    status: 429,
                    detail: "rate limited".into(),
                },
                &mut budgets,
                &config,
            );
        }
        let err = apply_harvest_error(
            HttpError::HttpStatus {
                status: 429,
                detail: "rate limited".into(),
            },
            &mut budgets,
            &config,
        );
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(
            err,
            HttpError::RateLimitCapExceeded {
                continues: HARVEST_RATE_LIMIT_CONTINUE_CAP,
                limit: HARVEST_RATE_LIMIT_CONTINUE_CAP
            }
        ));
    }

    #[tokio::test]
    async fn harvest_rate_limit_cap_aborts_run_harvest_exit_4() {
        let artifact = operator_artifact();
        let responses: Vec<Result<String, HttpError>> = (0..HARVEST_RATE_LIMIT_CONTINUE_CAP + 1)
            .map(|_| {
                Err(HttpError::HttpStatus {
                    status: 429,
                    detail: "rate limited".into(),
                })
            })
            .collect();
        let mock = MockHarvestClient::new(responses);
        let err = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &test_scrape_config(),
            &page1_body(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(
            err,
            HttpError::RateLimitCapExceeded {
                continues: HARVEST_RATE_LIMIT_CONTINUE_CAP,
                limit: HARVEST_RATE_LIMIT_CONTINUE_CAP
            }
        ));
        let msg = err.operator_message();
        assert!(msg.contains("32/32"));
        assert!(!msg.contains("rate limited"));
    }

    #[test]
    fn apply_harvest_error_build_increments_error_counter() {
        let mut budgets = HarvestBudgets::default();
        let mut config = test_scrape_config();
        config.http_error_budget = 2;
        let err = apply_harvest_error(
            HttpError::Build("simulated ingest parse failure".into()),
            &mut budgets,
            &config,
        );
        assert_eq!(budgets.errors, 1);
        assert!(matches!(err, HttpError::Build(_)));
        let err = apply_harvest_error(
            HttpError::Build("second failure".into()),
            &mut budgets,
            &config,
        );
        assert_eq!(budgets.errors, 2);
        assert!(matches!(
            err,
            HttpError::ErrorBudget {
                errors: 2,
                limit: 2
            }
        ));
    }

    #[tokio::test]
    async fn harvest_loop_ingest_failure_counts_toward_error_budget() {
        let artifact = operator_artifact();
        // commerce_search edges are scoped for count but artifact paths target marketplace_search.
        let commerce_mismatch = serde_json::json!({
            "data": {
                "commerce_search": {
                    "feed_units": {
                        "edges": [{
                            "node": {
                                "listing": {
                                    "id": "112233445566778",
                                    "marketplace_listing_title": "Mismatch path item"
                                }
                            }
                        }],
                        "page_info": {
                            "has_next_page": false,
                            "end_cursor": ""
                        }
                    }
                }
            },
            "extensions": {
                "__spin_r": "SPIN_R_PAGE2",
                "__spin_t": "SPIN_T_PAGE2"
            }
        })
        .to_string();
        let mock = MockHarvestClient::new(vec![Ok(commerce_mismatch)]);
        let mut config = test_scrape_config();
        config.http_error_budget = 1;
        let err = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert!(
            matches!(
                err,
                HttpError::ErrorBudget {
                    errors: 1,
                    limit: 1
                }
            ),
            "page-2+ ingest failure must exhaust SCRAPE_HTTP_ERROR_BUDGET (DESIGN step 4)"
        );
    }

    #[tokio::test]
    async fn harvest_checkpoint_writes_leads_on_page_threshold() {
        let artifact = operator_artifact();
        let fixture = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();
        let mut config = test_scrape_config();
        config.checkpoint_every = 1;
        let dir = tempfile::tempdir().unwrap();
        let mut gate = CheckpointGate::new(
            dir.path().to_path_buf(),
            "leads-test-checkpoint",
            &artifact.search_url,
            &config,
        );
        let paths = gate.paths().clone();
        let output = run_harvest_with_options(
            HarvestTransport::Fixture(&fixture),
            &artifact,
            &config,
            &page1_body(),
            HarvestCallbacks {
                checkpoint: Some(&mut gate),
                ..HarvestCallbacks::default()
            },
        )
        .await
        .expect("fixture harvest with checkpoints");
        assert_eq!(output.count, 6);
        assert!(paths.json.is_file(), "checkpoint should write json");
        assert!(paths.csv.is_file(), "checkpoint should write csv");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.json).unwrap()).unwrap();
        assert_eq!(json.get("count").and_then(|v| v.as_u64()), Some(6));
    }

    #[tokio::test]
    async fn harvest_persists_cookie_jar_to_disk() {
        let artifact = operator_artifact();
        let fixture = FixtureReplayClient::from_files(&[
            graphql_fixtures().join("response_page2.json"),
            graphql_fixtures().join("response_page3.json"),
        ])
        .unwrap();
        let mut config = test_scrape_config();
        config.checkpoint_every = 1;
        let dir = tempfile::tempdir().unwrap();
        let cookies_path = dir.path().join("cookies.json");
        std::fs::write(
            &cookies_path,
            r#"[{"name":"c_user","value":"100001","domain":".facebook.com","path":"/"},
                {"name":"xs","value":"stale-old","domain":".facebook.com","path":"/"}]"#,
        )
        .unwrap();
        let mut sink = CookieSink::new(cookies_path.clone());
        run_harvest_with_options(
            HarvestTransport::Fixture(&fixture),
            &artifact,
            &config,
            &page1_body(),
            HarvestCallbacks {
                cookie_sink: Some(&mut sink),
                ..HarvestCallbacks::default()
            },
        )
        .await
        .expect("harvest with cookie sink");
        let reloaded = crate::session::load_cookies(&cookies_path).unwrap();
        let xs = reloaded.iter().find(|c| c.name == "xs").unwrap();
        assert_eq!(
            xs.value, "session-xs-value",
            "live jar value must overwrite the stale on-disk export"
        );
    }

    #[test]
    fn cookie_sink_skips_persist_when_auth_cookie_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        std::fs::write(
            &path,
            r#"[{"name":"xs","value":"good","domain":".facebook.com","path":"/"},
                {"name":"c_user","value":"1","domain":".facebook.com","path":"/"}]"#,
        )
        .unwrap();
        let mut sink = CookieSink::new(path.clone());
        // Jar after a logout response: auth cookies cleared, only a tracking cookie remains.
        let mut jar = HashMap::new();
        jar.insert("datr".to_string(), "x".to_string());
        sink.persist(&jar);
        let reloaded = crate::session::load_cookies(&path).unwrap();
        assert_eq!(
            reloaded.iter().find(|c| c.name == "xs").unwrap().value,
            "good",
            "a logged-out jar must not clobber a working cookies.json"
        );
    }

    #[tokio::test]
    async fn harvest_auth_error_flushes_checkpoint_before_exit_3() {
        let artifact = operator_artifact();
        let mock = MockHarvestClient::new(vec![Err(HttpError::Auth)]);
        let dir = tempfile::tempdir().unwrap();
        let mut gate = CheckpointGate::new(
            dir.path().to_path_buf(),
            "leads-test-auth-flush",
            &artifact.search_url,
            &test_scrape_config(),
        );
        let paths = gate.paths().clone();
        let err = run_harvest_with_options(
            HarvestTransport::Mock(&mock),
            &artifact,
            &test_scrape_config(),
            &page1_body(),
            HarvestCallbacks {
                checkpoint: Some(&mut gate),
                ..HarvestCallbacks::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(paths.json.is_file());
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.json).unwrap()).unwrap();
        assert_eq!(
            json.get("count").and_then(|v| v.as_u64()),
            Some(artifact.page1_listing_count as u64)
        );
    }

    #[tokio::test]
    async fn harvest_single_5xx_under_budget_continues_harvest() {
        let artifact = operator_artifact();
        let page2 =
            std::fs::read_to_string(graphql_fixtures().join("response_page2.json")).unwrap();
        let mock = MockHarvestClient::new(vec![
            Err(HttpError::HttpStatus {
                status: 503,
                detail: "unavailable".into(),
            }),
            Ok(page2),
        ]);
        let mut config = test_scrape_config();
        config.http_5xx_budget = 5;
        config.max_pages = Some(2);
        let output = run_harvest(
            HarvestTransport::Mock(&mock),
            &artifact,
            &config,
            &page1_body(),
            None,
        )
        .await
        .expect("single sub-budget 5xx must not abort harvest");
        assert!(output.count > artifact.page1_listing_count as usize);
    }
}
