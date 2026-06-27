//! Reqwest-based Facebook GraphQL POST client.
//!
//! Auth detection via [`crate::http::graphql::classify_harvest_response_auth`] (JSON errors and
//! obvious HTML login interstitials). Non-auth non-JSON HTTP 200 bodies surface as
//! [`HttpError::Json`] (exit **4**).
//!
//! **Rate limits:** HTTP 429 is retried with backoff here; harvest does not increment error budgets
//! on 429 (DESIGN.md Session Expiry table).

use crate::bootstrap::artifact::BootstrapArtifact;
use crate::http::error::HttpError;
use crate::http::graphql::{
    build_graphql_request, classify_harvest_response_auth, parse_set_cookie_headers,
    BuiltGraphqlRequest, GraphqlReplayState, SetCookieDirective,
};
use std::time::Duration;
use tokio::time::sleep;

/// Per-request transient 5xx retries before harvest budget (DESIGN.md).
const TRANSIENT_5XX_MAX_ATTEMPTS: u32 = 3;
const TRANSIENT_5XX_RETRY_BASE_MS: u64 = 100;
/// Per-request 429 retries with backoff (does not consume harvest error budgets).
const RATE_LIMIT_MAX_ATTEMPTS: u32 = 3;
const RATE_LIMIT_RETRY_BASE_MS: u64 = 500;
const RATE_LIMIT_RETRY_CAP_MS: u64 = 60_000;

/// Default harvest UA when neither `HARVEST_UA` nor a caller UA is supplied.
///
/// Facebook GraphQL replay accepts `curl/8.5.0` on page 2+; a Chrome UA without the full
/// browser header set (`sec-ch-ua`, etc.) returns `__ar` error 1357054 on pagination POSTs.
const DEFAULT_HARVEST_UA: &str = "curl/8.5.0";

/// HTTP client for `POST https://www.facebook.com/api/graphql`.
#[derive(Debug, Clone)]
pub struct FacebookGraphqlClient {
    inner: reqwest::Client,
    user_agent: String,
}

impl FacebookGraphqlClient {
    /// Live harvest client with the default browser UA (overridable via `HARVEST_UA`).
    pub fn new() -> Result<Self, HttpError> {
        Self::with_user_agent(DEFAULT_HARVEST_UA)
    }

    /// Live harvest client. UA precedence: `HARVEST_UA` env > `ua` arg > [`DEFAULT_HARVEST_UA`].
    ///
    /// Default is `curl/8.5.0` — Chrome UA on bare reqwest POSTs triggers Facebook `__ar` rejections
    /// on page 2+. Set `HARVEST_UA` to experiment with a browser string if FB changes behavior.
    pub fn with_user_agent(ua: &str) -> Result<Self, HttpError> {
        let user_agent = std::env::var("HARVEST_UA")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if ua.trim().is_empty() {
                    DEFAULT_HARVEST_UA.to_string()
                } else {
                    ua.to_string()
                }
            });
        let inner = reqwest::Client::builder()
            .user_agent(&user_agent)
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::limited(5))
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .build()?;
        Ok(Self { inner, user_agent })
    }

    /// Execute a built replay request and return the response body text.
    pub async fn execute(&self, request: &BuiltGraphqlRequest) -> Result<String, HttpError> {
        self.execute_with_set_cookies(request).await.map(|r| r.body)
    }

    /// Under `SCRAPE_DEBUG_HTTP`, log the effective outgoing UA once (replay header overrides the
    /// client default), so we can confirm the harvest fingerprint is browser-consistent.
    fn debug_log_user_agent(&self, request: &BuiltGraphqlRequest) {
        if std::env::var_os("SCRAPE_DEBUG_HTTP").is_none() {
            return;
        }
        static UA_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if UA_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let effective = request
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            .map(|(_, v)| v.as_str())
            .unwrap_or(self.user_agent.as_str());
        eprintln!("SCRAPE_DEBUG_HTTP: harvest user-agent = {effective}");
    }

    /// Execute POST and return body plus `Set-Cookie` pairs for jar refresh.
    pub async fn execute_with_set_cookies(
        &self,
        request: &BuiltGraphqlRequest,
    ) -> Result<ExecuteResponse, HttpError> {
        self.debug_log_user_agent(request);
        let mut server_attempts = 0u32;
        let mut rate_limit_attempts = 0u32;
        loop {
            let mut req = self
                .inner
                .post(&request.url)
                .body(request.body.clone())
                .header("content-type", "application/x-www-form-urlencoded");
            if !request.cookie_header.is_empty() {
                req = req.header("cookie", &request.cookie_header);
            }
            for (k, v) in &request.headers {
                if k.eq_ignore_ascii_case("content-type") || k.eq_ignore_ascii_case("cookie") {
                    continue;
                }
                req = req.header(k, v);
            }
            let response = req.send().await?;
            let status = response.status();
            let headers = response.headers().clone();
            let set_cookies = parse_set_cookie_headers(&headers);
            let body = response.text().await?;
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(HttpError::Auth);
            }
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                rate_limit_attempts = rate_limit_attempts.saturating_add(1);
                if rate_limit_attempts >= RATE_LIMIT_MAX_ATTEMPTS {
                    return Err(HttpError::HttpStatus {
                        status: status.as_u16(),
                        detail: truncate_body(&body),
                    });
                }
                sleep(Duration::from_millis(rate_limit_backoff_ms(
                    rate_limit_attempts,
                    &headers,
                )))
                .await;
                continue;
            }
            if status.is_server_error() {
                server_attempts = server_attempts.saturating_add(1);
                if server_attempts >= TRANSIENT_5XX_MAX_ATTEMPTS {
                    return Err(HttpError::HttpStatus {
                        status: status.as_u16(),
                        detail: truncate_body(&body),
                    });
                }
                let jitter_ms = TRANSIENT_5XX_RETRY_BASE_MS
                    .saturating_mul(1 << server_attempts.saturating_sub(1))
                    .saturating_add((status.as_u16() as u64) % 50);
                sleep(Duration::from_millis(jitter_ms)).await;
                continue;
            }
            if !status.is_success() {
                return Err(HttpError::HttpStatus {
                    status: status.as_u16(),
                    detail: truncate_body(&body),
                });
            }
            classify_harvest_response_auth(&body).inspect_err(|_e| {
                if std::env::var_os("SCRAPE_DEBUG_HTTP").is_some() {
                    let preview = truncate_body(&body);
                    eprintln!("SCRAPE_DEBUG_HTTP: auth/json gate failed: {preview}");
                }
            })?;
            if std::env::var_os("SCRAPE_DEBUG_HTTP").is_some() {
                let starts = body.trim_start();
                let kind = if starts.starts_with('{') {
                    "json"
                } else if starts.starts_with('<') {
                    "html"
                } else {
                    "other"
                };
                eprintln!(
                    "SCRAPE_DEBUG_HTTP: response kind={kind} len={} prefix={}",
                    body.len(),
                    truncate_body(&body.chars().take(200).collect::<String>())
                );
            }
            return Ok(ExecuteResponse { body, set_cookies });
        }
    }

    /// Build from artifact state, POST, apply `Set-Cookie`, and update replay state.
    pub async fn fetch_page(
        &self,
        artifact: &BootstrapArtifact,
        state: &mut GraphqlReplayState,
    ) -> Result<String, HttpError> {
        let built = build_graphql_request(artifact, state)?;
        let response = self.execute_with_set_cookies(&built).await?;
        state.apply_set_cookies(&response.set_cookies);
        state.apply_response(artifact, &response.body)?;
        Ok(response.body)
    }
}

/// GraphQL HTTP response body and parsed `Set-Cookie` pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecuteResponse {
    pub body: String,
    pub set_cookies: Vec<SetCookieDirective>,
}

fn rate_limit_backoff_ms(attempt: u32, headers: &reqwest::header::HeaderMap) -> u64 {
    if let Some(secs) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
    {
        return secs.saturating_mul(1000).min(RATE_LIMIT_RETRY_CAP_MS);
    }
    RATE_LIMIT_RETRY_BASE_MS
        .saturating_mul(1 << attempt.saturating_sub(1))
        .min(RATE_LIMIT_RETRY_CAP_MS)
}

fn truncate_body(body: &str) -> String {
    const MAX: usize = 512;
    if body.len() <= MAX {
        body.to_string()
    } else {
        let end = body.floor_char_boundary(MAX);
        format!("{}…", &body[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::artifact::read_json;
    use crate::http::graphql::classify_harvest_response_auth;
    use std::path::Path;

    #[test]
    fn user_agent_precedence_env_over_arg_over_default() {
        let _guard = crate::config::env_lock();
        std::env::set_var("HARVEST_UA", "custom-ua/1.0");
        assert_eq!(
            FacebookGraphqlClient::with_user_agent("Chrome-arg")
                .unwrap()
                .user_agent,
            "custom-ua/1.0"
        );
        std::env::remove_var("HARVEST_UA");
        assert_eq!(
            FacebookGraphqlClient::with_user_agent("Chrome-arg")
                .unwrap()
                .user_agent,
            "Chrome-arg"
        );
        assert_eq!(
            FacebookGraphqlClient::with_user_agent("").unwrap().user_agent,
            DEFAULT_HARVEST_UA
        );
        assert_eq!(
            FacebookGraphqlClient::new().unwrap().user_agent,
            "curl/8.5.0"
        );
    }

    #[test]
    fn rate_limit_backoff_ms_uses_retry_after_header() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "2".parse().unwrap());
        assert_eq!(rate_limit_backoff_ms(1, &headers), 2000);
        headers.insert(reqwest::header::RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(rate_limit_backoff_ms(1, &headers), RATE_LIMIT_RETRY_CAP_MS);
    }

    #[test]
    fn rate_limit_backoff_ms_exponential_without_header() {
        let headers = reqwest::header::HeaderMap::new();
        assert_eq!(rate_limit_backoff_ms(1, &headers), 500);
        assert_eq!(rate_limit_backoff_ms(2, &headers), 1000);
        assert_eq!(rate_limit_backoff_ms(3, &headers), 2000);
    }

    #[tokio::test]
    async fn execute_retries_429_before_success() {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicU32::new(0));
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let n = hits_bg.fetch_add(1, Ordering::SeqCst) + 1;
                let mut buf = vec![0u8; 8192];
                let _ = stream.read(&mut buf).await;
                let response = if n < 3 {
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":{}}"
                };
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        let client = FacebookGraphqlClient::new().expect("client");
        let request = BuiltGraphqlRequest {
            url: format!("http://{addr}/"),
            headers: HashMap::new(),
            body: "q=1".into(),
            cookie_header: String::new(),
        };
        let body = client
            .execute(&request)
            .await
            .expect("429 retries then 200");
        assert_eq!(body, "{\"data\":{}}");
        assert!(hits.load(Ordering::SeqCst) >= 3);
    }

    #[test]
    fn truncate_body_splits_on_char_boundary_not_byte() {
        let body = "é".repeat(300);
        let truncated = truncate_body(&body);
        assert!(truncated.is_char_boundary(truncated.len()));
        assert!(truncated.ends_with('…'));
    }

    /// Live replay: 10 sequential GraphQL pages from a saved operator bootstrap artifact.
    ///
    /// Requires env `BOOTSTRAP_ARTIFACT` pointing at a validated artifact from
    /// `scrape --bootstrap-only`. Skips when unset. Run manually:
    /// `BOOTSTRAP_ARTIFACT=/path/to/bootstrap.json cargo test ten_sequential_live_replays_from_artifact -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "manual live Facebook replay; set BOOTSTRAP_ARTIFACT to operator artifact path"]
    async fn ten_sequential_live_replays_from_artifact() {
        let path = match std::env::var("BOOTSTRAP_ARTIFACT") {
            Ok(p) if !p.trim().is_empty() => p,
            _ => {
                eprintln!(
                    "skip: set BOOTSTRAP_ARTIFACT to a bootstrap JSON from `scrape --bootstrap-only`"
                );
                return;
            }
        };
        let artifact = read_json(Path::new(&path)).expect("load bootstrap artifact");
        let client = FacebookGraphqlClient::new().expect("http client");
        let mut state = GraphqlReplayState::from_artifact(&artifact).expect("replay state");
        let mut cursors = Vec::new();
        for _ in 0..10 {
            let before = state.next_cursor.clone();
            let body = client
                .fetch_page(&artifact, &mut state)
                .await
                .expect("graphql page");
            classify_harvest_response_auth(&body).expect("no auth errors");
            let cursor = state.next_cursor.clone().expect("end_cursor after page");
            assert!(
                !cursors.contains(&cursor),
                "cursor must be distinct across pages"
            );
            cursors.push(cursor);
            if let Some(b) = before {
                assert_ne!(Some(b.as_str()), state.next_cursor.as_deref());
            }
        }
        assert_eq!(cursors.len(), 10);
    }
}
