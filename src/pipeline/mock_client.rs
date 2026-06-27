//! Test-only harvest transport that returns scripted bodies or errors.

use crate::bootstrap::artifact::BootstrapArtifact;
use crate::http::error::HttpError;
use crate::http::graphql::GraphqlReplayState;
use std::sync::Mutex;

/// FIFO of per-page fetch outcomes for harvest error-path tests.
#[derive(Debug)]
pub struct MockHarvestClient {
    queue: Mutex<Vec<Result<String, HttpError>>>,
}

impl MockHarvestClient {
    pub fn new(responses: Vec<Result<String, HttpError>>) -> Self {
        Self {
            queue: Mutex::new(responses),
        }
    }

    /// Pop the next scripted result (page 2+). Successful bodies advance replay state.
    pub async fn fetch_page(
        &self,
        artifact: &BootstrapArtifact,
        state: &mut GraphqlReplayState,
    ) -> Result<String, HttpError> {
        let next = {
            let mut q = self
                .queue
                .lock()
                .map_err(|e| HttpError::Build(format!("mock queue lock: {e}")))?;
            if q.is_empty() {
                return Err(HttpError::Build("mock harvest queue exhausted".into()));
            }
            q.remove(0)
        };
        match next {
            Ok(body) => {
                state.apply_response(artifact, &body)?;
                Ok(body)
            }
            Err(e) => Err(e),
        }
    }
}
