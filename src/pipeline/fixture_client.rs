//! In-process GraphQL response replay for tests and redacted `--http-only` artifacts.

use crate::bootstrap::artifact::BootstrapArtifact;
use crate::http::error::HttpError;
use crate::http::graphql::GraphqlReplayState;
use std::path::Path;
use std::sync::Mutex;

/// Serves harvest page bodies from a FIFO queue (no network).
#[derive(Debug)]
pub struct FixtureReplayClient {
    queue: Mutex<Vec<String>>,
}

impl FixtureReplayClient {
    pub fn new(responses: Vec<String>) -> Self {
        Self {
            queue: Mutex::new(responses),
        }
    }

    pub fn from_files(paths: &[impl AsRef<Path>]) -> Result<Self, HttpError> {
        let mut responses = Vec::with_capacity(paths.len());
        for path in paths {
            let body = std::fs::read_to_string(path.as_ref()).map_err(|e| {
                HttpError::Build(format!("fixture read {}: {e}", path.as_ref().display()))
            })?;
            responses.push(body);
        }
        Ok(Self::new(responses))
    }

    /// Replay the next fixture page and advance [`GraphqlReplayState`] (page 2+).
    pub async fn fetch_page(
        &self,
        artifact: &BootstrapArtifact,
        state: &mut GraphqlReplayState,
    ) -> Result<String, HttpError> {
        let body = {
            let mut q = self
                .queue
                .lock()
                .map_err(|e| HttpError::Build(format!("fixture queue lock: {e}")))?;
            if q.is_empty() {
                return Err(HttpError::Build("fixture replay queue exhausted".into()));
            }
            q.remove(0)
        };
        state.apply_response(artifact, &body)?;
        Ok(body)
    }

    pub fn remaining(&self) -> usize {
        self.queue.lock().map(|q| q.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::graphql::GraphqlReplayState;

    fn operator_artifact() -> crate::bootstrap::artifact::BootstrapArtifact {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graphql");
        let post = std::fs::read_to_string(dir.join("request_post.txt")).unwrap();
        let page1 = std::fs::read_to_string(dir.join("response_page1.json")).unwrap();
        crate::bootstrap::artifact::artifact_from_fixtures(
            "https://www.facebook.com/marketplace/103095296397919/search?query=dewalt",
            &post,
            &page1,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn empty_queue_returns_build_error_not_panic() {
        let fixture = FixtureReplayClient::new(vec![]);
        let artifact = operator_artifact();
        let mut state = GraphqlReplayState::from_artifact(&artifact).unwrap();
        let err = fixture.fetch_page(&artifact, &mut state).await.unwrap_err();
        assert!(matches!(err, HttpError::Build(ref m) if m.contains("exhausted")));
    }
}
