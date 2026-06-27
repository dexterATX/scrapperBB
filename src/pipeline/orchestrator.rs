//! Bootstrap → harvest orchestration (PR10a).

use crate::bootstrap::graphql_parse::{is_fixture_redacted_placeholder, REDACTED_DOC_ID};
use crate::bootstrap::{
    read_json, run_bootstrap_capture, run_bootstrap_capture_in_memory, ArtifactError,
    BootstrapArtifact, BootstrapCapture, CaptureError,
};
use crate::bootstrap::capture::persist_session_cookies;
use crate::config::{AppConfig, ScrapeConfig};
use crate::export::{
    scrape_output_from_dedup, spawn_shutdown_listener, write_leads, CheckpointGate, ExportPaths,
};
use crate::http::client::FacebookGraphqlClient;
use crate::http::HttpError;
use crate::parse::{search_meta_from_url, Listing, ScrapeOutput};
use crate::pipeline::{
    run_harvest_shared, run_harvest_with_options, CookieSink, FixtureReplayClient, HarvestCallbacks,
    HarvestProgress, HarvestTransport, SharedLimiter,
};

use dashmap::DashMap;
use futures::stream::StreamExt;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Notify;

#[derive(Debug, Error)]
pub enum OrchestratorError {
    #[error(transparent)]
    Capture(#[from] CaptureError),
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error(transparent)]
    Http(#[from] HttpError),
}

impl OrchestratorError {
    pub fn exit_code(&self) -> i32 {
        match self {
            OrchestratorError::Capture(e) => e.exit_code(),
            OrchestratorError::Artifact(e) => e.exit_code(),
            OrchestratorError::Http(e) => e.exit_code(),
        }
    }
}

/// Result of a full `scrape "<url>"` run (bootstrap artifact + harvest export).
#[derive(Debug, Clone)]
pub struct FullScrapeResult {
    pub bootstrap_path: PathBuf,
    pub output: ScrapeOutput,
    pub export_paths: ExportPaths,
}

/// Build a harvest progress logger that reports cumulative pages/sec and approximate ms/page.
///
/// `label` lets parallel slices prefix their own line (e.g. `slice 2`). The throttle gap is
/// included in ms/page, so it doubles as a "is the limiter the bottleneck?" signal.
fn harvest_progress_logger(label: &str) -> impl FnMut(HarvestProgress) {
    let label = label.to_string();
    let started = std::time::Instant::now();
    let mut last_instant = started;
    let mut last_pages = 0u32;
    move |p: HarvestProgress| {
        let now = std::time::Instant::now();
        let total_s = now.duration_since(started).as_secs_f64().max(0.001);
        let pages_per_s = p.pages as f64 / total_s;
        let dpages = p.pages.saturating_sub(last_pages);
        let dt = now.duration_since(last_instant).as_secs_f64();
        let per_page_ms = if dpages > 0 {
            (dt * 1000.0) / dpages as f64
        } else {
            0.0
        };
        last_instant = now;
        last_pages = p.pages;
        eprintln!(
            "{label}: page {} | {} listings | {pages_per_s:.1} pages/s | ~{per_page_ms:.0} ms/page",
            p.pages, p.unique_listings
        );
    }
}

/// Apply CLI positional `maxScrolls` / `--max-pages` (maps to `SCRAPE_MAX_PAGES`, not listing cap).
pub fn apply_max_pages_override(scrape: &mut ScrapeConfig, max_pages: Option<u32>) {
    if let Some(n) = max_pages {
        scrape.max_pages = Some(n);
    }
}

/// Mode B search URL (reference-simple or template when `SCRAPE_USE_SEARCH_TEMPLATE=1`).
pub fn build_search_url_from_query_location(
    config: &AppConfig,
    query: &str,
    location: &str,
) -> String {
    let query = query.trim();
    let location = location.trim();
    if config.scrape.use_search_template {
        let encoded = form_urlencode(query);
        let mut url = config
            .search_template
            .replace("{QUERY}", &encoded);
        if let Some(idx) = url.find("/marketplace/") {
            let after = idx + "/marketplace/".len();
            if let Some(slash) = url[after..].find('/') {
                let end = after + slash;
                url.replace_range(after..end, location);
            }
        }
        url
    } else {
        format!(
            "https://www.facebook.com/marketplace/{location}/search?query={}",
            form_urlencode(query)
        )
    }
}

fn form_urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// True when the first positional arg is a full marketplace URL (Mode A).
pub fn is_full_search_url(arg: &str) -> bool {
    let a = arg.trim();
    a.starts_with("http://")
        || a.starts_with("https://")
        || (a.contains("facebook.com") && a.contains("/marketplace/"))
}

/// Derive disjoint price-bucket slice URLs from a base search URL and sorted dollar edges.
///
/// `edges = [0,100,300,600]` yields 4 slices: `minPrice=0&maxPrice=100`, `100&300`, `300&600`,
/// and an open-ended `minPrice=600`. Boundary values overlap by one dollar (e.g. `$100` matches two
/// buckets) so no listing is missed at a seam; the shared dedup removes the duplicates. Returns
/// empty for fewer than 2 edges (caller falls back to a single chain).
pub fn price_bucket_urls(base_url: &str, edges: &[u32]) -> Vec<String> {
    if edges.len() < 2 {
        return Vec::new();
    }
    let sep = if base_url.contains('?') { '&' } else { '?' };
    edges
        .iter()
        .enumerate()
        .map(|(i, &min)| {
            if i + 1 < edges.len() {
                format!("{base_url}{sep}minPrice={min}&maxPrice={}", edges[i + 1])
            } else {
                format!("{base_url}{sep}minPrice={min}")
            }
        })
        .collect()
}

/// Bootstrap via CDP, then HTTP harvest and atomic export.
pub async fn run_full_scrape(
    config: &AppConfig,
    search_url: &str,
    max_pages: Option<u32>,
) -> Result<FullScrapeResult, OrchestratorError> {
    if config.lightpanda_ws.is_none() {
        return Err(CaptureError::NoWs.into());
    }

    let mut scrape = config.scrape.clone();
    apply_max_pages_override(&mut scrape, max_pages);

    eprintln!("scrape: bootstrap {}", search_url);
    let bootstrap_path = run_bootstrap_capture(config, search_url).await?;
    eprintln!("scrape: bootstrap artifact {}", bootstrap_path.display());

    let (output, export_paths) =
        run_harvest_for_artifact_path(config, &scrape, &bootstrap_path).await?;

    write_leads(&output, &export_paths).map_err(|e| {
        HttpError::Build(format!("export write failed: {e}"))
    })?;

    Ok(FullScrapeResult {
        bootstrap_path,
        output,
        export_paths,
    })
}

/// Parallel full scrape: bootstrap K price-bucket slices, harvest them concurrently into one shared
/// dedup under a shared global rate limiter, and merge into a single `leads-*` export.
///
/// Falls back to [`run_full_scrape`] when `SCRAPE_PRICE_BUCKETS` yields no slices.
pub async fn run_full_scrape_parallel(
    config: &AppConfig,
    base_search_url: &str,
    max_pages: Option<u32>,
) -> Result<FullScrapeResult, OrchestratorError> {
    if config.lightpanda_ws.is_none() {
        return Err(CaptureError::NoWs.into());
    }
    let mut scrape = config.scrape.clone();
    apply_max_pages_override(&mut scrape, max_pages);

    let urls = price_bucket_urls(base_search_url, &scrape.price_buckets);
    if urls.is_empty() {
        return run_full_scrape(config, base_search_url, max_pages).await;
    }

    let stop = Arc::new(AtomicBool::new(false));
    spawn_shutdown_listener(Arc::clone(&stop));

    // 1) Bootstrap every slice (bounded concurrency); refresh cookies between sequential sessions.
    eprintln!(
        "scrape: parallel bootstrap of {} price buckets (max {} concurrent)",
        urls.len(),
        scrape.bootstrap_parallel_max
    );
    let captures =
        bootstrap_slices(config, &urls, scrape.bootstrap_parallel_max, Arc::clone(&stop))
            .await?;
    warn_if_buckets_not_partitioning(&captures);

    // 2) Shared aggregation: one dedup, one global rate + in-flight budget, one stop flag.
    let dedup: Arc<DashMap<String, Listing>> = Arc::new(DashMap::new());
    let limiter = SharedLimiter::for_parallel_harvest(scrape.http_max_rps, scrape.parallel_http_max);
    let shared_cookie_sink = config.cookies_persist.then(|| {
        Arc::new(Mutex::new(CookieSink::new(config.cookies_path.clone())))
    });

    let (query, location) = search_meta_from_url(base_search_url);
    let base_name = config.make_base_name(&location, &query);
    let export_paths = ExportPaths::new(
        config.output_dir.join(format!("{base_name}.json")),
        config.output_dir.join(format!("{base_name}.csv")),
    );
    let parallel_max = scrape.parallel_max.max(1);
    eprintln!(
        "harvest: export {} / {} ({} slices, max {} concurrent harvests, max {} in-flight POSTs)",
        export_paths.json.display(),
        export_paths.csv.display(),
        captures.len(),
        parallel_max,
        scrape.parallel_http_max
    );

    // 3) Bounded-concurrency harvest of all slices + a time-based checkpoint coordinator.
    let done = Arc::new(AtomicBool::new(false));
    let notify = Arc::new(Notify::new());

    let captures_for_harvest = captures.clone();
    let harvest_all = {
        let done = Arc::clone(&done);
        let notify = Arc::clone(&notify);
        let dedup = Arc::clone(&dedup);
        let limiter = limiter.clone();
        let stop = Arc::clone(&stop);
        let scrape = scrape.clone();
        let shared_cookie_sink = shared_cookie_sink.clone();
        async move {
            let stagger_ms = parallel_harvest_stagger_ms();
            let use_stagger = parallel_max > 1 && stagger_ms > 0;
            let results: Vec<Result<(), HttpError>> =
                futures::stream::iter(captures_for_harvest.iter().enumerate())
                .map(|(idx, cap)| {
                    let dedup = Arc::clone(&dedup);
                    let limiter = limiter.clone();
                    let stop = Arc::clone(&stop);
                    let mut scrape = scrape.clone();
                    let shared_cookie_sink = shared_cookie_sink.clone();
                    // Pipelined depth per slice fights the global in-flight cap; interleave slices.
                    scrape.http_concurrency = 1;
                    let artifact = cap.artifact.clone();
                    let page1_body = cap.page1_body.clone();
                    let empty_bucket = artifact.page1_listing_count == 0;
                    async move {
                        if stop.load(Ordering::SeqCst) {
                            return Ok(());
                        }
                        if empty_bucket {
                            eprintln!("harvest: slice {idx} skipped (empty price bucket)");
                            return Ok(());
                        }
                        if use_stagger && idx > 0 {
                            tokio::time::sleep(Duration::from_millis(stagger_ms * idx as u64))
                                .await;
                        }
                        if stop.load(Ordering::SeqCst) {
                            return Ok(());
                        }
                        let client = FacebookGraphqlClient::new()?;
                        let mut on_progress = harvest_progress_logger(&format!("slice {idx}"));
                        let result = run_harvest_shared(
                            HarvestTransport::Http(&client),
                            &artifact,
                            &scrape,
                            &page1_body,
                            HarvestCallbacks {
                                on_progress: Some(&mut on_progress),
                                stop_requested: Some(stop.as_ref()),
                                shared_cookie_sink,
                                ..HarvestCallbacks::default()
                            },
                            dedup,
                            limiter,
                        )
                        .await;
                        if result.is_err() {
                            stop.store(true, Ordering::SeqCst);
                        }
                        result.map(|_| ())
                    }
                })
                .buffer_unordered(parallel_max)
                .collect()
                .await;
            done.store(true, Ordering::SeqCst);
            notify.notify_one();
            results
        }
    };
    let coordinator = run_checkpoint_coordinator(
        &dedup,
        &export_paths,
        base_search_url,
        &done,
        &notify,
        checkpoint_secs(),
    );
    let (results, _) = tokio::join!(harvest_all, coordinator);

    // 4) Final merged export (covers the last page of every slice) + one cookie persist.
    let output = scrape_output_from_dedup(base_search_url, &dedup);
    write_leads(&output, &export_paths)
        .map_err(|e| HttpError::Build(format!("export write failed: {e}")))?;
    persist_slice_cookies(
        config,
        &captures,
        &urls,
        scrape.bootstrap_parallel_max,
    );

    let mut fatal: Option<HttpError> = None;
    for r in results {
        if let Err(e) = r {
            if fatal.is_none() {
                fatal = Some(e);
            }
        }
    }
    if let Some(e) = fatal {
        return Err(e.into());
    }

    Ok(FullScrapeResult {
        bootstrap_path: captures
            .last()
            .map(|c| c.path.clone())
            .unwrap_or_default(),
        output,
        export_paths,
    })
}

/// Bootstrap all slice URLs with bounded concurrency, capturing each filtered page 1 in memory.
async fn bootstrap_slices(
    config: &AppConfig,
    urls: &[String],
    max_concurrency: usize,
    stop: Arc<AtomicBool>,
) -> Result<Vec<BootstrapCapture>, OrchestratorError> {
    let max_concurrency = max_concurrency.max(1);
    let refresh_cookies = config.cookies_persist && max_concurrency == 1;
    let mut captures = Vec::with_capacity(urls.len());

    if max_concurrency == 1 {
        for (idx, url) in urls.iter().enumerate() {
            if stop.load(Ordering::SeqCst) {
                eprintln!(
                    "scrape: bootstrap cancelled after {idx}/{} slices (shutdown)",
                    urls.len()
                );
                break;
            }
            let cap = run_bootstrap_capture_in_memory(config, url).await?;
            if refresh_cookies {
                persist_session_cookies(config, &cap.cookies);
            }
            eprintln!(
                "scrape: bootstrap slice {idx} OK ({} listings)",
                cap.artifact.page1_listing_count
            );
            captures.push(cap);
        }
    } else {
        let results: Vec<Result<BootstrapCapture, CaptureError>> =
            futures::stream::iter(urls.iter().enumerate())
                .map(|(idx, url)| {
                    let config = config.clone();
                    let url = url.clone();
                    let stop = Arc::clone(&stop);
                    async move {
                        if stop.load(Ordering::SeqCst) {
                            return Err(CaptureError::CaptureFailed(
                                "bootstrap cancelled (shutdown)".into(),
                            ));
                        }
                        let cap = run_bootstrap_capture_in_memory(&config, &url).await?;
                        eprintln!(
                            "scrape: bootstrap slice {idx} OK ({} listings)",
                            cap.artifact.page1_listing_count
                        );
                        Ok(cap)
                    }
                })
                .buffer_unordered(max_concurrency)
                .collect()
                .await;
        for r in results {
            captures.push(r?);
        }
    }

    Ok(order_captures_by_urls(captures, urls))
}

/// Order bootstrap captures to match the canonical price-bucket URL list (not completion order).
fn order_captures_by_urls(
    mut captures: Vec<BootstrapCapture>,
    urls: &[String],
) -> Vec<BootstrapCapture> {
    let mut ordered = Vec::with_capacity(urls.len());
    for url in urls {
        if let Some(pos) = captures
            .iter()
            .position(|c| c.artifact.search_url == *url)
        {
            ordered.push(captures.remove(pos));
        }
    }
    ordered.extend(captures);
    ordered
}

/// Warn when every bucket reports the same non-zero page-1 count (Facebook may ignore filters).
fn warn_if_buckets_not_partitioning(captures: &[BootstrapCapture]) {
    if captures.len() < 2 {
        return;
    }
    let first = captures[0].artifact.page1_listing_count;
    if first == 0 {
        return;
    }
    if captures
        .iter()
        .all(|c| c.artifact.page1_listing_count == first)
    {
        eprintln!(
            "warning: all {n} price buckets returned identical page1ListingCount ({count}); \
             Facebook may be ignoring minPrice/maxPrice — remove SCRAPE_PRICE_BUCKETS if counts \
             do not partition (see README)",
            n = captures.len(),
            count = first
        );
    }
}

/// Periodically flush the shared dedup to `leads-*` until harvests signal completion.
async fn run_checkpoint_coordinator(
    dedup: &DashMap<String, Listing>,
    paths: &ExportPaths,
    search_url: &str,
    done: &AtomicBool,
    notify: &Notify,
    every_secs: u64,
) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(every_secs)) => {}
            _ = notify.notified() => break,
        }
        if done.load(Ordering::SeqCst) {
            break;
        }
        let output = scrape_output_from_dedup(search_url, dedup);
        match write_leads(&output, paths) {
            Ok(()) => eprintln!("harvest: checkpoint ({} unique listings)", dedup.len()),
            Err(e) => eprintln!("warning: parallel checkpoint write failed: {e}"),
        }
    }
}

/// Persist bootstrap cookies after parallel harvest when concurrent bootstraps ran.
///
/// Sequential bootstrap (`SCRAPE_BOOTSTRAP_PARALLEL_MAX=1`) already calls
/// `persist_session_cookies` per slice; harvest uses [`CookieSink`] via `shared_cookie_sink`.
fn persist_slice_cookies(
    config: &AppConfig,
    captures: &[BootstrapCapture],
    urls: &[String],
    bootstrap_parallel_max: usize,
) {
    if !config.cookies_persist || bootstrap_parallel_max == 1 {
        return;
    }
    let ordered = order_captures_by_urls(captures.to_vec(), urls);
    let Some(cap) = ordered.last() else {
        return;
    };
    persist_session_cookies(config, &cap.cookies);
}

/// Checkpoint cadence (seconds) for parallel mode (`SCRAPE_CHECKPOINT_SECS`, default 10).
fn checkpoint_secs() -> u64 {
    std::env::var("SCRAPE_CHECKPOINT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(10)
}

/// Per-slice harvest start delay (`SCRAPE_PARALLEL_STAGGER_MS`, default 250).
fn parallel_harvest_stagger_ms() -> u64 {
    std::env::var("SCRAPE_PARALLEL_STAGGER_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(250)
}

/// HTTP harvest from an on-disk bootstrap artifact (shared by `--http-only` and full scrape).
pub async fn run_harvest_for_artifact_path(
    config: &AppConfig,
    scrape: &ScrapeConfig,
    artifact_path: &Path,
) -> Result<(ScrapeOutput, ExportPaths), OrchestratorError> {
    let mut artifact = read_json(artifact_path)?;
    apply_bootstrap_post_body_override(&mut artifact)?;
    let page1_body = load_page1_body(artifact_path, &artifact)?;
    run_harvest_for_artifact(config, scrape, artifact_path, &mut artifact, &page1_body).await
}

pub async fn run_harvest_for_artifact(
    config: &AppConfig,
    scrape: &ScrapeConfig,
    artifact_path: &Path,
    artifact: &mut BootstrapArtifact,
    page1_body: &str,
) -> Result<(ScrapeOutput, ExportPaths), OrchestratorError> {
    let (query, location) = search_meta_from_url(&artifact.search_url);
    let base_name = config.make_base_name(&location, &query);
    let mut checkpoint = CheckpointGate::new(
        config.output_dir.clone(),
        &base_name,
        &artifact.search_url,
        scrape,
    );
    let export_paths = checkpoint.paths().clone();
    eprintln!(
        "harvest: export {} / {}",
        export_paths.json.display(),
        export_paths.csv.display()
    );

    let use_fixture =
        artifact.doc_id == REDACTED_DOC_ID || is_fixture_redacted_placeholder(&artifact.doc_id);

    let stop_requested = Arc::new(AtomicBool::new(false));
    spawn_shutdown_listener(Arc::clone(&stop_requested));
    let mut on_progress = harvest_progress_logger("harvest");
    // Only live HTTP harvests carry real, rotating Facebook cookies; fixture replays must never
    // write their redacted/placeholder jar over the operator's cookies.json.
    let mut cookie_sink =
        (!use_fixture && config.cookies_persist).then(|| CookieSink::new(config.cookies_path.clone()));

    let output = if use_fixture {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graphql");
        let fixture = FixtureReplayClient::from_files(&[
            dir.join("response_page2.json"),
            dir.join("response_page3.json"),
        ])?;
        eprintln!(
            "harvest: fixture replay ({} pages queued after page 1)",
            fixture.remaining() + 1
        );
        run_harvest_with_options(
            HarvestTransport::Fixture(&fixture),
            artifact,
            scrape,
            page1_body,
            HarvestCallbacks {
                on_progress: Some(&mut on_progress),
                checkpoint: Some(&mut checkpoint),
                stop_requested: Some(stop_requested.as_ref()),
                cookie_sink: None,
                shared_cookie_sink: None,
            },
        )
        .await?
    } else {
        let client = FacebookGraphqlClient::new()?;
        eprintln!(
            "harvest: live GraphQL from {}",
            artifact_path.display()
        );
        run_harvest_with_options(
            HarvestTransport::Http(&client),
            artifact,
            scrape,
            page1_body,
            HarvestCallbacks {
                on_progress: Some(&mut on_progress),
                checkpoint: Some(&mut checkpoint),
                stop_requested: Some(stop_requested.as_ref()),
                cookie_sink: cookie_sink.as_mut(),
                shared_cookie_sink: None,
            },
        )
        .await?
    };

    Ok((output, export_paths))
}

/// Apply a fresh DevTools POST body from `SCRAPE_BOOTSTRAP_POST_BODY` (inline or file path).
pub fn apply_bootstrap_post_body_override(artifact: &mut BootstrapArtifact) -> Result<(), ArtifactError> {
    let Ok(raw) = std::env::var("SCRAPE_BOOTSTRAP_POST_BODY") else {
        return Ok(());
    };
    let post_body = load_env_payload(&raw, "SCRAPE_BOOTSTRAP_POST_BODY")?;
    let fields = crate::bootstrap::graphql_parse::parse_urlencoded_post(&post_body);
    if let Some(doc_id) = fields.get("doc_id").filter(|v| !v.trim().is_empty()) {
        artifact.doc_id = doc_id.clone();
    }
    if let Some(name) = fields
        .get("fb_api_req_friendly_name")
        .filter(|v| !v.trim().is_empty())
    {
        artifact.friendly_name = name.clone();
    }
    if let Some(fb_dtsg) = fields.get("fb_dtsg").filter(|v| !v.trim().is_empty()) {
        artifact.session_bundle.fb_dtsg = Some(fb_dtsg.clone());
    }
    if let Some(lsd) = fields.get("lsd").filter(|v| !v.trim().is_empty()) {
        artifact.session_bundle.lsd = Some(lsd.clone());
    }
    if let Some(req) = fields.get("__req").filter(|v| !v.trim().is_empty()) {
        artifact.session_bundle.bootstrap_req = Some(req.clone());
    }
    if let Some(s) = fields.get("__s").filter(|v| !v.trim().is_empty()) {
        artifact.session_bundle.bootstrap_s = Some(s.clone());
    }
    if let Some(spin_r) = fields.get("__spin_r").filter(|v| !v.trim().is_empty()) {
        artifact.session_bundle.spin_r = Some(spin_r.clone());
    }
    if let Some(spin_t) = fields.get("__spin_t").filter(|v| !v.trim().is_empty()) {
        artifact.session_bundle.spin_t = Some(spin_t.clone());
    }
    artifact.session_bundle.replay_form_fields =
        crate::bootstrap::graphql_parse::collect_live_replay_form_fields(&fields);
    artifact.session_bundle.bootstrap_post_body = Some(post_body);
    Ok(())
}

fn load_env_payload(raw: &str, name: &str) -> Result<String, ArtifactError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ArtifactError::Invalid(format!("{name} is empty")));
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') || trimmed.contains('&') {
        return Ok(trimmed.to_string());
    }
    let path = Path::new(trimmed);
    if path.is_file() {
        return std::fs::read_to_string(path).map_err(|e| {
            ArtifactError::Invalid(format!("read {name} file {}: {e}", path.display()))
        });
    }
    Ok(trimmed.to_string())
}

fn load_page1_body(
    artifact_path: &Path,
    artifact: &BootstrapArtifact,
) -> Result<String, ArtifactError> {
    if let Ok(raw) = std::env::var("SCRAPE_PAGE1_RESPONSE") {
        let body = load_env_payload(&raw, "SCRAPE_PAGE1_RESPONSE")?;
        if !body.is_empty() {
            return Ok(body);
        }
    }
    let sibling = artifact_path
        .parent()
        .map(|p| p.join("response_page1.json"));
    if let Some(path) = &sibling {
        if path.is_file() {
            return std::fs::read_to_string(path).map_err(|e| {
                ArtifactError::Invalid(format!(
                    "read page1 response {}: {e}",
                    path.display()
                ))
            });
        }
    }
    let fixture_mode =
        artifact.doc_id == REDACTED_DOC_ID || is_fixture_redacted_placeholder(&artifact.doc_id);
    if fixture_mode {
        let default = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/graphql/response_page1.json");
        return std::fs::read_to_string(&default).map_err(|e| {
            ArtifactError::Invalid(format!(
                "read fixture page1 response {}: {e}",
                default.display()
            ))
        });
    }
    let hint = sibling
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "response_page1.json beside artifact".into());
    Err(ArtifactError::Invalid(format!(
        "page1 response missing: expected {hint} beside bootstrap artifact or SCRAPE_PAGE1_RESPONSE"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::env_lock;

    #[test]
    fn is_full_search_url_detects_mode_a() {
        assert!(is_full_search_url(
            "https://www.facebook.com/marketplace/largo/search?query=dewalt"
        ));
        assert!(!is_full_search_url("dewalt"));
    }

    #[test]
    fn mode_b_simple_url_matches_reference_shape() {
        let _guard = env_lock();
        std::env::remove_var("SCRAPE_USE_SEARCH_TEMPLATE");
        let cfg = AppConfig::from_env();
        let url = build_search_url_from_query_location(&cfg, "dewalt drill", "largo");
        assert_eq!(
            url,
            "https://www.facebook.com/marketplace/largo/search?query=dewalt+drill"
        );
    }

    #[test]
    fn mode_b_template_replaces_query_and_location() {
        let _guard = env_lock();
        std::env::set_var("SCRAPE_USE_SEARCH_TEMPLATE", "1");
        let cfg = AppConfig::from_env();
        let url = build_search_url_from_query_location(&cfg, "gold", "999");
        assert!(url.contains("query=gold"));
        assert!(url.contains("/marketplace/999/"));
        std::env::remove_var("SCRAPE_USE_SEARCH_TEMPLATE");
    }

    #[test]
    fn apply_max_pages_override_sets_scrape_max_pages() {
        let mut s = ScrapeConfig::from_env();
        s.max_pages = None;
        apply_max_pages_override(&mut s, Some(42));
        assert_eq!(s.max_pages, Some(42));
    }

    #[test]
    fn price_bucket_urls_builds_disjoint_slices_with_open_top() {
        let urls = price_bucket_urls(
            "https://www.facebook.com/marketplace/largo/search?query=dewalt",
            &[0, 100, 300, 600],
        );
        assert_eq!(urls.len(), 4);
        assert!(urls[0].ends_with("&minPrice=0&maxPrice=100"));
        assert!(urls[1].ends_with("&minPrice=100&maxPrice=300"));
        assert!(urls[2].ends_with("&minPrice=300&maxPrice=600"));
        assert!(urls[3].ends_with("&minPrice=600"));
        assert!(!urls[3].contains("maxPrice"), "top bucket is open-ended");
    }

    #[test]
    fn price_bucket_urls_uses_question_mark_when_base_has_no_query() {
        let urls = price_bucket_urls("https://example.com/path", &[0, 50]);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], "https://example.com/path?minPrice=0&maxPrice=50");
        assert_eq!(urls[1], "https://example.com/path?minPrice=50");
    }

    #[test]
    fn price_bucket_urls_empty_for_insufficient_edges() {
        assert!(price_bucket_urls("https://x/y?q=1", &[]).is_empty());
        assert!(price_bucket_urls("https://x/y?q=1", &[100]).is_empty());
    }

    #[test]
    fn order_captures_by_urls_restores_bucket_order() {
        use crate::bootstrap::artifact::artifact_from_fixtures;
        let base =
            "https://www.facebook.com/marketplace/largo/search?query=dewalt";
        let urls = price_bucket_urls(base, &[0, 100, 300, 600]);
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graphql");
        let post = std::fs::read_to_string(dir.join("request_post.txt")).unwrap();
        let page1 = std::fs::read_to_string(dir.join("response_page1.json")).unwrap();
        let captures: Vec<BootstrapCapture> = urls
            .iter()
            .rev()
            .enumerate()
            .map(|(i, url)| {
                let artifact = artifact_from_fixtures(url, &post, &page1).unwrap();
                BootstrapCapture {
                    path: PathBuf::from(format!("slice{i}.json")),
                    artifact,
                    page1_body: page1.clone(),
                    cookies: vec![("c_user".into(), "1".into())],
                }
            })
            .collect();
        let ordered = order_captures_by_urls(captures, &urls);
        assert_eq!(ordered.len(), urls.len());
        for (cap, url) in ordered.iter().zip(urls.iter()) {
            assert_eq!(cap.artifact.search_url, *url);
        }
    }

    /// Mirrors parallel harvest scheduling: `buffer_unordered(parallel_max)` caps in-flight slice tasks.
    #[tokio::test]
    async fn parallel_harvest_buffer_respects_parallel_max() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let parallel_max = 2usize;
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..6)
            .map(|i| {
                let active = Arc::clone(&active);
                let max_seen = Arc::clone(&max_seen);
                async move {
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_seen.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    i
                }
            })
            .collect();
        let _: Vec<_> = futures::stream::iter(tasks)
            .buffer_unordered(parallel_max)
            .collect()
            .await;
        assert!(
            max_seen.load(Ordering::SeqCst) <= parallel_max,
            "peak concurrent tasks {} exceeded parallel_max {}",
            max_seen.load(Ordering::SeqCst),
            parallel_max
        );
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
}