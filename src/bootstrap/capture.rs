//! CDP Network capture for the first Marketplace search GraphQL request (PR3).

use crate::bootstrap::artifact::{self, BootstrapArtifact};
use crate::bootstrap::cdp::CdpError;
use crate::bootstrap::graphql_parse::{
    encode_urlencoded_form, headers_from_cdp, is_graphql_post, is_marketplace_search_body,
    parse_page1_response, parse_post_template, parse_urlencoded_post, redact_graphql_response_body,
    supplement_page1_spin_from_post,
    response_has_listing_edges,
};
use crate::config::AppConfig;
use crate::operator_log::env_verbose;
use crate::session::{save_cookies_json, SessionBundle};
use chromiumoxide::cdp::browser_protocol::network::{
    EventLoadingFinished, EventRequestWillBeSent, EventResponseReceived, RequestId,
};
use futures::StreamExt;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use thiserror::Error;
use url::Url;

/// Initial backoff between CDP post/response body fetch retries.
const FINISH_CDP_RETRY_INITIAL: Duration = Duration::from_millis(50);
/// Maximum backoff for CDP finish and auth URL/title probe retries.
const CDP_PROBE_RETRY_MAX: Duration = Duration::from_millis(400);
/// Per-`requestId` cap on CDP finish fetch attempts (across all `retry_pending_finishes` passes).
const FINISH_CDP_MAX_ATTEMPTS_PER_REQUEST: u32 = 24;
/// Retries for URL/title probes used in auth detection.
const AUTH_PROBE_RETRY_INITIAL: Duration = Duration::from_millis(50);
const AUTH_PROBE_MAX_ATTEMPTS: u32 = 5;

/// Injected after navigation when Lightpanda omits CDP `Network.requestWillBeSent` (live gate fallback).
const FETCH_HOOK_SCRIPT: &str = r#"
(function () {
  if (window.__scrapeBootstrap) return;
  window.__scrapeBootstrap = { captures: [], seen: 0 };
  const serializeBody = (body) => {
    if (!body) return "";
    if (typeof body === "string") return body;
    try {
      if (body instanceof URLSearchParams) return body.toString();
      if (typeof FormData !== "undefined" && body instanceof FormData) {
        const params = new URLSearchParams();
        body.forEach((v, k) => params.append(k, v));
        return params.toString();
      }
    } catch (e) {}
    return "";
  };
  const headersFromInit = (init) => {
    const out = {};
    if (!init || !init.headers) return out;
    try {
      const h = init.headers;
      if (typeof Headers !== "undefined" && h instanceof Headers) {
        h.forEach((v, k) => { out[k] = v; });
      } else if (typeof h === "object") {
        for (const [k, v] of Object.entries(h)) out[k] = String(v);
      }
    } catch (e) {}
    return out;
  };
  const push = (postBody, responseText, reqHeaders) => {
    if (!responseText) return;
    window.__scrapeBootstrap.captures.push({
      postBody: String(postBody || ""),
      responseText: String(responseText),
      headers: reqHeaders || {},
    });
  };
  const origFetch = window.fetch;
  window.fetch = async function (input, init) {
    const res = await origFetch.apply(this, arguments);
    try {
      const url = typeof input === "string" ? input : (input && input.url) || "";
      const method = ((init && init.method) || "GET").toUpperCase();
      if (method === "POST" && url.includes("/api/graphql")) {
        const body = init ? serializeBody(init.body) : "";
        const text = await res.clone().text();
        push(body, text, headersFromInit(init));
      }
    } catch (e) {}
    return res;
  };
  const XHR = XMLHttpRequest.prototype;
  const open = XHR.open;
  const send = XHR.send;
  XHR.open = function (method, url) {
    this.__scrapeMethod = method;
    this.__scrapeUrl = url;
    this.__scrapeHeaders = {};
    return open.apply(this, arguments);
  };
  const setHeader = XHR.setRequestHeader;
  XHR.setRequestHeader = function (name, value) {
    try {
      if (!this.__scrapeHeaders) this.__scrapeHeaders = {};
      this.__scrapeHeaders[name] = String(value);
    } catch (e) {}
    return setHeader.apply(this, arguments);
  };
  XHR.send = function (body) {
    this.addEventListener("load", function () {
      try {
        const method = (this.__scrapeMethod || "").toUpperCase();
        const url = this.__scrapeUrl || "";
        if (method === "POST" && url.includes("/api/graphql")) {
          push(serializeBody(body), this.responseText || "", this.__scrapeHeaders || {});
        }
      } catch (e) {}
    });
    return send.apply(this, arguments);
  };
})();
"#;

#[derive(Debug, Deserialize)]
struct FetchHookEntry {
    #[serde(rename = "postBody")]
    post_body: String,
    #[serde(rename = "responseText")]
    response_text: String,
    #[serde(default)]
    headers: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct DomRelayTokens {
    doc_id: Option<String>,
    fb_dtsg: Option<String>,
    lsd: Option<String>,
    #[serde(rename = "user")]
    user: Option<String>,
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("usage: {0}")]
    Usage(String),
    #[error("Lightpanda WS not configured")]
    NoWs,
    #[error("login or checkpoint page detected")]
    AuthRequired,
    #[error("GraphQL capture failed: {0}")]
    CaptureFailed(String),
    #[error("ambiguous GraphQL templates ({0} matches)")]
    Ambiguous(usize),
    #[error(transparent)]
    Session(#[from] crate::session::SessionError),
    #[error(transparent)]
    Cdp(#[from] CdpError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl From<artifact::ArtifactError> for CaptureError {
    fn from(e: artifact::ArtifactError) -> Self {
        match e {
            // `--bootstrap-only` maps Invalid → exit 4; `--bootstrap` `read_json` uses
            // [`artifact::ArtifactError::exit_code`] (Invalid → 1). See `artifact_error_exit_codes`.
            artifact::ArtifactError::Invalid(msg) => CaptureError::CaptureFailed(msg),
            artifact::ArtifactError::Io(e) => CaptureError::Io(e),
            artifact::ArtifactError::Json(e) => CaptureError::Json(e),
        }
    }
}

impl CaptureError {
    pub fn exit_code(&self) -> i32 {
        match self {
            CaptureError::Usage(_) => 1,
            CaptureError::NoWs => 2,
            CaptureError::AuthRequired => 3,
            CaptureError::CaptureFailed(_) | CaptureError::Ambiguous(_) => 4,
            CaptureError::Session(e) => match e {
                crate::session::SessionError::NoWs => 2,
                // Cookie/CDP failures during session open are bootstrap-phase hard-fail (4).
                _ => 4,
            },
            CaptureError::Cdp(_) => 4,
            CaptureError::Io(_) | CaptureError::Json(_) => 4,
        }
    }
}

/// Parsed search target from CLI URL (Mode A).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchTarget {
    pub search_url: String,
    pub location_slug: String,
    pub query: String,
}

pub fn parse_search_url(raw: &str) -> Result<SearchTarget, CaptureError> {
    let url =
        Url::parse(raw).map_err(|e| CaptureError::Usage(format!("invalid search URL: {e}")))?;
    if !url.host_str().is_some_and(is_facebook_host) {
        return Err(CaptureError::Usage(
            "search URL must be a facebook.com marketplace URL".into(),
        ));
    }
    let query = url
        .query_pairs()
        .find(|(k, _)| k == "query")
        .map(|(_, v)| v.to_string())
        .unwrap_or_else(|| "search".into());
    let location_slug = url
        .path_segments()
        .map(|segs| {
            let parts: Vec<&str> = segs.collect();
            if parts.len() >= 2 && parts[0] == "marketplace" {
                parts[1].to_string()
            } else {
                "marketplace".into()
            }
        })
        .unwrap_or_else(|| "marketplace".into());
    Ok(SearchTarget {
        search_url: raw.to_string(),
        location_slug,
        query,
    })
}

pub struct GraphqlCapture;

struct PendingRequest {
    request_id: RequestId,
    headers: HashMap<String, String>,
}

pub(crate) struct CaptureState {
    pending: HashMap<String, PendingRequest>,
    /// `loadingFinished` / `responseReceived` arrived before `requestWillBeSent`.
    early_finished: HashSet<String>,
    /// Request IDs that already produced a qualified listing-edge match (dedup dual CDP events).
    qualified_keys: HashSet<String>,
    /// CDP post/response fetch attempts per `requestId` (bounded across retry passes).
    finish_attempts: HashMap<String, u32>,
    matches: Vec<CapturedMatch>,
    /// When the first qualified match was recorded (post-match quiescence window).
    first_match_at: Option<Instant>,
    /// GraphQL POSTs observed (diagnostics on capture timeout).
    graphql_posts_seen: u32,
    /// All `requestWillBeSent` events (diagnostics).
    network_events_seen: u32,
    /// Recent request URLs for verbose timeout (no bodies).
    recent_request_urls: Vec<String>,
    /// Entries already consumed from the in-page fetch hook.
    fetch_hook_seen: usize,
}

pub(crate) struct CapturedMatch {
    post_body: String,
    response_body: String,
    headers: HashMap<String, String>,
}

impl CaptureState {
    fn new() -> Self {
        Self {
            pending: HashMap::new(),
            early_finished: HashSet::new(),
            qualified_keys: HashSet::new(),
            finish_attempts: HashMap::new(),
            matches: Vec::new(),
            first_match_at: None,
            graphql_posts_seen: 0,
            network_events_seen: 0,
            recent_request_urls: Vec::new(),
            fetch_hook_seen: 0,
        }
    }

    fn record_network_request(&mut self, method: &str, url: &str) {
        self.network_events_seen = self.network_events_seen.saturating_add(1);
        if self.recent_request_urls.len() < 8 {
            let sample = if url.len() > 120 {
                format!("{}…", &url[..120])
            } else {
                url.to_string()
            };
            self.recent_request_urls
                .push(format!("{method} {sample}"));
        }
    }

    fn request_key(id: &RequestId) -> String {
        id.inner().clone()
    }
}

/// Register the fetch/XHR hook before cross-origin navigation so page-1 GraphQL is not missed.
async fn install_fetch_hook_init_script(
    cdp: &crate::bootstrap::cdp::CdpSession,
) -> Result<(), CaptureError> {
    let page = cdp.page_required()?;
    page.add_init_script(FETCH_HOOK_SCRIPT)
        .await
        .map_err(|e| CaptureError::CaptureFailed(format!("fetch hook init script (pre-nav): {e}")))?;
    Ok(())
}

/// Nudge the live marketplace document so page-1 GraphQL runs with Network listeners + hook attached.
///
/// `location.reload()` often invalidates Lightpanda's main frame (`FrameId … not found`); scroll +
/// optional re-navigation is used instead.
async fn retrigger_marketplace_surface(
    cdp: &mut crate::bootstrap::cdp::CdpSession,
    search_url: &str,
) -> Result<(), CaptureError> {
    cdp.evaluate_expression(FETCH_HOOK_SCRIPT, "marketplace hook inject")
        .await?;
    cdp.evaluate_expression(
        "window.scrollTo(0, Math.min(1200, document.body?.scrollHeight || 1200))",
        "marketplace scroll jiggle",
    )
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    // Second navigation with listeners already attached — retriggers search GraphQL without reload.
    if let Err(e) = cdp.navigate(search_url).await {
        let msg = e.to_string();
        if !msg.to_ascii_lowercase().contains("frameid") {
            return Err(CaptureError::Cdp(e));
        }
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    Ok(())
}

/// Network listeners + fetch hook on the post-navigation frame (not `about:blank`).
async fn attach_network_capture_listeners(
    cdp: &mut crate::bootstrap::cdp::CdpSession,
) -> Result<
    (
        futures::stream::Fuse<chromiumoxide::listeners::EventStream<EventRequestWillBeSent>>,
        futures::stream::Fuse<chromiumoxide::listeners::EventStream<EventLoadingFinished>>,
        futures::stream::Fuse<chromiumoxide::listeners::EventStream<EventResponseReceived>>,
    ),
    CaptureError,
> {
    const MAX: u32 = 5;
    let mut last_err: Option<CaptureError> = None;
    for attempt in 1..=MAX {
        match attach_network_capture_listeners_once(cdp).await {
            Ok(streams) => {
                if attempt > 1 {
                    eprintln!("bootstrap: network listeners attached on attempt {attempt}/{MAX}");
                }
                return Ok(streams);
            }
            Err(e) if is_frame_id_capture_error(&e) && attempt < MAX => {
                eprintln!(
                    "bootstrap: transient frame error attaching listeners (attempt {attempt}/{MAX}), retrying"
                );
                last_err = Some(e);
                let _ = cdp.refresh_page().await;
                let _ = cdp.sync_frame_tree().await;
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        CaptureError::CaptureFailed("network listener attach made no attempts".into())
    }))
}

fn is_frame_id_capture_error(err: &CaptureError) -> bool {
    match err {
        CaptureError::Cdp(e) => cdp_error_is_frame_id_lost(e),
        CaptureError::CaptureFailed(msg) => msg.to_ascii_lowercase().contains("frameid"),
        _ => false,
    }
}

fn cdp_error_is_frame_id_lost(err: &crate::bootstrap::cdp::CdpError) -> bool {
    err.to_string().to_ascii_lowercase().contains("frameid")
}

async fn attach_network_capture_listeners_once(
    cdp: &mut crate::bootstrap::cdp::CdpSession,
) -> Result<
    (
        futures::stream::Fuse<chromiumoxide::listeners::EventStream<EventRequestWillBeSent>>,
        futures::stream::Fuse<chromiumoxide::listeners::EventStream<EventLoadingFinished>>,
        futures::stream::Fuse<chromiumoxide::listeners::EventStream<EventResponseReceived>>,
    ),
    CaptureError,
> {
    cdp.evaluate_expression(FETCH_HOOK_SCRIPT, "fetch hook inject")
        .await?;
    cdp.add_init_script_expression(FETCH_HOOK_SCRIPT, "fetch hook init script")
        .await?;
    let page = cdp.page_required()?;
    let requests = page
        .event_listener::<EventRequestWillBeSent>()
        .await
        .map_err(|e| CaptureError::CaptureFailed(e.to_string()))?
        .fuse();
    let loading_finished = page
        .event_listener::<EventLoadingFinished>()
        .await
        .map_err(|e| CaptureError::CaptureFailed(e.to_string()))?
        .fuse();
    let response_received = page
        .event_listener::<EventResponseReceived>()
        .await
        .map_err(|e| CaptureError::CaptureFailed(e.to_string()))?
        .fuse();
    Ok((requests, loading_finished, response_received))
}

impl GraphqlCapture {
    /// Run CDP capture against a live session.
    pub(crate) async fn capture(
        bundle: &mut SessionBundle,
        search_url: &str,
        timeout: Duration,
    ) -> Result<CapturedMatch, CaptureError> {
        Self::capture_until_deadline(bundle, search_url, timeout).await
    }

    async fn capture_until_deadline(
        bundle: &mut SessionBundle,
        search_url: &str,
        capture_window: Duration,
    ) -> Result<CapturedMatch, CaptureError> {
        let cdp = bundle.cdp();
        let mut state = CaptureState::new();

        // Pre-nav init script survives cross-origin load; post-nav listeners attach to the live frame.
        install_fetch_hook_init_script(cdp).await?;
        cdp.navigate(search_url).await.map_err(cdp_navigate_to_capture_error)?;
        cdp.prepare_capture_after_navigation().await?;

        let (mut requests, mut loading_finished, mut response_received) =
            attach_network_capture_listeners(cdp).await?;

        // Re-fire marketplace GraphQL now that Network + hook are active on the live document.
        retrigger_marketplace_surface(cdp, search_url).await?;
        tokio::time::sleep(Duration::from_secs(1)).await;

        let deadline = Instant::now() + capture_window;
        let surface_deadline =
            Instant::now() + Duration::from_secs(90).max(capture_window);
        if !wait_for_marketplace_or_hook_capture(bundle, &mut state, search_url, surface_deadline)
            .await?
        {
            return Err(CaptureError::AuthRequired);
        }

        if check_auth_for_capture(bundle, deadline, state.matches.len()).await? {
            return Err(CaptureError::AuthRequired);
        }

        loop {
            if deadline_exceeded(deadline) {
                break;
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            let sleep_for = capture_select_sleep(remaining, &state);
            let prefer_events = select_prefers_events(sleep_for, remaining, &state);
            if prefer_events {
                // Post-match quiescence: handle CDP events before a short sleep arm wins (ambiguous template).
                tokio::select! {
                    evt = requests.next() => {
                        if let Some(evt) = evt {
                            Self::on_request_will_be_sent(bundle, &mut state, &evt, deadline)
                                .await?;
                        } else {
                            break;
                        }
                    }
                    evt = loading_finished.next() => {
                        if let Some(evt) = evt {
                            Self::on_loading_finished(bundle, &mut state, &evt, deadline)
                                .await?;
                        } else {
                            break;
                        }
                    }
                    evt = response_received.next() => {
                        if let Some(evt) = evt {
                            Self::on_response_received(bundle, &mut state, &evt, deadline)
                                .await?;
                        } else {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(sleep_for) => break,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep(sleep_for) => break,
                    evt = requests.next() => {
                        if let Some(evt) = evt {
                            Self::on_request_will_be_sent(bundle, &mut state, &evt, deadline)
                                .await?;
                        } else {
                            break;
                        }
                    }
                    evt = loading_finished.next() => {
                        if let Some(evt) = evt {
                            Self::on_loading_finished(bundle, &mut state, &evt, deadline)
                                .await?;
                        } else {
                            break;
                        }
                    }
                    evt = response_received.next() => {
                        if let Some(evt) = evt {
                            Self::on_response_received(bundle, &mut state, &evt, deadline)
                                .await?;
                        } else {
                            break;
                        }
                    }
                }
            }

            if state.matches.len() > 1 {
                return Err(CaptureError::Ambiguous(state.matches.len()));
            }
            if state.matches.len() == 1 && !should_continue_capture_loop(&state) {
                break;
            }
            Self::retry_pending_finishes(bundle, &mut state, deadline).await?;
            if let Some(m) = poll_fetch_hook(bundle, &mut state, search_url).await? {
                push_qualified_match(&mut state, m)?;
                if state.matches.len() > 1 {
                    return Err(CaptureError::Ambiguous(state.matches.len()));
                }
            }
            // KD13: strict probe when unmatched; soft probe during quiescence (probe errors ≠ auth).
            if check_auth_for_capture(bundle, deadline, state.matches.len()).await? {
                return Err(CaptureError::AuthRequired);
            }
            if deadline_exceeded(deadline) {
                break;
            }
        }

        Self::retry_pending_finishes(bundle, &mut state, deadline).await?;

        if state.matches.len() > 1 {
            return Err(CaptureError::Ambiguous(state.matches.len()));
        }
        if state.matches.len() == 1 {
            if check_auth_for_capture(bundle, deadline, 1).await? {
                return Err(CaptureError::AuthRequired);
            }
            return Ok(state.matches.remove(0));
        }
        let msg = Self::capture_timeout_message(bundle, &state).await;
        Err(CaptureError::CaptureFailed(msg))
    }

    async fn capture_timeout_message(bundle: &mut SessionBundle, state: &CaptureState) -> String {
        let entries = fetch_hook_entries(bundle).await.unwrap_or_default();
        let hook_len = entries.len();
        let (hook_mp, hook_edges, hook_with_post, hook_qualified) = fetch_hook_qualify_counts(&entries);
        let (url, title) = match page_url_and_title_with_retry(bundle, Instant::now() + Duration::from_secs(2))
            .await
        {
            Ok(pair) => pair,
            Err(_) => ("(unknown)".into(), String::new()),
        };
        let title_hint = if title.is_empty() {
            "(empty)".into()
        } else {
            let t = title.trim();
            if t.chars().count() > 80 {
                let short: String = t.chars().take(80).collect();
                format!("{short}…")
            } else {
                t.to_string()
            }
        };
        let base = format!(
            "timeout waiting for marketplace GraphQL response (network_events_seen={}, graphql_posts_seen={}, fetch_hook_captures={}, hook_marketplace_body={}, hook_listing_edges={}, hook_with_post={}, hook_qualified={}, pending={}, matches={})",
            state.network_events_seen,
            state.graphql_posts_seen,
            hook_len,
            hook_mp,
            hook_edges,
            hook_with_post,
            hook_qualified,
            state.pending.len(),
            state.matches.len()
        );
        if env_verbose() {
            let recent = if state.recent_request_urls.is_empty() {
                String::new()
            } else {
                format!("; recent_requests={}", state.recent_request_urls.join(" | "))
            };
            format!("{base}; page_url={url}; page_title={title_hint}{recent}")
        } else {
            base
        }
    }

    async fn retry_pending_finishes(
        bundle: &mut SessionBundle,
        state: &mut CaptureState,
        deadline: Instant,
    ) -> Result<(), CaptureError> {
        if deadline_exceeded(deadline) {
            return Ok(());
        }
        // Re-drive every pending GraphQL request once per loop (bounded by per-request finish cap).
        // `early_finished` still records out-of-order finish events; keys are not limited to
        // re-armed entries so requests that never received loadingFinished still get polled.
        // PR1-4: finish retry semantics are covered by JSON fixtures + `try_finish_pending_with_bodies`;
        // mock `CdpSession` for transient-then-success is deferred to PR5+.
        let keys: Vec<String> = state.pending.keys().cloned().collect();
        for key in keys {
            Self::try_finish_by_id(bundle, state, &key, deadline).await?;
        }
        Ok(())
    }

    async fn on_request_will_be_sent(
        bundle: &mut SessionBundle,
        state: &mut CaptureState,
        evt: &EventRequestWillBeSent,
        deadline: Instant,
    ) -> Result<(), CaptureError> {
        state.record_network_request(&evt.request.method, &evt.request.url);
        if !is_graphql_post(&evt.request.method, &evt.request.url) {
            return Ok(());
        }
        state.graphql_posts_seen = state.graphql_posts_seen.saturating_add(1);
        let key = CaptureState::request_key(&evt.request_id);
        let headers = headers_from_cdp(&evt.request.headers);
        state.pending.insert(
            key.clone(),
            PendingRequest {
                request_id: evt.request_id.clone(),
                headers,
            },
        );
        if state.early_finished.remove(&key) {
            Self::try_finish_by_id(bundle, state, &key, deadline).await?;
        }
        Ok(())
    }

    async fn on_loading_finished(
        bundle: &mut SessionBundle,
        state: &mut CaptureState,
        evt: &EventLoadingFinished,
        deadline: Instant,
    ) -> Result<(), CaptureError> {
        let key = CaptureState::request_key(&evt.request_id);
        if state.pending.contains_key(&key) {
            Self::try_finish_by_id(bundle, state, &key, deadline).await
        } else {
            state.early_finished.insert(key);
            Ok(())
        }
    }

    async fn on_response_received(
        bundle: &mut SessionBundle,
        state: &mut CaptureState,
        evt: &EventResponseReceived,
        deadline: Instant,
    ) -> Result<(), CaptureError> {
        if !evt.response.url.contains("/api/graphql") {
            return Ok(());
        }
        let key = CaptureState::request_key(&evt.request_id);
        if state.pending.contains_key(&key) {
            Self::try_finish_by_id(bundle, state, &key, deadline).await?;
        } else {
            state.early_finished.insert(key);
        }
        Ok(())
    }

    async fn try_finish_by_id(
        bundle: &mut SessionBundle,
        state: &mut CaptureState,
        key: &str,
        deadline: Instant,
    ) -> Result<(), CaptureError> {
        let Some(pending) = state.pending.get(key) else {
            return Ok(());
        };
        let request_id = pending.request_id.clone();
        let cdp = bundle.cdp();
        let (post_body, response_body) = match fetch_post_and_response_with_retry(
            cdp,
            &request_id,
            key,
            state,
            deadline,
        )
        .await
        {
            Ok(bodies) => bodies,
            Err(FinishFetchError::SessionDead(e)) => {
                state.pending.remove(key);
                state.early_finished.remove(key);
                return Err(CaptureError::Cdp(e));
            }
            Err(FinishFetchError::Definitive) => {
                state.pending.remove(key);
                state.early_finished.remove(key);
                return Ok(());
            }
            Err(FinishFetchError::Transient) => {
                state.early_finished.insert(key.to_string());
                return Ok(());
            }
            Err(FinishFetchError::AttemptsExhausted) => {
                eprintln!(
                    "warning: CDP finish attempt cap ({FINISH_CDP_MAX_ATTEMPTS_PER_REQUEST}) exceeded for request {key}"
                );
                drop_pending_after_finish_cap(state, key);
                return Ok(());
            }
        };
        let headers = state
            .pending
            .get(key)
            .map(|p| p.headers.clone())
            .unwrap_or_default();
        try_finish_pending_with_bodies(state, key, &post_body, &response_body, headers)
    }
}

enum FinishFetchError {
    /// CDP handler or page target dead — abort capture (fail fast).
    SessionDead(CdpError),
    Definitive,
    Transient,
    /// Per-request CDP fetch cap hit; pending entry is dropped (no further busy-loop retries).
    AttemptsExhausted,
}

/// Result of incrementing the per-request finish attempt counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinishAttemptStatus {
    Allowed,
    CapExceeded,
}

/// Record one finish attempt; returns [`FinishAttemptStatus::CapExceeded`] without incrementing past cap.
pub(crate) fn record_finish_attempt(state: &mut CaptureState, key: &str) -> FinishAttemptStatus {
    let attempts = state.finish_attempts.entry(key.to_string()).or_insert(0);
    if *attempts >= FINISH_CDP_MAX_ATTEMPTS_PER_REQUEST {
        return FinishAttemptStatus::CapExceeded;
    }
    *attempts = attempts.saturating_add(1);
    FinishAttemptStatus::Allowed
}

/// Drop a pending entry after the finish attempt cap is exhausted.
pub(crate) fn drop_pending_after_finish_cap(state: &mut CaptureState, key: &str) {
    state.pending.remove(key);
    state.early_finished.remove(key);
}

/// CDP finish fetch with backoff. Runs inside the CDP event-handler task; sleeps here block
/// other events on that task until [`retry_pending_finishes`] (architectural — PR follow-up).
async fn fetch_post_and_response_with_retry(
    cdp: &crate::bootstrap::cdp::CdpSession,
    request_id: &RequestId,
    key: &str,
    state: &mut CaptureState,
    deadline: Instant,
) -> Result<(String, String), FinishFetchError> {
    let mut backoff = FINISH_CDP_RETRY_INITIAL;
    loop {
        if deadline_exceeded(deadline) {
            return Err(FinishFetchError::Transient);
        }
        if record_finish_attempt(state, key) == FinishAttemptStatus::CapExceeded {
            return Err(FinishFetchError::AttemptsExhausted);
        }

        match request_post_data_from_cdp(cdp, request_id).await {
            Ok(post_body) => {
                if !is_marketplace_search_body(&post_body) {
                    return Err(FinishFetchError::Definitive);
                }
                match cdp.get_response_body(request_id.clone()).await {
                    Ok(response_body) => return Ok((post_body, response_body)),
                    Err(e) if is_definitive_cdp_session_error(&e) => {
                        return Err(FinishFetchError::SessionDead(e));
                    }
                    Err(e) if is_definitive_cdp_body_error(&e) => {
                        return Err(FinishFetchError::Definitive);
                    }
                    Err(_) => {}
                }
            }
            Err(e) if is_definitive_cdp_session_error(&e) => {
                return Err(FinishFetchError::SessionDead(e));
            }
            Err(e) if is_definitive_cdp_post_error(&e) => {
                return Err(FinishFetchError::Definitive);
            }
            Err(_) => {}
        }

        let sleep_for = finish_retry_sleep(backoff, deadline);
        if sleep_for.is_zero() {
            return Err(FinishFetchError::Transient);
        }
        tokio::time::sleep(sleep_for).await;
        backoff = (backoff * 2).min(CDP_PROBE_RETRY_MAX);
    }
}

/// Sleep before the next CDP finish retry (capped by deadline and [`CDP_PROBE_RETRY_MAX`]).
pub(crate) fn finish_retry_sleep(backoff: Duration, deadline: Instant) -> Duration {
    backoff.min(
        deadline
            .saturating_duration_since(Instant::now())
            .min(CDP_PROBE_RETRY_MAX),
    )
}

/// Session/handler dead — retrying the same request will not recover.
fn is_definitive_cdp_session_error(err: &CdpError) -> bool {
    matches!(err, CdpError::Handler(_) | CdpError::NoPage)
}

fn is_definitive_cdp_post_error(err: &CdpError) -> bool {
    is_definitive_cdp_session_error(err)
        || matches!(
            err,
            CdpError::Navigate(msg) if msg.contains("no post data")
        )
}

fn is_definitive_cdp_body_error(err: &CdpError) -> bool {
    if is_definitive_cdp_session_error(err) {
        return true;
    }
    match err {
        CdpError::Navigate(msg) => {
            let m = msg.to_ascii_lowercase();
            // Transient: decode failures from `cdp.rs::decode_response_body` (retry may succeed).
            !(m.contains("base64 decode") || m.contains("utf8 response body"))
                && (m.contains("no post data")
                    || m.contains("no resource")
                    || m.contains("no data found")
                    || m.contains("invalid request"))
        }
        _ => false,
    }
}

/// Poll in-page fetch/XHR hook (Lightpanda CDP Network events may be absent).
async fn fetch_hook_entries(bundle: &mut SessionBundle) -> Result<Vec<FetchHookEntry>, CaptureError> {
    let page = bundle.cdp().page_required()?;
    let result = page
        .evaluate("JSON.stringify(window.__scrapeBootstrap?.captures ?? [])")
        .await
        .map_err(|e| CaptureError::CaptureFailed(format!("fetch hook poll: {e}")))?;
    let json: String = result
        .into_value()
        .map_err(|e| CaptureError::CaptureFailed(format!("fetch hook parse: {e}")))?;
    Ok(serde_json::from_str(&json).unwrap_or_default())
}

fn fetch_hook_qualify_counts(entries: &[FetchHookEntry]) -> (usize, usize, usize, usize) {
    let mut marketplace_body = 0usize;
    let mut listing_edges = 0usize;
    let mut with_post = 0usize;
    let mut qualified = 0usize;
    for e in entries {
        let mp = is_marketplace_search_body(&e.post_body);
        let edges = response_has_listing_edges(&e.response_text);
        if mp {
            marketplace_body += 1;
        }
        if edges {
            listing_edges += 1;
        }
        if !e.post_body.is_empty() {
            with_post += 1;
        }
        if edges && hook_post_body_for_entry(e, entries).is_some() {
            qualified += 1;
        }
    }
    (marketplace_body, listing_edges, with_post, qualified)
}

fn hook_post_body_for_entry(entry: &FetchHookEntry, entries: &[FetchHookEntry]) -> Option<String> {
    if !entry.post_body.is_empty() {
        return Some(entry.post_body.clone());
    }
    entries
        .iter()
        .rev()
        .find(|e| !e.post_body.is_empty() && e.post_body.contains("doc_id="))
        .map(|e| e.post_body.clone())
}

async fn relay_tokens_from_page(bundle: &mut SessionBundle) -> Result<DomRelayTokens, CaptureError> {
    let page = bundle.cdp().page_required()?;
    let result = page
        .evaluate(
            r#"(() => {
            const html = document.documentElement.innerHTML;
            const pick = (re) => { const m = html.match(re); return m ? m[1] : null; };
            return JSON.stringify({
                doc_id: pick(/"doc_id":"([0-9]{10,})"/) || pick(/doc_id=([0-9]{10,})/),
                fb_dtsg: pick(/"token":"([^"]{20,})"/) || pick(/name="fb_dtsg" value="([^"]+)"/),
                lsd: pick(/"LSD",\[\],\{"token":"([^"]+)"/) || pick(/name="lsd" value="([^"]+)"/),
                user: pick(/"USER_ID":"([0-9]+)"/) || pick(/"actorID":"([0-9]+)"/),
            });
        })()"#,
        )
        .await
        .map_err(|e| CaptureError::CaptureFailed(format!("relay token scrape: {e}")))?;
    let json: String = result
        .into_value()
        .map_err(|e| CaptureError::CaptureFailed(format!("relay token parse: {e}")))?;
    serde_json::from_str(&json)
        .map_err(|e| CaptureError::CaptureFailed(format!("relay token json: {e}")))
}

fn synthetic_post_from_dom(
    tokens: &DomRelayTokens,
    search_url: &str,
    cookies: &[(String, String)],
) -> Option<String> {
    let doc_id = tokens.doc_id.as_ref()?;
    if !is_live_doc_id_shape(doc_id) {
        return None;
    }
    let fb_dtsg = tokens.fb_dtsg.as_ref()?;
    let lsd = tokens.lsd.as_ref()?;
    let c_user = cookies
        .iter()
        .find(|(k, _)| k == "c_user")
        .map(|(_, v)| v.as_str())?;
    let user = tokens.user.as_deref().unwrap_or(c_user);
    let query = parse_search_url(search_url).ok()?.query;
    let variables = serde_json::json!({
        "buyLocation": { "latitude": 0.0, "longitude": 0.0 },
        "commerce_search": true,
        "query": query,
    });
    let mut fields = HashMap::new();
    fields.insert("doc_id".into(), doc_id.clone());
    fields.insert("fb_dtsg".into(), fb_dtsg.clone());
    fields.insert("lsd".into(), lsd.clone());
    fields.insert("__user".into(), user.to_string());
    fields.insert(
        "variables".into(),
        serde_json::to_string(&variables).ok()?,
    );
    fields.insert(
        "fb_api_req_friendly_name".into(),
        "MarketplaceSearchQuery".into(),
    );
    fields.insert("fb_api_caller_class".into(), "RelayModern".into());
    fields.insert("server_timestamps".into(), "true".into());
    Some(encode_urlencoded_form(&fields))
}

async fn poll_fetch_hook(
    bundle: &mut SessionBundle,
    _state: &mut CaptureState,
    search_url: &str,
) -> Result<Option<CapturedMatch>, CaptureError> {
    let entries = fetch_hook_entries(bundle).await?;
    let cookie_pairs: Vec<(String, String)> = bundle
        .cookies()
        .iter()
        .map(|c| (c.name.clone(), c.value.clone()))
        .collect();
    let synthetic_post = relay_tokens_from_page(bundle)
        .await
        .ok()
        .and_then(|t| synthetic_post_from_dom(&t, search_url, &cookie_pairs));
    for entry in &entries {
        if !response_has_listing_edges(&entry.response_text) {
            continue;
        }
        let post_body = hook_post_body_for_entry(entry, &entries).or_else(|| synthetic_post.clone());
        let Some(post_body) = post_body else {
            continue;
        };
        // Modern FB search POSTs may omit legacy `commerce_search` markers; listing edges are authoritative (DESIGN).
        let form = parse_urlencoded_post(&post_body);
        let mut headers = entry.headers.clone();
        if !headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-type"))
        {
            headers.insert(
                "content-type".to_string(),
                "application/x-www-form-urlencoded".to_string(),
            );
        }
        if let Some(name) = form.get("fb_api_req_friendly_name") {
            headers
                .entry("x-fb-friendly-name".to_string())
                .or_insert_with(|| name.clone());
        }
        if env_verbose() {
            eprintln!(
                "bootstrap: hook captured marketplace page-1 (post_bytes={}, response_bytes={})",
                post_body.len(),
                entry.response_text.len()
            );
        }
        return Ok(Some(CapturedMatch {
            post_body,
            response_body: entry.response_text.clone(),
            headers,
        }));
    }
    Ok(None)
}

/// Record a marketplace listing-edge match; returns `Ambiguous` when a second qualifies.
pub(crate) fn push_qualified_match(
    state: &mut CaptureState,
    captured: CapturedMatch,
) -> Result<(), CaptureError> {
    state.matches.push(captured);
    if state.matches.len() == 1 && state.first_match_at.is_none() {
        state.first_match_at = Some(Instant::now());
    }
    if state.matches.len() > 1 {
        return Err(CaptureError::Ambiguous(state.matches.len()));
    }
    Ok(())
}

/// Finish path after POST/response bodies are available (unit-tested without CDP).
pub(crate) fn try_finish_pending_with_bodies(
    state: &mut CaptureState,
    key: &str,
    post_body: &str,
    response_body: &str,
    headers: HashMap<String, String>,
) -> Result<(), CaptureError> {
    if state.qualified_keys.contains(key) {
        return Ok(());
    }
    if !state.pending.contains_key(key) {
        return Ok(());
    }
    if !is_marketplace_search_body(post_body) {
        state.pending.remove(key);
        return Ok(());
    }
    if !response_has_listing_edges(response_body) {
        state.pending.remove(key);
        return Ok(());
    }
    push_qualified_match(
        state,
        CapturedMatch {
            post_body: post_body.to_string(),
            response_body: response_body.to_string(),
            headers,
        },
    )?;
    state.qualified_keys.insert(key.to_string());
    state.pending.remove(key);
    Ok(())
}

/// Wall-clock deadline check (tested; used after every CDP event).
pub(crate) fn deadline_exceeded(deadline: Instant) -> bool {
    Instant::now() >= deadline
}

/// Brief window after first match to detect a second marketplace template (exit 4).
#[cfg(test)]
pub(crate) const POST_MATCH_QUIESCENCE: Duration = Duration::from_millis(50);
#[cfg(not(test))]
pub(crate) const POST_MATCH_QUIESCENCE: Duration = Duration::from_millis(2500);
/// Poll interval while waiting for first GraphQL match (keeps login redirect detection responsive).
#[cfg(test)]
pub(crate) const CAPTURE_POLL_INTERVAL: Duration = Duration::from_millis(10);
#[cfg(not(test))]
pub(crate) const CAPTURE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Time left in the post-first-match quiescence window (`None` if not in that phase).
pub(crate) fn post_match_quiescence_remaining(state: &CaptureState) -> Option<Duration> {
    if state.matches.len() != 1 {
        return None;
    }
    let t = state.first_match_at?;
    Some((t + POST_MATCH_QUIESCENCE).saturating_duration_since(Instant::now()))
}

/// Sleep duration for `select!` — caps at post-match quiescence when one match exists.
pub(crate) fn capture_select_sleep(remaining: Duration, state: &CaptureState) -> Duration {
    if let Some(until_quiesce) = post_match_quiescence_remaining(state) {
        remaining.min(until_quiesce)
    } else if state.matches.is_empty() {
        remaining.min(CAPTURE_POLL_INTERVAL)
    } else {
        remaining
    }
}

/// During capped quiescence sleep, poll CDP events before the timer (`biased` would drop them).
pub(crate) fn select_prefers_events(
    sleep_for: Duration,
    remaining: Duration,
    state: &CaptureState,
) -> bool {
    state.matches.len() == 1 && state.first_match_at.is_some() && sleep_for < remaining
}

/// Continue until deadline (no match), quiescence elapsed (one match), or ambiguous (>1).
pub(crate) fn should_continue_capture_loop(state: &CaptureState) -> bool {
    match state.matches.len() {
        0 => true,
        1 => post_match_quiescence_remaining(state).is_some_and(|d| !d.is_zero()),
        _ => false,
    }
}

fn is_facebook_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "facebook.com"
        || host == "www.facebook.com"
        || host == "m.facebook.com"
        || host.ends_with(".facebook.com")
}

async fn request_post_data_from_cdp(
    cdp: &crate::bootstrap::cdp::CdpSession,
    request_id: &RequestId,
) -> Result<String, CdpError> {
    let body = cdp.get_request_post_data(request_id.clone()).await?;
    if body.is_empty() {
        return Err(CdpError::Navigate("no post data".into()));
    }
    Ok(body)
}

/// Path-based auth detection (KD13) — avoids false positives from title/body substrings.
pub fn is_login_or_checkpoint_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let path = parsed.path().to_ascii_lowercase();
    if path.contains("/checkpoint") {
        return true;
    }
    if path == "/login" || path.starts_with("/login/") || path.contains("/login.php") {
        return true;
    }
    matches!(
        path.as_str(),
        "/login/device-based" | "/login/identify" | "/login/web"
    )
}

/// Login URL with `next=` back to marketplace — common during cookie replay, not terminal auth.
fn is_transient_marketplace_login_redirect(url: &str) -> bool {
    if !is_login_or_checkpoint_url(url) {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    parsed
        .query()
        .is_some_and(|q| q.contains("marketplace") || q.contains("%2Fmarketplace%2F"))
}

fn is_login_or_checkpoint_title(title: &str) -> bool {
    let t = title.trim().to_ascii_lowercase();
    t.starts_with("log in to facebook")
        || t.starts_with("login to facebook")
        || t.starts_with("security checkpoint")
        || t.contains("confirm your identity")
}

/// URL + title auth probe (unit-tested without live CDP).
pub fn is_login_or_checkpoint_signals(url: &str, title: &str) -> bool {
    is_login_or_checkpoint_url(url) || is_login_or_checkpoint_title(title)
}

/// After navigation: wait for marketplace URL **or** a hook-qualified GraphQL page-1 capture.
/// Returns `Ok(true)` when ready, `Ok(false)` on terminal auth, `Err` on timeout.
async fn wait_for_marketplace_or_hook_capture(
    bundle: &mut SessionBundle,
    state: &mut CaptureState,
    search_url: &str,
    deadline: Instant,
) -> Result<bool, CaptureError> {
    let mut login_streak = 0u32;
    loop {
        if deadline_exceeded(deadline) {
            let entries = fetch_hook_entries(bundle).await.unwrap_or_default();
            let (_mp, edges, with_post, qualified) = fetch_hook_qualify_counts(&entries);
            let (url, title) = page_url_and_title_with_retry(bundle, deadline)
                .await
                .unwrap_or_else(|_| ("(unknown)".into(), String::new()));
            return Err(CaptureError::CaptureFailed(format!(
                "timeout waiting for marketplace page or GraphQL capture after navigation (url={url}, title={title}, fetch_hook_captures={}, hook_listing_edges={}, hook_with_post={}, hook_qualified={})",
                entries.len(),
                edges,
                with_post,
                qualified
            )));
        }
        let (url, title) = page_url_and_title_with_retry(bundle, deadline).await?;
        if let Some(m) = poll_fetch_hook(bundle, state, search_url).await? {
            push_qualified_match(state, m)?;
            if state.matches.len() > 1 {
                return Err(CaptureError::Ambiguous(state.matches.len()));
            }
            return Ok(true);
        }
        if url.contains("/marketplace/") && !is_login_or_checkpoint_url(&url) {
            return Ok(true);
        }
        if is_login_or_checkpoint_signals(&url, &title) && !is_transient_marketplace_login_redirect(&url)
        {
            login_streak = login_streak.saturating_add(1);
            if login_streak >= 8 {
                return Ok(false);
            }
        } else {
            login_streak = 0;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn is_login_or_checkpoint(
    bundle: &mut SessionBundle,
    deadline: Instant,
) -> Result<bool, CaptureError> {
    let (url, title) = page_url_and_title_with_retry(bundle, deadline).await?;
    Ok(is_login_or_checkpoint_signals(&url, &title))
}

/// Soft auth probe: CDP URL/title failures are unknown (not auth), so a qualified match is kept.
async fn is_login_or_checkpoint_soft(bundle: &mut SessionBundle, deadline: Instant) -> bool {
    match page_url_and_title_with_retry(bundle, deadline).await {
        Ok((url, title)) => is_login_or_checkpoint_signals(&url, &title),
        Err(_) => false,
    }
}

/// KD13 auth gate: strict when unmatched (`CaptureFailed` exit **4** on probe failure); soft when one match exists (exit **3** only on definitive login/checkpoint signals, not CDP probe errors).
async fn check_auth_for_capture(
    bundle: &mut SessionBundle,
    deadline: Instant,
    matches_len: usize,
) -> Result<bool, CaptureError> {
    match matches_len {
        0 => is_login_or_checkpoint(bundle, deadline).await,
        1 => Ok(is_login_or_checkpoint_soft(bundle, deadline).await),
        _ => Ok(false),
    }
}

async fn page_url_and_title_with_retry(
    bundle: &mut SessionBundle,
    deadline: Instant,
) -> Result<(String, String), CaptureError> {
    let cdp = bundle.cdp();
    let mut backoff = AUTH_PROBE_RETRY_INITIAL;
    let mut attempts = 0u32;
    loop {
        if deadline_exceeded(deadline) {
            return Err(CaptureError::CaptureFailed(
                "timeout reading page URL/title for auth check".into(),
            ));
        }
        attempts = attempts.saturating_add(1);
        let url_result = cdp.current_url().await;
        let title_result = cdp.page_title().await;
        match (url_result, title_result) {
            (Ok(url), Ok(title)) => return Ok((url, title)),
            _ if attempts >= AUTH_PROBE_MAX_ATTEMPTS => {
                return Err(CaptureError::CaptureFailed(
                    "could not read page URL/title for auth check".into(),
                ));
            }
            _ => {}
        }
        let sleep_for = finish_retry_sleep(backoff, deadline);
        if sleep_for.is_zero() {
            return Err(CaptureError::CaptureFailed(
                "could not read page URL/title for auth check".into(),
            ));
        }
        tokio::time::sleep(sleep_for).await;
        backoff = (backoff * 2).min(CDP_PROBE_RETRY_MAX);
    }
}

/// Full bootstrap-only flow: open session, capture, write artifact.
/// One captured bootstrap, returned in memory (parallel mode harvests directly from this).
#[derive(Clone)]
pub struct BootstrapCapture {
    pub path: PathBuf,
    pub artifact: BootstrapArtifact,
    /// Redacted page-1 response body (the harvest `page1_body`).
    pub page1_body: String,
    /// Live cookie jar snapshotted from the browser after capture.
    pub cookies: Vec<(String, String)>,
}

/// Open a Lightpanda session, capture the page-1 GraphQL request, and build the replay artifact.
///
/// Returns the artifact, the redacted page-1 body, and the live cookie jar. The browser session is
/// opened and closed internally; no files are written here.
async fn capture_artifact(
    config: &AppConfig,
    search_url: &str,
) -> Result<(BootstrapArtifact, String, Vec<(String, String)>), CaptureError> {
    let timeout = Duration::from_millis(config.scrape.bootstrap_timeout_ms);

    let mut bundle = SessionBundle::open(config).await?;
    let captured = match GraphqlCapture::capture(&mut bundle, search_url, timeout).await {
        Ok(c) => c,
        Err(e) => {
            close_bundle_best_effort(bundle).await;
            return Err(e);
        }
    };

    let cookies = match cookies_snapshot_after_capture(&mut bundle, search_url).await {
        Ok(c) => c,
        Err(e) => {
            close_bundle_best_effort(bundle).await;
            return Err(e);
        }
    };

    let post = match parse_post_template(&captured.post_body, captured.headers) {
        Ok(p) => p,
        Err(e) => {
            close_bundle_best_effort(bundle).await;
            return Err(CaptureError::CaptureFailed(e));
        }
    };
    let mut page1 =
        match parse_page1_response(&captured.response_body, &post.doc_id, &post.friendly_name) {
            Ok(p) => p,
            Err(e) => {
                close_bundle_best_effort(bundle).await;
                return Err(CaptureError::CaptureFailed(e));
            }
        };
    supplement_page1_spin_from_post(&post, &mut page1);
    if page1.meta.spin_field_paths.is_empty() {
        close_bundle_best_effort(bundle).await;
        return Err(CaptureError::CaptureFailed(
            "spinFieldPaths must be non-empty (no __spin_r/__spin_t in page-1 response or POST)"
                .into(),
        ));
    }

    let artifact = BootstrapArtifact::from_capture(search_url, &post, &page1, &cookies);
    let page1_redacted = match redact_graphql_response_body(&captured.response_body) {
        Ok(r) => r,
        Err(e) => {
            close_bundle_best_effort(bundle).await;
            return Err(CaptureError::CaptureFailed(e));
        }
    };

    if bundle.close().await.is_err() {
        eprintln!("warning: browser session close failed after capture (details withheld)");
    }
    Ok((artifact, page1_redacted, cookies))
}

/// Total bootstrap capture attempts on transient failures (`SCRAPE_BOOTSTRAP_RETRIES` = extra tries).
fn bootstrap_capture_attempts() -> u32 {
    std::env::var("SCRAPE_BOOTSTRAP_RETRIES")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map(|retries| retries.saturating_add(1))
        .filter(|n| *n >= 1)
        .unwrap_or(4)
}

/// True for transient bootstrap failures worth retrying with a fresh Lightpanda session.
///
/// Lightpanda cloud / proxy intermittently drops the page frame mid-navigation
/// (`FrameId ... not found`) or never surfaces the marketplace GraphQL (capture timeout); a fresh
/// session usually recovers. Auth / ambiguous / config errors are deterministic and NOT retried.
fn cdp_navigate_to_capture_error(err: CdpError) -> CaptureError {
    if let CdpError::Navigate(ref msg) = err {
        let m = msg.to_ascii_lowercase();
        if m.contains("login redirect") || m.contains("facebook.com/login") {
            return CaptureError::AuthRequired;
        }
    }
    CaptureError::Cdp(err)
}

fn is_transient_capture_error(err: &CaptureError) -> bool {
    if matches!(err, CaptureError::AuthRequired) {
        return false;
    }
    match err {
        CaptureError::Cdp(CdpError::Navigate(msg)) => {
            let m = msg.to_ascii_lowercase();
            !m.contains("login redirect") && !m.contains("facebook.com/login")
        }
        CaptureError::Cdp(_) => true,
        CaptureError::Session(crate::session::SessionError::Cdp(_)) => true,
        CaptureError::CaptureFailed(msg) => {
            let m = msg.to_ascii_lowercase();
            m.contains("frameid")
                || m.contains("frame")
                || m.contains("timeout")
                || m.contains("timed out")
                || m.contains("navigation")
                || m.contains("target")
                || m.contains("websocket")
                || m.contains("connection")
                || m.contains("could not read page")
                || m.contains("fetch hook")
        }
        _ => false,
    }
}

/// [`capture_artifact`] with retries on transient CDP/navigation errors (fresh session per attempt).
async fn capture_artifact_with_retry(
    config: &AppConfig,
    search_url: &str,
) -> Result<(BootstrapArtifact, String, Vec<(String, String)>), CaptureError> {
    let attempts = bootstrap_capture_attempts();
    let mut last_err: Option<CaptureError> = None;
    for attempt in 1..=attempts {
        match capture_artifact(config, search_url).await {
            Ok(ok) => {
                if attempt > 1 {
                    eprintln!("bootstrap: capture succeeded on attempt {attempt}/{attempts}");
                }
                return Ok(ok);
            }
            Err(e) if is_transient_capture_error(&e) && attempt < attempts => {
                eprintln!(
                    "bootstrap: transient capture failure (attempt {attempt}/{attempts}), retrying — {e}"
                );
                last_err = Some(e);
                tokio::time::sleep(Duration::from_millis(2000)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err
        .unwrap_or_else(|| CaptureError::CaptureFailed("bootstrap capture made no attempts".into())))
}

pub async fn run_bootstrap_capture(
    config: &AppConfig,
    search_url: &str,
) -> Result<PathBuf, CaptureError> {
    let target = parse_search_url(search_url)?;
    let (artifact, page1_redacted, cookies) = capture_artifact_with_retry(config, search_url).await?;

    let base = config.make_bootstrap_base_name(&target.location_slug, &target.query);
    let path = config.output_path_for_base(&base, "json");
    artifact::write_json(&path, &artifact)?;

    let page1_path = path
        .parent()
        .map(|dir| dir.join("response_page1.json"))
        .unwrap_or_else(|| PathBuf::from("response_page1.json"));
    artifact::write_secret_file(&page1_path, page1_redacted.as_bytes())?;

    persist_session_cookies(config, &cookies);
    Ok(path)
}

/// Capture a bootstrap artifact and return it in memory, for parallel price-bucket slices.
///
/// K concurrent captures would collide on the fixed-name sibling `response_page1.json`, so this
/// returns the page-1 body in memory and does NOT write that sibling. The artifact JSON is still
/// written under a per-URL-unique name for debugging. Cookie persistence is left to the caller (one
/// final write after join) to avoid concurrent `cookies.json` writers.
pub async fn run_bootstrap_capture_in_memory(
    config: &AppConfig,
    search_url: &str,
) -> Result<BootstrapCapture, CaptureError> {
    let target = parse_search_url(search_url)?;
    let (artifact, page1_body, cookies) = capture_artifact_with_retry(config, search_url).await?;

    let base = format!(
        "{}-{}",
        config.make_bootstrap_base_name(&target.location_slug, &target.query),
        short_url_hash(search_url)
    );
    let path = config.output_path_for_base(&base, "json");
    artifact::write_json(&path, &artifact)?;

    Ok(BootstrapCapture {
        path,
        artifact,
        page1_body,
        cookies,
    })
}

/// Short hex digest of a URL, used to keep concurrent slice artifact names unique.
fn short_url_hash(url: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    format!("{:08x}", hasher.finish() as u32)
}

async fn close_bundle_best_effort(bundle: SessionBundle) {
    let _ = bundle.close().await;
}

/// Write the freshly captured cookie jar back to `COOKIES_PATH` so the next run starts authenticated.
///
/// Best-effort: a failure only warns, since the bootstrap artifact already holds these cookies.
pub(crate) fn persist_session_cookies(config: &AppConfig, cookies: &[(String, String)]) {
    if !config.cookies_persist {
        return;
    }
    let jar: HashMap<String, String> = cookies.iter().cloned().collect();
    if !has_nonempty_auth_cookie(jar.iter().map(|(k, v)| (k.as_str(), v.as_str()))) {
        eprintln!(
            "warning: skipping cookie persist — session jar missing non-empty c_user or xs"
        );
        return;
    }
    match save_cookies_json(&config.cookies_path, &jar) {
        Ok(()) => eprintln!(
            "bootstrap: persisted {} session cookies to {}",
            jar.len(),
            config.cookies_path.display()
        ),
        Err(e) => eprintln!(
            "warning: failed to persist refreshed cookies to {}: {e}",
            config.cookies_path.display()
        ),
    }
}

/// Snapshot cookies from the live browser jar after GraphQL capture (`Network.getCookies`).
pub async fn cookies_snapshot_after_capture(
    bundle: &mut SessionBundle,
    search_url: &str,
) -> Result<Vec<(String, String)>, CaptureError> {
    let urls = vec![
        search_url.to_string(),
        "https://www.facebook.com/".to_string(),
        "https://www.facebook.com".to_string(),
    ];
    let fallback: Vec<(String, String)> = bundle
        .cookies()
        .iter()
        .map(|c| (c.name.clone(), c.value.clone()))
        .collect();
    let cookies: Vec<(String, String)> = match bundle.cdp().get_network_cookies(&urls).await {
        Ok(jar) if !jar.is_empty() => jar
            .iter()
            .map(|c| (c.name.clone(), c.value.clone()))
            .collect(),
        Ok(_) => {
            eprintln!("warning: Network.getCookies returned empty jar; using cookies from COOKIES_PATH");
            fallback
        }
        Err(e) => {
            eprintln!(
                "warning: Network.getCookies unavailable ({e}); using cookies from COOKIES_PATH"
            );
            fallback
        }
    };
    if cookies.is_empty() {
        return Err(CaptureError::CaptureFailed(
            "no cookies available after capture (Network.getCookies and COOKIES_PATH both empty)"
                .into(),
        ));
    }
    validate_auth_cookies_present(&cookies)?;
    Ok(cookies)
}

/// Snapshot cookies from the session bundle at open (unit tests / fallback diagnostics).
pub fn cookies_snapshot_from_bundle(
    bundle: &SessionBundle,
) -> Result<Vec<(String, String)>, CaptureError> {
    let cookies: Vec<(String, String)> = bundle
        .cookies()
        .iter()
        .map(|c| (c.name.clone(), c.value.clone()))
        .collect();
    validate_auth_cookies_present(&cookies)?;
    Ok(cookies)
}

/// True when `c_user` or `xs` is present with a non-empty value.
pub fn has_nonempty_auth_cookie<'a, I>(cookies: I) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    cookies
        .into_iter()
        .any(|(name, value)| (name == "c_user" || name == "xs") && !value.trim().is_empty())
}

/// Require Facebook auth cookies in the session jar used for bootstrap capture.
pub fn validate_auth_cookies_present(cookies: &[(String, String)]) -> Result<(), CaptureError> {
    if has_nonempty_auth_cookie(cookies.iter().map(|(k, v)| (k.as_str(), v.as_str()))) {
        return Ok(());
    }
    let has_name = cookies
        .iter()
        .any(|(name, _)| name == "c_user" || name == "xs");
    Err(CaptureError::CaptureFailed(if has_name {
        "session auth cookie (c_user or xs) is empty".into()
    } else {
        "session cookies missing auth (c_user or xs)".into()
    }))
}

/// Live Facebook GraphQL `doc_id` values are numeric strings (typically 15–16 digits).
pub fn is_live_doc_id_shape(doc_id: &str) -> bool {
    doc_id.len() >= 10 && doc_id.chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{CookieError, SessionError};
    use std::path::PathBuf;

    fn fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graphql")
    }

    #[test]
    fn capture_error_exit_codes_match_design() {
        assert_eq!(CaptureError::Usage("x".into()).exit_code(), 1);
        assert_eq!(CaptureError::NoWs.exit_code(), 2);
        assert_eq!(CaptureError::AuthRequired.exit_code(), 3);
        assert_eq!(CaptureError::CaptureFailed("t".into()).exit_code(), 4);
        assert_eq!(CaptureError::Ambiguous(2).exit_code(), 4);
        assert_eq!(CaptureError::Session(SessionError::NoWs).exit_code(), 2);
        assert_eq!(
            CaptureError::Session(SessionError::Cookies(CookieError::InvalidShape)).exit_code(),
            4
        );
    }

    #[test]
    fn deadline_exceeded_detects_past_instant() {
        let deadline = Instant::now() - Duration::from_millis(1);
        assert!(deadline_exceeded(deadline));
        let future = Instant::now() + Duration::from_secs(60);
        assert!(!deadline_exceeded(future));
    }

    #[test]
    fn auth_url_path_heuristics() {
        assert!(is_login_or_checkpoint_url(
            "https://www.facebook.com/login/"
        ));
        assert!(is_login_or_checkpoint_url(
            "https://www.facebook.com/checkpoint/"
        ));
        assert!(!is_login_or_checkpoint_url(
            "https://www.facebook.com/marketplace/largo/search?query=dewalt"
        ));
    }

    #[test]
    fn auth_title_does_not_match_login_status_substring() {
        assert!(!is_login_or_checkpoint_title(
            "Marketplace — login_status ok"
        ));
    }

    #[test]
    fn validate_auth_cookies_requires_c_user_or_xs() {
        assert!(validate_auth_cookies_present(&[("c_user".into(), "1".into())]).is_ok());
        assert!(validate_auth_cookies_present(&[("xs".into(), "tok".into())]).is_ok());
        let err = validate_auth_cookies_present(&[("fr".into(), "x".into())]).unwrap_err();
        assert!(matches!(err, CaptureError::CaptureFailed(_)));
        let err = validate_auth_cookies_present(&[("c_user".into(), "".into())]).unwrap_err();
        assert!(matches!(err, CaptureError::CaptureFailed(_)));
    }

    #[test]
    fn finish_retry_sleep_zero_when_deadline_elapsed() {
        let deadline = Instant::now() - Duration::from_millis(1);
        assert!(finish_retry_sleep(Duration::from_millis(50), deadline).is_zero());
    }

    #[test]
    fn auth_signals_detect_login_url_after_qualified_match_scenario() {
        assert!(is_login_or_checkpoint_signals(
            "https://www.facebook.com/login/",
            "Marketplace"
        ));
        assert!(!is_login_or_checkpoint_signals(
            "https://www.facebook.com/marketplace/largo/search?query=dewalt",
            "Marketplace"
        ));
    }

    #[test]
    fn artifact_invalid_maps_to_capture_failed_exit_4() {
        let err: CaptureError =
            artifact::ArtifactError::Invalid("bootstrapVersion must be 1".into()).into();
        assert!(matches!(err, CaptureError::CaptureFailed(_)));
        assert_eq!(err.exit_code(), 4);
    }

    /// Mirrors [`is_login_or_checkpoint_soft`] URL/title interpretation (no live CDP).
    fn soft_auth_from_probe(probe: Result<(String, String), CaptureError>) -> bool {
        match probe {
            Ok((url, title)) => is_login_or_checkpoint_signals(&url, &title),
            Err(_) => false,
        }
    }

    #[test]
    fn soft_auth_probe_does_not_treat_cdp_failure_as_login() {
        assert!(!soft_auth_from_probe(Err(CaptureError::CaptureFailed(
            "could not read page URL/title for auth check".into()
        ))));
    }

    #[test]
    fn soft_auth_probe_detects_login_url_when_probe_succeeds() {
        assert!(soft_auth_from_probe(Ok((
            "https://www.facebook.com/login/".into(),
            "Marketplace".into(),
        ))));
    }

    #[test]
    fn finish_attempts_cap_stops_increment_and_drops_pending() {
        let mut state = CaptureState::new();
        let key = "req-1";
        for i in 1..=FINISH_CDP_MAX_ATTEMPTS_PER_REQUEST {
            assert_eq!(
                record_finish_attempt(&mut state, key),
                FinishAttemptStatus::Allowed
            );
            assert_eq!(state.finish_attempts.get(key), Some(&i));
        }
        assert_eq!(
            record_finish_attempt(&mut state, key),
            FinishAttemptStatus::CapExceeded
        );
        assert_eq!(
            state.finish_attempts.get(key),
            Some(&FINISH_CDP_MAX_ATTEMPTS_PER_REQUEST)
        );
        state.pending.insert(
            key.to_string(),
            PendingRequest {
                request_id: RequestId::new(key),
                headers: HashMap::new(),
            },
        );
        state.early_finished.insert(key.to_string());
        drop_pending_after_finish_cap(&mut state, key);
        assert!(!state.pending.contains_key(key));
        assert!(!state.early_finished.contains(key));
    }

    #[test]
    fn non_marketplace_post_removes_pending_without_qualifying() {
        let (post, response) = fixture_post_and_response();
        let mut state = CaptureState::new();
        let key = "req-other";
        state.pending.insert(
            key.to_string(),
            PendingRequest {
                request_id: RequestId::new(key),
                headers: HashMap::new(),
            },
        );
        try_finish_pending_with_bodies(&mut state, key, "doc_id=1", &response, HashMap::new())
            .unwrap();
        assert!(state.matches.is_empty());
        assert!(!state.pending.contains_key(key));

        state.pending.insert(
            key.to_string(),
            PendingRequest {
                request_id: RequestId::new(key),
                headers: HashMap::new(),
            },
        );
        try_finish_pending_with_bodies(&mut state, key, &post, "{}", HashMap::new()).unwrap();
        assert!(state.matches.is_empty());
        assert!(!state.pending.contains_key(key));
    }

    #[test]
    fn definitive_cdp_post_error_classification() {
        assert!(is_definitive_cdp_post_error(&CdpError::Navigate(
            "no post data".into()
        )));
        assert!(is_definitive_cdp_post_error(&CdpError::Handler("x".into())));
        assert!(is_definitive_cdp_post_error(&CdpError::NoPage));
    }

    #[test]
    fn session_dead_finish_fetch_maps_to_capture_cdp_exit_4() {
        let err = CaptureError::Cdp(CdpError::Handler("handler task timed out".into()));
        assert_eq!(err.exit_code(), 4);
        assert!(matches!(err, CaptureError::Cdp(CdpError::Handler(_))));
    }

    #[test]
    fn definitive_cdp_body_error_classification() {
        assert!(!is_definitive_cdp_body_error(&CdpError::Navigate(
            "base64 decode response body: bad".into()
        )));
        assert!(!is_definitive_cdp_body_error(&CdpError::Navigate(
            "utf8 response body: bad".into()
        )));
        assert!(is_definitive_cdp_body_error(&CdpError::Navigate(
            "no data found for resource".into()
        )));
        assert!(is_definitive_cdp_body_error(&CdpError::Handler("x".into())));
    }

    #[test]
    fn auth_title_does_not_match_benign_checkpoint_substring() {
        assert!(!is_login_or_checkpoint_title(
            "Marketplace — price checkpoint deals near you"
        ));
    }

    #[test]
    fn fixture_doc_id_is_placeholder_not_live_shape() {
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(fixtures().join("capture_meta.json")).unwrap(),
        )
        .unwrap();
        let doc_id = meta["doc_id"].as_str().unwrap();
        assert_eq!(doc_id, "REDACTED_DOC_ID");
        assert!(!is_live_doc_id_shape(doc_id));
    }

    #[test]
    fn live_doc_id_shape_accepts_numeric_ids() {
        assert!(is_live_doc_id_shape("123456789012345"));
        assert!(!is_live_doc_id_shape("REDACTED_DOC_ID"));
    }

    #[test]
    fn parse_search_url_rejects_non_facebook_hosts() {
        assert!(parse_search_url("https://evilfacebook.com/marketplace/x/search?query=a").is_err());
        assert!(
            parse_search_url("https://www.facebook.com/marketplace/largo/search?query=a").is_ok()
        );
    }

    #[test]
    fn select_prefers_events_when_quiescence_sleep_is_capped() {
        let mut state = CaptureState::new();
        state.matches.push(CapturedMatch {
            post_body: String::new(),
            response_body: String::new(),
            headers: HashMap::new(),
        });
        state.first_match_at = Some(Instant::now());
        let remaining = Duration::from_secs(30);
        let sleep_for = capture_select_sleep(remaining, &state);
        assert!(select_prefers_events(sleep_for, remaining, &state));
        assert!(!select_prefers_events(remaining, remaining, &state));
    }

    #[test]
    fn capture_select_sleep_caps_to_quiescence_after_first_match() {
        let mut state = CaptureState::new();
        state.matches.push(CapturedMatch {
            post_body: String::new(),
            response_body: String::new(),
            headers: HashMap::new(),
        });
        state.first_match_at = Some(Instant::now());
        let remaining = Duration::from_secs(30);
        let sleep_for = capture_select_sleep(remaining, &state);
        assert!(sleep_for <= POST_MATCH_QUIESCENCE + Duration::from_millis(10));
        assert!(sleep_for < remaining);
    }

    #[test]
    fn capture_loop_exits_after_quiescence_with_single_match() {
        let (post, response) = fixture_post_and_response();
        let mut state = CaptureState::new();
        state.pending.insert(
            "req-a".to_string(),
            PendingRequest {
                request_id: RequestId::new("req-a"),
                headers: HashMap::new(),
            },
        );
        try_finish_pending_with_bodies(&mut state, "req-a", &post, &response, HashMap::new())
            .unwrap();
        assert!(should_continue_capture_loop(&state));
        std::thread::sleep(POST_MATCH_QUIESCENCE + Duration::from_millis(20));
        assert!(!should_continue_capture_loop(&state));
    }

    #[test]
    fn parse_search_url_extracts_query_and_location() {
        let t = parse_search_url(
            "https://www.facebook.com/marketplace/largo/search?query=dewalt%20drill",
        )
        .unwrap();
        assert_eq!(t.location_slug, "largo");
        assert_eq!(t.query, "dewalt drill");
    }

    #[test]
    fn early_finished_reconciled_when_will_be_sent_arrives_later() {
        let (post, response) = fixture_post_and_response();
        let mut state = CaptureState::new();
        let id = "req-1".to_string();
        state.early_finished.insert(id.clone());
        state.pending.insert(
            id.clone(),
            PendingRequest {
                request_id: RequestId::new(id.clone()),
                headers: HashMap::new(),
            },
        );
        assert!(state.early_finished.remove(&id));
        try_finish_pending_with_bodies(&mut state, &id, &post, &response, HashMap::new())
            .expect("reconcile + finish should qualify one match");
        assert_eq!(state.matches.len(), 1);
        assert!(!state.pending.contains_key(&id));
    }

    #[test]
    fn decoy_only_response_does_not_qualify_capture() {
        let response = serde_json::json!({
            "data": {
                "marketplace_search": {},
                "a_wrong_feed": {
                    "edges": [{
                        "node": { "listing": { "id": "111111111111111" } }
                    }],
                    "page_info": { "has_next_page": true, "end_cursor": "X" }
                }
            }
        });
        let (post, _) = fixture_post_and_response();
        let mut state = CaptureState::new();
        let key = "req-decoy";
        state.pending.insert(
            key.to_string(),
            PendingRequest {
                request_id: RequestId::new(key),
                headers: HashMap::new(),
            },
        );
        try_finish_pending_with_bodies(
            &mut state,
            key,
            &post,
            &response.to_string(),
            HashMap::new(),
        )
        .unwrap();
        assert!(state.matches.is_empty());
        assert!(!state.pending.contains_key(key));
    }

    fn fixture_post_and_response() -> (String, String) {
        let post = std::fs::read_to_string(fixtures().join("request_post.txt")).unwrap();
        let response = std::fs::read_to_string(fixtures().join("response_page1.json")).unwrap();
        (post, response)
    }

    #[test]
    fn same_request_id_not_counted_twice_on_dual_finish_events() {
        let (post, response) = fixture_post_and_response();
        let mut state = CaptureState::new();
        let key = "req-1";
        state.pending.insert(
            key.to_string(),
            PendingRequest {
                request_id: RequestId::new(key),
                headers: HashMap::new(),
            },
        );
        try_finish_pending_with_bodies(&mut state, key, &post, &response, HashMap::new()).unwrap();
        try_finish_pending_with_bodies(&mut state, key, &post, &response, HashMap::new()).unwrap();
        assert_eq!(state.matches.len(), 1);
        assert!(state.qualified_keys.contains(key));
        assert!(!state.pending.contains_key(key));
    }

    #[test]
    fn loop_keeps_listening_after_first_match_until_second_or_deadline() {
        let (post, response) = fixture_post_and_response();
        let mut state = CaptureState::new();
        state.pending.insert(
            "req-a".to_string(),
            PendingRequest {
                request_id: RequestId::new("req-a"),
                headers: HashMap::new(),
            },
        );
        try_finish_pending_with_bodies(&mut state, "req-a", &post, &response, HashMap::new())
            .unwrap();
        assert_eq!(state.matches.len(), 1);
        assert!(
            should_continue_capture_loop(&state),
            "one match keeps listening during post-match quiescence window"
        );

        state.pending.insert(
            "req-b".to_string(),
            PendingRequest {
                request_id: RequestId::new("req-b"),
                headers: HashMap::new(),
            },
        );
        assert!(should_continue_capture_loop(&state));
        let err =
            try_finish_pending_with_bodies(&mut state, "req-b", &post, &response, HashMap::new())
                .unwrap_err();
        assert!(matches!(err, CaptureError::Ambiguous(2)));
        assert!(!should_continue_capture_loop(&state));
    }

    #[test]
    fn ambiguous_on_second_qualified_listing_match() {
        let (post, response) = fixture_post_and_response();
        let mut state = CaptureState::new();
        for key in ["req-a", "req-b"] {
            state.pending.insert(
                key.to_string(),
                PendingRequest {
                    request_id: RequestId::new(key),
                    headers: HashMap::new(),
                },
            );
        }
        try_finish_pending_with_bodies(&mut state, "req-a", &post, &response, HashMap::new())
            .unwrap();
        let err =
            try_finish_pending_with_bodies(&mut state, "req-b", &post, &response, HashMap::new())
                .unwrap_err();
        assert!(matches!(err, CaptureError::Ambiguous(2)));
    }

    /// Finish path after `early_finished` + `requestWillBeSent` reconciliation (fixture bodies, no CDP).
    #[tokio::test]
    async fn early_finished_reconcile_records_match_via_try_finish_pending_with_bodies() {
        let (post, response) = fixture_post_and_response();
        let mut state = CaptureState::new();
        let key = "req-1".to_string();
        state.early_finished.insert(key.clone());
        state.pending.insert(
            key.clone(),
            PendingRequest {
                request_id: RequestId::new(key.clone()),
                headers: HashMap::new(),
            },
        );
        assert!(
            state.early_finished.remove(&key),
            "willBeSent should clear early_finished and schedule finish"
        );
        try_finish_pending_with_bodies(&mut state, &key, &post, &response, HashMap::new())
            .expect("finish path should record one qualified match");
        assert_eq!(state.matches.len(), 1);
    }
}
