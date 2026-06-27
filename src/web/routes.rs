//! HTTP routes for the operator UI.

use crate::config::AppConfig;
use crate::pipeline::{build_search_url_from_query_location, is_full_search_url};
use crate::web::runner;
use crate::web::state::{AppState, JobStatus};
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::{Response, Sse};
use axum::routing::get;
use axum::{Json, Router};
use futures::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tower_http::services::ServeDir;
use uuid::Uuid;

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub scrape_bin: String,
    pub output_dir: String,
    pub lightpanda_configured: bool,
    pub cookies_present: bool,
    pub cookies_path: String,
    /// `cookies.json` last-modified timestamp (RFC3339), when the file exists.
    pub cookies_modified: Option<String>,
    /// Seconds since `cookies.json` was last written.
    pub cookies_age_seconds: Option<u64>,
    /// True when the on-disk cookies are old enough that Facebook likely rotated the session.
    pub cookies_stale: bool,
    /// Human-readable session/freshness warnings for the operator.
    pub warnings: Vec<String>,
}

/// Cookies/bootstrap older than this likely outlived Facebook's session rotation window.
const SESSION_STALE_AFTER_SECS: u64 = 25 * 60;

#[derive(Debug, Deserialize)]
pub struct StartJobRequest {
    pub kind: String,
    pub search_url: Option<String>,
    pub query: Option<String>,
    pub location: Option<String>,
    pub artifact: Option<String>,
    pub max_pages: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct StartJobResponse {
    pub job_id: Uuid,
}

#[derive(Debug, Serialize)]
pub struct ArtifactEntry {
    pub name: String,
    pub kind: String,
    pub size_bytes: u64,
    pub modified: String,
}

pub fn router(state: Arc<AppState>, asset_dir: PathBuf) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/jobs", get(list_jobs).post(start_job))
        .route("/api/jobs/{id}", get(get_job))
        .route("/api/jobs/{id}/stream", get(stream_job))
        .route("/api/artifacts", get(list_artifacts))
        .route("/api/artifacts/{name}", get(download_artifact))
        .fallback_service(ServeDir::new(asset_dir).append_index_html_on_directories(true))
        .with_state(state)
}

async fn status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    let cfg = &state.config;
    let cookies_present = cfg.cookies_path.is_file();
    let cookies_age_seconds = file_age_seconds(&cfg.cookies_path);
    let cookies_modified = file_modified_rfc3339(&cfg.cookies_path);
    let cookies_stale = cookies_age_seconds.is_some_and(|s| s > SESSION_STALE_AFTER_SECS);

    let mut warnings = Vec::new();
    if !cookies_present {
        warnings.push(format!(
            "cookies.json not found at {}",
            cfg.cookies_path.display()
        ));
    } else if cookies_stale {
        warnings.push(format!(
            "cookies.json is {} min old; Facebook rotates sessions ~every 30 min — re-export cookies and run a fresh bootstrap before a live run",
            cookies_age_seconds.unwrap_or(0) / 60
        ));
    }
    if let Some(age) = newest_bootstrap_age_seconds(cfg) {
        if age > SESSION_STALE_AFTER_SECS {
            warnings.push(format!(
                "newest bootstrap artifact is {} min old; --http-only replays may fail auth — run a fresh bootstrap",
                age / 60
            ));
        }
    }

    Json(StatusResponse {
        scrape_bin: state.scrape_bin.display().to_string(),
        output_dir: cfg.output_dir.display().to_string(),
        lightpanda_configured: cfg.lightpanda_ws.is_some(),
        cookies_present,
        cookies_path: cfg.cookies_path.display().to_string(),
        cookies_modified,
        cookies_age_seconds,
        cookies_stale,
        warnings,
    })
}

fn file_age_seconds(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    modified.elapsed().ok().map(|d| d.as_secs())
}

fn file_modified_rfc3339(path: &Path) -> Option<String> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(chrono::DateTime::<chrono::Utc>::from(modified).to_rfc3339())
}

/// Age (seconds) of the most recently written `bootstrap-*.json` in the output dir, if any.
fn newest_bootstrap_age_seconds(config: &AppConfig) -> Option<u64> {
    let read = std::fs::read_dir(&config.output_dir).ok()?;
    let mut newest: Option<std::time::SystemTime> = None;
    for ent in read.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if name.starts_with("bootstrap-") && name.ends_with(".json") {
            if let Ok(modified) = ent.metadata().and_then(|m| m.modified()) {
                if newest.is_none_or(|n| modified > n) {
                    newest = Some(modified);
                }
            }
        }
    }
    newest.and_then(|t| t.elapsed().ok()).map(|d| d.as_secs())
}

async fn list_jobs(State(state): State<Arc<AppState>>) -> Json<Vec<crate::web::state::JobView>> {
    Json(state.list_jobs().await)
}

async fn get_job(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<Uuid>,
) -> Result<Json<crate::web::state::JobView>, StatusCode> {
    let jobs = state.jobs.read().await;
    let view = jobs
        .iter()
        .find(|j| j.id == id)
        .map(|j| j.view(500))
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(view))
}

async fn start_job(
    State(state): State<Arc<AppState>>,
    Json(body): Json<StartJobRequest>,
) -> Result<Json<StartJobResponse>, (StatusCode, String)> {
    let mut search_url = body.search_url.clone();
    if body.kind == "full" && search_url.is_none() {
        if let (Some(q), Some(loc)) = (&body.query, &body.location) {
            search_url = Some(build_search_url_from_query_location(&state.config, q, loc));
        }
    }
    if let Some(ref url) = search_url {
        if body.kind == "full" && !is_full_search_url(url) && body.query.is_none() {
            return Err((
                StatusCode::BAD_REQUEST,
                "provide a full marketplace URL or query + location".into(),
            ));
        }
    }

    let id = runner::start_job(
        state,
        &body.kind,
        search_url.as_deref(),
        body.query.as_deref(),
        body.location.as_deref(),
        body.artifact.as_deref(),
        body.max_pages,
    )
    .await
    .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    Ok(Json(StartJobResponse { job_id: id }))
}

async fn stream_job(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<Uuid>,
) -> Sse<impl Stream<Item = Result<axum::response::sse::Event, Infallible>>> {
    let state = state.clone();
    let stream = stream::unfold((state, id, 0usize, false), |(state, id, last, finished)| async move {
        if finished {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(450)).await;
        let st = Arc::clone(&state);
        let snapshot = {
            let jobs = st.jobs.read().await;
            let Some(job) = jobs.iter().find(|j| j.id == id) else {
                return Some((
                    Ok(axum::response::sse::Event::default().data("job not found\n[done]\n")),
                    (state, id, last, true),
                ));
            };
            let lines: Vec<String> = job.logs.iter().skip(last).cloned().collect();
            let new_last = job.logs.len();
            let done = matches!(job.status, JobStatus::Succeeded | JobStatus::Failed);
            (lines, new_last, done)
        };
        let (lines, new_last, done) = snapshot;
        let mut payload = lines.join("\n");
        if !payload.is_empty() {
            payload.push('\n');
        }
        if done {
            payload.push_str("[done]\n");
            let event = axum::response::sse::Event::default().data(payload);
            return Some((Ok(event), (state, id, new_last, true)));
        }
        if payload.is_empty() {
            return Some((
                Ok(axum::response::sse::Event::default().comment("keepalive")),
                (state, id, new_last, false),
            ));
        }
        let event = axum::response::sse::Event::default().data(payload);
        Some((Ok(event), (state, id, new_last, false)))
    });

    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default())
}

async fn list_artifacts(State(state): State<Arc<AppState>>) -> Json<Vec<ArtifactEntry>> {
    Json(collect_artifacts(&state.config))
}

async fn download_artifact(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> Result<Response, StatusCode> {
    let safe = sanitize_filename(&name)?;
    let path = state.config.output_dir.join(&safe);
    if !path.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }
    let bytes = tokio::fs::read(&path).await.map_err(|_| StatusCode::NOT_FOUND)?;
    let content_type = if safe.ends_with(".csv") {
        "text/csv"
    } else {
        "application/json"
    };
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{safe}\""),
        )
        .body(Body::from(bytes))
        .unwrap())
}

fn sanitize_filename(name: &str) -> Result<String, StatusCode> {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let path = Path::new(name);
    for comp in path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(name.to_string())
}

fn collect_artifacts(config: &AppConfig) -> Vec<ArtifactEntry> {
    let mut entries = Vec::new();
    let dir = &config.output_dir;
    let Ok(read) = std::fs::read_dir(dir) else {
        return entries;
    };
    for ent in read.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        let kind = if name.starts_with("leads-") && name.ends_with(".json") {
            "leads_json"
        } else if name.starts_with("leads-") && name.ends_with(".csv") {
            "leads_csv"
        } else if name.starts_with("bootstrap-") && name.ends_with(".json") {
            "bootstrap"
        } else if name == "response_page1.json" {
            "page1_response"
        } else {
            continue;
        };
        let meta = ent.metadata().ok();
        let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified = meta
            .and_then(|m| m.modified().ok())
            .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339())
            .unwrap_or_default();
        entries.push(ArtifactEntry {
            name,
            kind: kind.into(),
            size_bytes,
            modified,
        });
    }
    entries.sort_by(|a, b| b.modified.cmp(&a.modified));
    entries
}

pub fn ui_port() -> u16 {
    std::env::var("SCRAPE_UI_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8787)
}

pub fn asset_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/web")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_output_dir(dir: PathBuf) -> AppConfig {
        let mut cfg = AppConfig::from_env();
        cfg.output_dir = dir;
        cfg
    }

    #[test]
    fn newest_bootstrap_age_detects_recent_artifact() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bootstrap-largo-dewalt-ts.json"), "{}").unwrap();
        let cfg = config_with_output_dir(dir.path().to_path_buf());
        let age = newest_bootstrap_age_seconds(&cfg).expect("recent bootstrap age");
        assert!(age < 60, "freshly written artifact should be under a minute old");
    }

    #[test]
    fn newest_bootstrap_age_none_when_no_artifact() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("leads-x.json"), "{}").unwrap();
        let cfg = config_with_output_dir(dir.path().to_path_buf());
        assert!(newest_bootstrap_age_seconds(&cfg).is_none());
    }

    #[test]
    fn file_age_seconds_none_for_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(file_age_seconds(&dir.path().join("absent.json")).is_none());
    }
}