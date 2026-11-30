// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Runs Model: API calls and `CreateRunRequest` construction.

use valerie_types::{CreateRunRequest, CreateRunResponse, RunId, RunSummary};

use crate::model::error::ApiError;
use crate::model::http;

pub const RUNS_LIST_LIMIT: usize = 100;

pub fn list_url() -> String {
    format!("/api/runs?limit={RUNS_LIST_LIMIT}")
}

pub fn run_detail_path(id: RunId) -> String {
    format!("/runs/{id}")
}

/// Validates and builds a [`CreateRunRequest`]. Returns `None` when `prompt` is empty or
/// whitespace-only; trims optional `repo` URLs.
pub fn build_create_run_request(prompt: &str, repo: &str) -> Option<CreateRunRequest> {
    if prompt.trim().is_empty() {
        return None;
    }
    let trimmed_repo = repo.trim();
    Some(CreateRunRequest {
        prompt: prompt.to_owned(),
        repo: (!trimmed_repo.is_empty()).then(|| trimmed_repo.to_owned()),
        ..CreateRunRequest::default()
    })
}

pub async fn list_runs() -> Result<Vec<RunSummary>, ApiError> {
    http::get_json(&list_url()).await
}

pub async fn create_run(req: &CreateRunRequest) -> Result<RunId, ApiError> {
    let resp: CreateRunResponse = http::post_json("/api/runs", req).await?;
    Ok(resp.run_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_create_run_request_and_rejects_blank_prompts() {
        assert_eq!(build_create_run_request("", ""), None);
        assert_eq!(build_create_run_request("   \n\t ", "https://repo"), None);

        let no_repo = build_create_run_request("fix tests", "   ").unwrap();
        assert_eq!(no_repo.prompt, "fix tests");
        assert_eq!(no_repo.repo, None);

        let with_repo =
            build_create_run_request("fix tests", "  https://github.com/o/r  ").unwrap();
        assert_eq!(with_repo.repo.as_deref(), Some("https://github.com/o/r"));
    }
}
