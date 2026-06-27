//! HTTP harvest errors mapped to CLI exit codes (PR5 subset).
//!
//! **Display:** [`fmt::Display`] delegates to [`HttpError::operator_message`] (no raw HTTP bodies).
//! **Debug:** Sensitive payloads are redacted — see [`fmt::Debug`] impl (policy: never log
//! `HttpStatus.detail`, truncate [`Build`] text, opaque [`Transport`]/[`Json`]).
//!
//! **`Error::source`:** [`Transport`](HttpError::Transport) and [`Json`](HttpError::Json) still
//! expose underlying `reqwest` / `serde_json` errors for programmatic inspection (e.g. `?` in
//! tests). Operator stderr uses [`operator_message`](HttpError::operator_message) only; changing
//! `source()` to `None` would break error-chain debugging — **intentionally unchanged**.

use std::fmt;

/// Optional harvest budget snapshot for operator messages (sub-budget 5xx hints).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarvestBudgetSnapshot {
    pub five_xx: u32,
    pub errors: u32,
    pub http_5xx_budget: u32,
    pub http_error_budget: u32,
}

/// HTTP-phase failure surfaced to the harvest loop and CLI.
pub enum HttpError {
    Build(String),
    Auth,
    MissingSpin(String),
    Transport(reqwest::Error),
    HttpStatus { status: u16, detail: String },
    ServerExhausted { five_xx: u32, limit: u32 },
    RateLimitCapExceeded { continues: u32, limit: u32 },
    Json(serde_json::Error),
    ErrorBudget { errors: u32, limit: u32 },
}

impl fmt::Debug for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::Build(msg) => f
                .debug_tuple("Build")
                .field(&format!("<withheld {} chars>", msg.len()))
                .finish(),
            HttpError::Auth => f.write_str("Auth"),
            HttpError::MissingSpin(msg) => f
                .debug_tuple("MissingSpin")
                .field(&format!("<withheld {} chars>", msg.len()))
                .finish(),
            HttpError::Transport(_) => f.write_str("Transport(<withheld>)"),
            HttpError::HttpStatus { status, detail } => f
                .debug_struct("HttpStatus")
                .field("status", status)
                .field("detail", &format!("<withheld {} bytes>", detail.len()))
                .finish(),
            HttpError::ServerExhausted { five_xx, limit } => f
                .debug_struct("ServerExhausted")
                .field("five_xx", five_xx)
                .field("limit", limit)
                .finish(),
            HttpError::RateLimitCapExceeded { continues, limit } => f
                .debug_struct("RateLimitCapExceeded")
                .field("continues", continues)
                .field("limit", limit)
                .finish(),
            HttpError::Json(_) => f.write_str("Json(<withheld>)"),
            HttpError::ErrorBudget { errors, limit } => f
                .debug_struct("ErrorBudget")
                .field("errors", errors)
                .field("limit", limit)
                .finish(),
        }
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.operator_message())
    }
}

impl std::error::Error for HttpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            HttpError::Transport(e) => Some(e),
            HttpError::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl HttpError {
    /// Exit codes aligned with DESIGN.md harvest precedence (PR5+).
    ///
    /// Transient **5xx** [`HttpStatus`](HttpError::HttpStatus) before [`ServerExhausted`] maps to **4**
    /// so the dedicated 5xx budget can exhaust first (exit **5** only via [`ServerExhausted`]).
    pub fn exit_code(&self) -> i32 {
        match self {
            HttpError::Auth | HttpError::MissingSpin(_) => 3,
            HttpError::ErrorBudget { .. } | HttpError::RateLimitCapExceeded { .. } => 4,
            HttpError::ServerExhausted { .. } => 5,
            HttpError::Build(_)
            | HttpError::Transport(_)
            | HttpError::Json(_)
            | HttpError::HttpStatus { .. } => 4,
        }
    }

    /// Operator-safe message for stderr (no raw HTTP body snippets).
    pub fn operator_message(&self) -> String {
        self.operator_message_with_budget(None)
    }

    /// Internal failure detail for `SCRAPE_DEBUG_HTTP` diagnostics ONLY.
    ///
    /// Returns the withheld inner message (which may contain tokens/body fragments), so callers must
    /// gate this behind the explicit debug flag and never use it in default operator logs.
    pub fn debug_detail(&self) -> Option<String> {
        match self {
            HttpError::Build(m) | HttpError::MissingSpin(m) => Some(m.clone()),
            HttpError::HttpStatus { status, detail } => {
                let d: String = detail.chars().take(300).collect();
                Some(format!("HTTP {status}: {d}"))
            }
            HttpError::Transport(e) => Some(e.to_string()),
            HttpError::Json(e) => Some(e.to_string()),
            _ => None,
        }
    }

    /// Compact stderr for a tolerated harvest failure (error kind + budget counters only).
    pub fn tolerated_continue_line(
        &self,
        next_page: u32,
        snapshot: HarvestBudgetSnapshot,
    ) -> String {
        let kind = self.tolerated_failure_kind();
        let budget = self.tolerated_failure_budget_suffix(snapshot);
        format!("harvest: page {next_page} {kind}{budget}, continuing")
    }

    fn tolerated_failure_kind(&self) -> String {
        match self {
            HttpError::HttpStatus { status, .. } if *status == 429 => "rate limit".into(),
            HttpError::HttpStatus { status, .. } => format!("HTTP {status}"),
            HttpError::Build(_) => "build".into(),
            HttpError::Transport(_) => "transport".into(),
            HttpError::Json(_) => "json parse".into(),
            HttpError::Auth => "auth".into(),
            HttpError::MissingSpin(_) => "missing spin".into(),
            HttpError::ServerExhausted { .. } => "5xx budget exhausted".into(),
            HttpError::RateLimitCapExceeded { .. } => "rate limit cap exceeded".into(),
            HttpError::ErrorBudget { .. } => "error budget exhausted".into(),
        }
    }

    fn tolerated_failure_budget_suffix(&self, snapshot: HarvestBudgetSnapshot) -> String {
        match self {
            HttpError::HttpStatus { status, .. } if *status == 429 => String::new(),
            HttpError::HttpStatus { status, .. } if *status >= 500 => {
                format!(" (5xx {}/{})", snapshot.five_xx, snapshot.http_5xx_budget)
            }
            _ => format!(
                " (errors {}/{})",
                snapshot.errors, snapshot.http_error_budget
            ),
        }
    }

    /// Like [`operator_message`](Self::operator_message) with optional live budget counters.
    pub fn operator_message_with_budget(&self, ctx: Option<HarvestBudgetSnapshot>) -> String {
        match self {
            HttpError::Build(_) => build_operator_message(),
            HttpError::Auth => "login or checkpoint detected in GraphQL response".into(),
            HttpError::MissingSpin(_) => {
                "missing required spin tokens after page 1 (details withheld from logs)".into()
            }
            HttpError::Transport(_) => "HTTP transport error (details withheld from logs)".into(),
            HttpError::HttpStatus { status, .. } if *status == 429 => {
                "HTTP status 429 (rate limit; retries exhausted; not counted toward harvest error budget; response body withheld)".into()
            }
            HttpError::HttpStatus { status, .. } if *status >= 500 => {
                if let Some(c) = ctx {
                    format!(
                        "HTTP status {status} (5xx recorded {}/{}; exit 4 until 5xx budget exhausted; response body withheld)",
                        c.five_xx, c.http_5xx_budget
                    )
                } else {
                    format!(
                        "HTTP status {status} (5xx recorded toward dedicated budget; response body withheld)"
                    )
                }
            }
            HttpError::HttpStatus { status, .. } => {
                format!("HTTP status {status} (response body withheld from logs)")
            }
            HttpError::ServerExhausted { five_xx, limit } => {
                format!("harvest HTTP 5xx budget exhausted ({five_xx}/{limit})")
            }
            HttpError::Json(_) => "JSON parse error (details withheld from logs)".into(),
            HttpError::ErrorBudget { errors, limit } => {
                format!("harvest error budget exhausted ({errors}/{limit})")
            }
            HttpError::RateLimitCapExceeded { continues, limit } => {
                format!("harvest rate-limit continue cap exceeded ({continues}/{limit})")
            }
        }
    }
}

/// Operator-safe summary for [`HttpError::Build`] (internal detail kept in enum only).
fn build_operator_message() -> String {
    "GraphQL harvest build failed (details withheld from logs)".into()
}

impl From<reqwest::Error> for HttpError {
    fn from(value: reqwest::Error) -> Self {
        HttpError::Transport(value)
    }
}

impl From<serde_json::Error> for HttpError {
    fn from(value: serde_json::Error) -> Self {
        HttpError::Json(value)
    }
}

impl From<crate::export::ExportError> for HttpError {
    fn from(value: crate::export::ExportError) -> Self {
        HttpError::Build(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_code_maps_to_design_http_phase() {
        struct Case {
            err: HttpError,
            code: i32,
        }

        let json_err = serde_json::from_str::<()>("not json").unwrap_err();
        let transport_err = {
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            let reqwest_err = rt
                .block_on(async {
                    reqwest::Client::new()
                        .get("http://127.0.0.1:1")
                        .send()
                        .await
                })
                .expect_err("connection should fail");
            HttpError::Transport(reqwest_err)
        };

        let cases = [
            Case {
                err: HttpError::Auth,
                code: 3,
            },
            Case {
                err: HttpError::MissingSpin("missing spin".into()),
                code: 3,
            },
            Case {
                err: HttpError::ErrorBudget {
                    errors: 10,
                    limit: 10,
                },
                code: 4,
            },
            Case {
                err: HttpError::RateLimitCapExceeded {
                    continues: 32,
                    limit: 32,
                },
                code: 4,
            },
            Case {
                err: HttpError::Build("build failed".into()),
                code: 4,
            },
            Case {
                err: transport_err,
                code: 4,
            },
            Case {
                err: HttpError::Json(json_err),
                code: 4,
            },
            Case {
                err: HttpError::HttpStatus {
                    status: 404,
                    detail: "not found".into(),
                },
                code: 4,
            },
            Case {
                err: HttpError::ServerExhausted {
                    five_xx: 5,
                    limit: 5,
                },
                code: 5,
            },
            Case {
                err: HttpError::HttpStatus {
                    status: 502,
                    detail: "bad gateway".into(),
                },
                code: 4,
            },
        ];

        for case in cases {
            assert_eq!(
                case.err.exit_code(),
                case.code,
                "exit_code for {:?}",
                case.err
            );
        }
    }

    #[test]
    fn display_delegates_to_operator_message() {
        let err = HttpError::HttpStatus {
            status: 503,
            detail: "internal-debug-detail".into(),
        };
        assert!(!format!("{err}").contains("internal-debug-detail"));
        assert_eq!(format!("{err}"), err.operator_message());
        let err = HttpError::ServerExhausted {
            five_xx: 2,
            limit: 5,
        };
        assert_eq!(format!("{err}"), err.operator_message());
    }

    #[test]
    fn operator_message_withholds_http_status_body() {
        let err = HttpError::HttpStatus {
            status: 503,
            detail: "secret-token-in-body".into(),
        };
        let msg = err.operator_message();
        assert!(!msg.contains("secret-token"));
        assert!(msg.contains("503"));
        assert!(msg.contains("withheld"));
    }

    #[test]
    fn operator_message_5xx_includes_budget_hint_with_context() {
        let err = HttpError::HttpStatus {
            status: 503,
            detail: "secret-body".into(),
        };
        let msg = err.operator_message_with_budget(Some(HarvestBudgetSnapshot {
            five_xx: 2,
            errors: 0,
            http_5xx_budget: 5,
            http_error_budget: 10,
        }));
        assert!(msg.contains("2/5"));
        assert!(!msg.contains("secret-body"));
    }

    #[test]
    fn operator_message_budget_terminal_includes_counts() {
        let err = HttpError::ServerExhausted {
            five_xx: 5,
            limit: 5,
        };
        assert!(err.operator_message().contains("5/5"));
        let err = HttpError::ErrorBudget {
            errors: 3,
            limit: 3,
        };
        assert!(err.operator_message().contains("3/3"));
    }

    #[test]
    fn operator_message_build_withholds_internal_detail() {
        let err = HttpError::Build(
            "page1 listing count mismatch: artifact page1ListingCount is 5, parsed 2 unique listings"
                .into(),
        );
        let msg = err.operator_message();
        assert!(!msg.contains("page1ListingCount"));
        assert!(!msg.contains("parsed 2"));
        assert!(msg.contains("withheld"));
    }

    #[test]
    fn operator_message_rate_limit_cap_includes_counts_not_detail() {
        let err = HttpError::RateLimitCapExceeded {
            continues: 32,
            limit: 32,
        };
        let msg = err.operator_message();
        assert!(msg.contains("32/32"));
        assert!(msg.contains("rate-limit continue cap"));
    }

    #[test]
    fn tolerated_continue_line_omits_build_detail() {
        let err = HttpError::Build("secret-token-in-build".into());
        let line = err.tolerated_continue_line(
            2,
            HarvestBudgetSnapshot {
                five_xx: 0,
                errors: 1,
                http_5xx_budget: 5,
                http_error_budget: 10,
            },
        );
        assert!(!line.contains("secret-token"));
        assert!(line.contains("build"));
        assert!(line.contains("errors 1/10"));
    }

    #[test]
    fn tolerated_continue_line_5xx_shows_5xx_counter() {
        let err = HttpError::HttpStatus {
            status: 503,
            detail: "body-with-secret".into(),
        };
        let line = err.tolerated_continue_line(
            3,
            HarvestBudgetSnapshot {
                five_xx: 2,
                errors: 0,
                http_5xx_budget: 5,
                http_error_budget: 10,
            },
        );
        assert!(!line.contains("body-with-secret"));
        assert!(line.contains("HTTP 503"));
        assert!(line.contains("5xx 2/5"));
    }

    #[test]
    fn debug_redacts_sensitive_variants() {
        let err = HttpError::HttpStatus {
            status: 503,
            detail: "secret-body".into(),
        };
        let dbg = format!("{err:?}");
        assert!(!dbg.contains("secret-body"));
        let err = HttpError::Build("secret build".into());
        let dbg = format!("{err:?}");
        assert!(!dbg.contains("secret build"));
        assert!(dbg.contains("withheld"));
    }
}
