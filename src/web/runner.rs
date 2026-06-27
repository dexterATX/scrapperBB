//! Spawn `scrape` CLI jobs and stream stderr into job logs.

use crate::web::state::{JobRecord, JobStatus};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use uuid::Uuid;

pub fn resolve_scrape_binary() -> PathBuf {
    if let Ok(p) = std::env::var("SCRAPE_BIN") {
        return PathBuf::from(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("scrape");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from("target/release/scrape")
}

pub fn build_command(
    _bin: &Path,
    kind: &str,
    search_url: Option<&str>,
    query: Option<&str>,
    location: Option<&str>,
    artifact: Option<&str>,
    max_pages: Option<u32>,
) -> Result<(String, Vec<String>), String> {
    let mut args: Vec<String> = Vec::new();
    let label = match kind {
        "bootstrap_only" => {
            let url = search_url.ok_or("search URL required")?;
            args.push("--bootstrap-only".into());
            args.push(url.to_string());
            "bootstrap-only"
        }
        "http_only" => {
            let path = artifact.ok_or("bootstrap artifact path required")?;
            args.push("--http-only".into());
            args.push(path.to_string());
            "http-only"
        }
        "full" => {
            if let Some(url) = search_url {
                if max_pages.is_some() {
                    args.push("--max-pages".into());
                    args.push(max_pages.unwrap().to_string());
                }
                args.push(url.to_string());
            } else {
                let q = query.ok_or("query required for mode B")?;
                let loc = location.ok_or("location required for mode B")?;
                if let Some(n) = max_pages {
                    args.push("--max-pages".into());
                    args.push(n.to_string());
                }
                args.push(q.to_string());
                args.push(loc.to_string());
            }
            "full scrape"
        }
        other => return Err(format!("unknown job kind: {other}")),
    };

    Ok((label.to_string(), args))
}

pub fn spawn_job(
    state: Arc<crate::web::state::AppState>,
    job_id: Uuid,
    args: Vec<String>,
    kind_label: String,
    cmd_display: String,
) {
    let bin = state.scrape_bin.clone();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    tokio::spawn(async move {
        state
            .with_job(job_id, |j| {
                j.status = JobStatus::Running;
                j.push_log(format!("→ {cmd_display}"));
            })
            .await;

        let _ = crate::config::AppConfig::load();

        let child_env = crate::config::environment_for_scrape_child(&cwd);

        let mut child = match Command::new(&bin)
            .args(&args)
            .current_dir(&cwd)
            .envs(child_env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                state
                    .with_job(job_id, |j| {
                        j.status = JobStatus::Failed;
                        j.exit_code = Some(1);
                        j.finished_at = Some(chrono::Utc::now());
                        j.push_log(format!("failed to spawn scrape: {e}"));
                    })
                    .await;
                return;
            }
        };

        let stderr = child.stderr.take().expect("stderr piped");
        let mut lines = BufReader::new(stderr).lines();

        while let Ok(Some(line)) = lines.next_line().await {
            state
                .with_job(job_id, |j| j.push_log(line))
                .await;
        }

        let status = child.wait().await;
        let (job_status, code) = match status {
            Ok(s) => {
                let code = s.code().unwrap_or(1);
                (
                    if s.success() {
                        JobStatus::Succeeded
                    } else {
                        JobStatus::Failed
                    },
                    Some(code),
                )
            }
            Err(e) => {
                state
                    .with_job(job_id, |j| j.push_log(format!("wait error: {e}")))
                    .await;
                (JobStatus::Failed, Some(1))
            }
        };

        state
            .with_job(job_id, |j| {
                j.status = job_status;
                j.exit_code = code;
                j.finished_at = Some(chrono::Utc::now());
                j.push_log(format!(
                    "— finished ({kind_label}) exit={}",
                    code.unwrap_or(-1)
                ));
            })
            .await;
    });
}

pub async fn start_job(
    state: Arc<crate::web::state::AppState>,
    kind: &str,
    search_url: Option<&str>,
    query: Option<&str>,
    location: Option<&str>,
    artifact: Option<&str>,
    max_pages: Option<u32>,
) -> Result<Uuid, String> {
    let (kind_label, args) = build_command(
        &state.scrape_bin,
        kind,
        search_url,
        query,
        location,
        artifact,
        max_pages,
    )?;
    let cmd_display = format!("{} {}", state.scrape_bin.display(), args.join(" "));
    let id = Uuid::new_v4();
    let record = JobRecord {
        id,
        kind: kind_label.clone(),
        status: JobStatus::Queued,
        command: cmd_display.clone(),
        created_at: chrono::Utc::now(),
        finished_at: None,
        exit_code: None,
        logs: VecDeque::new(),
    };

    state.insert_job(record).await;
    spawn_job(state, id, args, kind_label, cmd_display);
    Ok(id)
}