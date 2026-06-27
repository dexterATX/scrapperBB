//! Minimal CDP client for Lightpanda bootstrap (PR1b + PR2).
//!
//! **Crate choice:** [`chromiumoxide`] — async Chrome DevTools Protocol over WebSocket,
//! compatible with Lightpanda's CDP endpoint (`LIGHTPANDA_WS`).
//!
//! Lightpanda returns no targets from `Target.getTargets` and `Browser::new_page` can hang
//! waiting for full page init. Smoke / bootstrap use `Target.createTarget` via `execute`
//! (same effect as puppeteer `createBrowserContext` + `newPage`, see reference `lp.js`).
//!
//! **Network capture (PR3):** Bootstrap listens for `Network.requestWillBeSent`,
//! `Network.loadingFinished`, and `Network.responseReceived` before `Network.getResponseBody`.
//! Lightpanda in PR1b smoke emits `loadingFinished`; `responseReceived` is subscribed as a
//! fallback per DESIGN when `loadingFinished` is delayed or reordered.

use chromiumoxide::browser::Browser;
use chromiumoxide::cdp::browser_protocol::network::{
    Cookie, CookieParam, EnableParams, GetCookiesParams, GetRequestPostDataParams,
    GetResponseBodyParams,
};
use chromiumoxide::cdp::browser_protocol::page::{GetFrameTreeParams, NavigateParams};
use chromiumoxide::cdp::browser_protocol::target::{CreateTargetParams, TargetId};
use chromiumoxide::page::Page;
use futures::StreamExt;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::task::JoinHandle;

/// Connect retry delay — parity with `lp.js:53–54`.
pub const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(1200);
/// Max wait for main-frame load after `Page.navigate` (reference `scrape.js` uses 60s `waitUntil: load`).
const NAVIGATION_LOAD_WAIT: Duration = Duration::from_secs(60);
/// Poll interval while waiting for post-navigate URL (Lightpanda-safe; avoids `wait_for_navigation`).
const NAVIGATION_URL_POLL: Duration = Duration::from_millis(500);

const PAGE_ATTACH_POLL: Duration = Duration::from_millis(50);
const PAGE_ATTACH_ATTEMPTS: u32 = 40;

#[derive(Debug, Error)]
pub enum CdpError {
    #[error("CDP error: {0}")]
    Cdp(#[from] chromiumoxide::error::CdpError),
    #[error("CDP handler task failed: {0}")]
    Handler(String),
    #[error("navigation failed: {0}")]
    Navigate(String),
    #[error("no page target available (call open_blank_page first)")]
    NoPage,
}

pub struct CdpSession {
    browser: Browser,
    handler_task: JoinHandle<()>,
    page: Option<Page>,
    /// Target from `createTarget` — used to re-attach after Lightpanda replaces the main frame.
    page_target_id: Option<TargetId>,
}

impl CdpSession {
    /// Connect to a CDP WebSocket URL with one retry after [`CONNECT_RETRY_DELAY`].
    pub async fn connect(ws_url: &str) -> Result<Self, CdpError> {
        match Self::connect_once(ws_url).await {
            Ok(session) => Ok(session),
            Err(first) => {
                tokio::time::sleep(CONNECT_RETRY_DELAY).await;
                let _ = first;
                Self::connect_once(ws_url).await
            }
        }
    }

    async fn connect_once(ws_url: &str) -> Result<Self, CdpError> {
        let (browser, mut handler) = Browser::connect(ws_url).await?;
        let handler_task = tokio::spawn(async move {
            while let Some(evt) = handler.next().await {
                if evt.is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            browser,
            handler_task,
            page: None,
            page_target_id: None,
        })
    }

    /// Open a page at `about:blank` in a fresh incognito context (Lightpanda-safe `createTarget`).
    pub async fn open_blank_page(&mut self) -> Result<(), CdpError> {
        self.browser.start_incognito_context().await?;
        let target_id = self
            .browser
            .execute(CreateTargetParams::new("about:blank"))
            .await?
            .result
            .target_id;
        let page = self.wait_for_page(target_id.clone()).await?;
        self.page_target_id = Some(target_id);
        self.page = Some(page);
        Ok(())
    }

    /// Resync chromiumoxide's frame map from the live target (external CDP command, no nav watcher).
    pub async fn sync_frame_tree(&mut self) -> Result<(), CdpError> {
        let page = self.page_required()?;
        page.execute(GetFrameTreeParams::default()).await?;
        Ok(())
    }

    /// Re-attach the page handle when the main frame id was invalidated mid-navigation.
    pub(crate) async fn refresh_page(&mut self) -> Result<(), CdpError> {
        if let Some(target_id) = self.page_target_id.clone() {
            if let Ok(page) = self.wait_for_page(target_id).await {
                self.page = Some(page);
                return Ok(());
            }
        }
        if let Ok(pages) = self.browser.pages().await {
            if let Some(page) = pages.into_iter().next() {
                self.page_target_id = Some(page.target_id().clone());
                self.page = Some(page);
                return Ok(());
            }
        }
        Err(CdpError::NoPage)
    }

    async fn wait_for_page(&self, target_id: TargetId) -> Result<Page, CdpError> {
        for _ in 0..PAGE_ATTACH_ATTEMPTS {
            if let Ok(page) = self.browser.get_page(target_id.clone()).await {
                return Ok(page);
            }
            tokio::time::sleep(PAGE_ATTACH_POLL).await;
        }
        Err(CdpError::Navigate(
            "timed out waiting for createTarget page attachment".into(),
        ))
    }

    /// Override user agent on the active page (`lp.js:59` `page.setUserAgent`).
    pub async fn set_user_agent(&self, user_agent: &str) -> Result<(), CdpError> {
        let page = self.page.as_ref().ok_or(CdpError::NoPage)?;
        page.set_user_agent(user_agent).await?;
        Ok(())
    }

    /// Set cookies on the browser jar (`lp.js:61–62` `page.setCookie`, domain/path on each cookie).
    pub async fn set_cookies(&self, cookies: Vec<CookieParam>) -> Result<(), CdpError> {
        if cookies.is_empty() {
            return Ok(());
        }
        self.browser.set_cookies(cookies).await?;
        Ok(())
    }

    pub fn browser(&self) -> &Browser {
        &self.browser
    }

    pub fn page(&self) -> Option<&Page> {
        self.page.as_ref()
    }

    pub fn page_required(&self) -> Result<&Page, CdpError> {
        self.page.as_ref().ok_or(CdpError::NoPage)
    }

    /// `Network.enable` with a large post-data cap so `requestWillBeSent` can carry bodies.
    pub async fn enable_network(&mut self) -> Result<(), CdpError> {
        const MAX: u32 = 6;
        let params = EnableParams::builder()
            .max_post_data_size(10 * 1024 * 1024)
            .build();
        for attempt in 0..MAX {
            let page = self.page_required()?;
            match page.execute(params.clone()).await {
                Ok(_) => return Ok(()),
                Err(e) if is_frame_id_lost(&e) && attempt + 1 < MAX => {
                    self.sync_frame_tree().await?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(CdpError::NoPage)
    }

    /// After cross-origin navigation: resync frames, then enable Network domain on the live page.
    pub async fn prepare_capture_after_navigation(&mut self) -> Result<(), CdpError> {
        self.sync_frame_tree().await?;
        self.enable_network().await?;
        Ok(())
    }

    pub async fn navigate(&mut self, url: &str) -> Result<(), CdpError> {
        self.start_navigation(url).await?;

        // Poll `location.href` until the document reaches the target surface (marketplace URLs
        // must show `/marketplace/`, not merely `facebook.com` — login pages satisfy the host only).
        let deadline = Instant::now() + NAVIGATION_LOAD_WAIT;
        let js_nav_after = Instant::now() + Duration::from_secs(4);
        let expect_host = url
            .trim()
            .strip_prefix("http://")
            .or_else(|| url.trim().strip_prefix("https://"))
            .and_then(|rest| rest.split('/').next())
            .unwrap_or("facebook.com")
            .to_ascii_lowercase();
        let expect_marketplace = url.contains("/marketplace/");

        let mut stale_reads = 0u32;
        let mut login_reads = 0u32;
        let mut js_nav_used = false;
        while Instant::now() < deadline {
            tokio::time::sleep(NAVIGATION_URL_POLL).await;
            let current = match self.resolve_document_url().await {
                Ok(u) => u,
                Err(e) if cdp_error_is_frame_id_lost(&e) => {
                    let _ = self.refresh_page().await;
                    let _ = self.sync_frame_tree().await;
                    continue;
                }
                Err(_) => continue,
            };
            let cur = current.to_ascii_lowercase();
            if cur == "about:blank" || cur.is_empty() {
                stale_reads = stale_reads.saturating_add(1);
                if !js_nav_used && Instant::now() >= js_nav_after {
                    js_nav_used = true;
                    let _ = self.navigate_via_js(url).await;
                    let _ = self.start_navigation(url).await;
                } else if stale_reads.is_multiple_of(6) {
                    let _ = self.refresh_page().await;
                    let _ = self.sync_frame_tree().await;
                }
                continue;
            }
            stale_reads = 0;
            if cur.contains("/login") {
                login_reads = login_reads.saturating_add(1);
                if login_reads >= 20 {
                    return Err(CdpError::Navigate(
                        "facebook login redirect — re-export cookies.json (session invalid)"
                            .into(),
                    ));
                }
                continue;
            }
            login_reads = 0;
            if !(cur.contains(&expect_host) || cur.contains("facebook.com")) {
                continue;
            }
            if expect_marketplace && !cur.contains("/marketplace/") {
                continue;
            }
            return Ok(());
        }
        let last = self.resolve_document_url().await.unwrap_or_default();
        Err(CdpError::Navigate(format!(
            "navigation timed out waiting for URL (expected host {expect_host}{}); last={last}",
            if expect_marketplace {
                ", path /marketplace/"
            } else {
                ""
            }
        )))
    }

    /// Kick off navigation (`page.goto` first — raw `Page.navigate` often leaves Lightpanda on `about:blank`).
    async fn start_navigation(&mut self, url: &str) -> Result<(), CdpError> {
        let nav_params = NavigateParams::builder()
            .url(url)
            .build()
            .map_err(CdpError::Navigate)?;
        let page = self.page_required()?;
        match page.goto(nav_params.clone()).await {
            Ok(_page) => Ok(()),
            Err(e) if is_frame_id_lost(&e) => {
                let _ = self.refresh_page().await;
                let _ = self.sync_frame_tree().await;
                let _ = self.page_required()?.goto(nav_params).await?;
                Ok(())
            }
            Err(_) => self
                .page_required()?
                .execute(nav_params)
                .await
                .map(|_| ())
                .map_err(Into::into),
        }
    }

    async fn navigate_via_js(&mut self, url: &str) -> Result<(), CdpError> {
        let page = self.page_required()?;
        page.evaluate(format!("window.location.assign({url:?})"))
            .await?;
        Ok(())
    }

    pub async fn current_url(&mut self) -> Result<String, CdpError> {
        self.resolve_document_url().await
    }

    /// CDP frame URL when available; falls back to `location.href` after frame-tree resync.
    async fn resolve_document_url(&mut self) -> Result<String, CdpError> {
        const MAX: u32 = 6;
        for attempt in 0..MAX {
            match self.read_document_url_once().await {
                Ok(url) if url != "about:blank" && !url.is_empty() => return Ok(url),
                Ok(url) => return Ok(url),
                Err(CdpError::Cdp(e)) if is_frame_id_lost(&e) && attempt + 1 < MAX => {
                    self.sync_frame_tree().await?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(CdpError::Cdp(e)) if is_frame_id_lost(&e) => {
                    self.sync_frame_tree().await?;
                    return self.read_document_url_once().await;
                }
                Err(e) => return Err(e),
            }
        }
        Err(CdpError::NoPage)
    }

    async fn read_document_url_once(&self) -> Result<String, CdpError> {
        let page = self.page_required()?;
        match page.url().await {
            Ok(Some(url)) if url != "about:blank" && !url.is_empty() => Ok(url),
            Ok(opt) => {
                let blank = opt.unwrap_or_else(|| "about:blank".into());
                match document_url(page).await {
                    Ok(href) if href != "about:blank" && !href.is_empty() => Ok(href),
                    Ok(_) | Err(_) => Ok(blank),
                }
            }
            Err(e) if is_frame_id_lost(&e) => document_url(page).await,
            Err(e) => Err(e.into()),
        }
    }

    pub async fn page_title(&mut self) -> Result<String, CdpError> {
        const MAX: u32 = 6;
        for attempt in 0..MAX {
            let page = self.page_required()?;
            match page.get_title().await {
                Ok(title) => return Ok(title.unwrap_or_default()),
                Err(e) if is_frame_id_lost(&e) && attempt + 1 < MAX => {
                    self.sync_frame_tree().await?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(CdpError::NoPage)
    }

    pub async fn get_request_post_data(
        &self,
        request_id: chromiumoxide::cdp::browser_protocol::network::RequestId,
    ) -> Result<String, CdpError> {
        let page = self.page_required()?;
        let resp = page
            .execute(GetRequestPostDataParams::new(request_id))
            .await?;
        Ok(resp.result.post_data)
    }

    pub async fn get_response_body(
        &self,
        request_id: chromiumoxide::cdp::browser_protocol::network::RequestId,
    ) -> Result<String, CdpError> {
        let page = self.page_required()?;
        let resp = page.execute(GetResponseBodyParams::new(request_id)).await?;
        decode_response_body(&resp.result.body, resp.result.base64_encoded)
    }

    /// Snapshot browser cookies after navigation (CDP `Network.getCookies`).
    pub async fn get_network_cookies(&self, urls: &[String]) -> Result<Vec<Cookie>, CdpError> {
        let page = self.page_required()?;
        let params = GetCookiesParams::builder()
            .urls(urls.iter().cloned())
            .build();
        let resp = page.execute(params).await?;
        Ok(resp.result.cookies)
    }

    /// `Page.evaluate` with frame refresh retries (Lightpanda invalidates frame ids mid-capture).
    pub async fn evaluate_expression(&mut self, expression: &str, label: &str) -> Result<(), CdpError> {
        const MAX: u32 = 6;
        for attempt in 0..MAX {
            if attempt > 0 {
                self.refresh_page().await?;
                self.sync_frame_tree().await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let page = self.page_required()?;
            match page.evaluate(expression).await {
                Ok(_) => return Ok(()),
                Err(e) if is_frame_id_lost(&e) && attempt + 1 < MAX => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(CdpError::Navigate(format!("{label}: frame retry exhausted")))
    }

    /// `Page.add_init_script` with frame refresh retries.
    pub async fn add_init_script_expression(
        &mut self,
        script: &str,
        label: &str,
    ) -> Result<(), CdpError> {
        const MAX: u32 = 6;
        for attempt in 0..MAX {
            if attempt > 0 {
                self.refresh_page().await?;
                self.sync_frame_tree().await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let page = self.page_required()?;
            match page.add_init_script(script).await {
                Ok(_) => return Ok(()),
                Err(e) if is_frame_id_lost(&e) && attempt + 1 < MAX => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(CdpError::Navigate(format!("{label}: frame retry exhausted")))
    }

    pub async fn close(mut self) -> Result<(), CdpError> {
        if let Some(page) = self.page.take() {
            let _ = page.close().await;
        }
        let _ = self.browser.quit_incognito_context().await;
        let _ = self.browser.close().await;
        match tokio::time::timeout(Duration::from_secs(5), self.handler_task).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(CdpError::Handler(e.to_string())),
            Err(_) => Err(CdpError::Handler("handler task timed out".into())),
        }
    }
}

fn is_frame_id_lost(err: &chromiumoxide::error::CdpError) -> bool {
    err.to_string().to_ascii_lowercase().contains("frameid")
}

fn cdp_error_is_frame_id_lost(err: &CdpError) -> bool {
    match err {
        CdpError::Cdp(e) => is_frame_id_lost(e),
        _ => err.to_string().to_ascii_lowercase().contains("frameid"),
    }
}

/// Read `location.href` when chromiumoxide's frame map is stale (Lightpanda post-nav).
async fn document_url(page: &Page) -> Result<String, CdpError> {
    let result = page.evaluate("location.href").await?;
    let href: String = result
        .into_value()
        .map_err(|e| CdpError::Navigate(format!("location.href: {e}")))?;
    Ok(href)
}

/// End-to-end smoke: connect → `about:blank` → disconnect.
fn decode_response_body(body: &str, base64_encoded: bool) -> Result<String, CdpError> {
    if !base64_encoded {
        return Ok(body.to_string());
    }
    use base64::prelude::BASE64_STANDARD;
    use base64::Engine;
    let bytes = BASE64_STANDARD
        .decode(body)
        .map_err(|e| CdpError::Navigate(format!("base64 decode response body: {e}")))?;
    String::from_utf8(bytes).map_err(|e| CdpError::Navigate(format!("utf8 response body: {e}")))
}

pub async fn smoke_lightpanda(ws_url: &str) -> Result<(), CdpError> {
    let mut session = CdpSession::connect(ws_url).await?;
    session.open_blank_page().await?;
    session.close().await
}
