//! Lightpanda session: cookie loading + [`SessionBundle`] over CDP.

mod bundle;
mod cookies;

pub use bundle::{SessionBundle, SessionError, LP_CONNECT_RETRY_DELAY};
pub use cookies::{
    fb_cookie_param, load_cookies, merge_cookie_jar_into_json, parse_cookies_json,
    save_cookies_json, CookieError, FB_COOKIE_DOMAIN, FB_COOKIE_PATH,
};
