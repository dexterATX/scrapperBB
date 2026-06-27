//! [`SessionBundle`] — authenticated Lightpanda session facade over [`CdpSession`].
//!
//! Mirrors reference `lp.js:newSession` (connect retry, incognito page, UA, cookies).

use crate::bootstrap::cdp::{CdpError, CdpSession};
use crate::config::AppConfig;
use crate::session::cookies::{self, CookieError};
use chromiumoxide::cdp::browser_protocol::network::CookieParam;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("Lightpanda WS not configured (missing .token or LIGHTPANDA_WS env)")]
    NoWs,
    #[error(transparent)]
    Cdp(#[from] CdpError),
    #[error(transparent)]
    Cookies(#[from] CookieError),
}

/// Pre-authenticated CDP session (UA + cookies applied), ready for bootstrap capture.
pub struct SessionBundle {
    session: CdpSession,
    user_agent: String,
    cookies: Vec<CookieParam>,
}

impl SessionBundle {
    /// Connect, open `about:blank`, set UA and cookies — parity with `lp.js:newSession`.
    pub async fn open(config: &AppConfig) -> Result<Self, SessionError> {
        let ws = config.lightpanda_ws.as_deref().ok_or(SessionError::NoWs)?;
        Self::open_with_ws(config, ws).await
    }

    /// Same as [`open`](Self::open) but WS URL supplied explicitly (tests).
    pub async fn open_with_ws(config: &AppConfig, ws_url: &str) -> Result<Self, SessionError> {
        let cookies = cookies::load_cookies(&config.cookies_path)?;
        let mut session = CdpSession::connect(ws_url).await?;
        session.open_blank_page().await?;
        session.set_user_agent(&config.user_agent).await?;
        session.set_cookies(cookies.clone()).await?;
        Ok(Self {
            session,
            user_agent: config.user_agent.clone(),
            cookies,
        })
    }

    /// Open using cookies JSON already in memory (unit tests).
    pub async fn open_with_cookies_json(
        config: &AppConfig,
        ws_url: &str,
        cookies_json: &str,
    ) -> Result<Self, SessionError> {
        let cookies = cookies::parse_cookies_json(cookies_json)?;
        let mut session = CdpSession::connect(ws_url).await?;
        session.open_blank_page().await?;
        session.set_user_agent(&config.user_agent).await?;
        session.set_cookies(cookies.clone()).await?;
        Ok(Self {
            session,
            user_agent: config.user_agent.clone(),
            cookies,
        })
    }

    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    pub fn cookies(&self) -> &[CookieParam] {
        &self.cookies
    }

    pub fn cdp(&mut self) -> &mut CdpSession {
        &mut self.session
    }

    pub async fn close(self) -> Result<(), SessionError> {
        self.session.close().await?;
        Ok(())
    }
}

/// Re-export for callers documenting retry parity.
pub use crate::bootstrap::cdp::CONNECT_RETRY_DELAY as LP_CONNECT_RETRY_DELAY;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::cdp::CONNECT_RETRY_DELAY;
    use crate::config::AppConfig;
    use std::path::PathBuf;

    #[test]
    fn connect_retry_delay_matches_lp_js() {
        assert_eq!(CONNECT_RETRY_DELAY.as_millis(), 1200);
    }

    #[test]
    fn open_fails_without_ws() {
        let _guard = crate::config::env_lock();
        let mut cfg = AppConfig::from_env();
        cfg.lightpanda_ws = None;
        cfg.token_path = PathBuf::from("/nonexistent-token-for-pr2-test");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(SessionBundle::open(&cfg));
        assert!(matches!(result, Err(SessionError::NoWs)));
    }
}
