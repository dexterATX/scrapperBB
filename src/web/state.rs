//! Shared UI server state.

use crate::config::AppConfig;
use chrono::{DateTime, Utc};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct JobView {
    pub id: Uuid,
    pub kind: String,
    pub status: JobStatus,
    pub command: String,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub exit_code: Option<i32>,
    pub log_tail: Vec<String>,
}

pub struct JobRecord {
    pub id: Uuid,
    pub kind: String,
    pub status: JobStatus,
    pub command: String,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub exit_code: Option<i32>,
    pub logs: VecDeque<String>,
}

impl JobRecord {
    pub fn view(&self, log_lines: usize) -> JobView {
        let skip = self.logs.len().saturating_sub(log_lines);
        JobView {
            id: self.id,
            kind: self.kind.clone(),
            status: self.status,
            command: self.command.clone(),
            created_at: self.created_at,
            finished_at: self.finished_at,
            exit_code: self.exit_code,
            log_tail: self.logs.iter().skip(skip).cloned().collect(),
        }
    }

    pub fn push_log(&mut self, line: String) {
        const MAX_LINES: usize = 4000;
        self.logs.push_back(line);
        while self.logs.len() > MAX_LINES {
            self.logs.pop_front();
        }
    }
}

pub struct AppState {
    pub config: AppConfig,
    pub scrape_bin: PathBuf,
    pub jobs: RwLock<Vec<JobRecord>>,
}

impl AppState {
    pub fn new(config: AppConfig, scrape_bin: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            config,
            scrape_bin,
            jobs: RwLock::new(Vec::new()),
        })
    }

    pub async fn insert_job(&self, record: JobRecord) {
        let mut jobs = self.jobs.write().await;
        jobs.push(record);
        const MAX_JOBS: usize = 50;
        if jobs.len() > MAX_JOBS {
            let drop = jobs.len() - MAX_JOBS;
            jobs.drain(0..drop);
        }
    }

    pub async fn with_job<F, R>(&self, id: Uuid, f: F) -> Option<R>
    where
        F: FnOnce(&mut JobRecord) -> R,
    {
        let mut jobs = self.jobs.write().await;
        jobs.iter_mut().find(|j| j.id == id).map(f)
    }

    pub async fn list_jobs(&self) -> Vec<JobView> {
        let jobs = self.jobs.read().await;
        jobs.iter().rev().map(|j| j.view(80)).collect()
    }
}