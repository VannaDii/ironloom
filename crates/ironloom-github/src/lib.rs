#![forbid(unsafe_code)]

/// Exact admitted branch/PR publication transport and reconciliation.
pub mod publication;

use ironloom_core::{ActorId, BranchName, RepositorySlug};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

const GITHUB_ACCEPT_HEADER: &str = "application/vnd.github+json";
const GITHUB_API_VERSION: &str = "2022-11-28";
const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const IRONLOOM_USER_AGENT: &str = "ironloom-runtime";
const TRANSPORT_ERROR_STATUS: u16 = 599;
const GITHUB_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// HTTP request emitted by the GitHub adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubHttpRequest {
    /// HTTP method.
    pub method: String,
    /// GitHub API path.
    pub path: String,
    /// HTTP request headers.
    pub headers: Vec<(String, String)>,
    /// HTTP request body.
    pub body: String,
}

/// HTTP response consumed by the GitHub adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubHttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// HTTP response body.
    pub body: String,
}

/// Minimal transport boundary for GitHub API requests.
pub trait GitHubTransport {
    /// Sends a GitHub HTTP request and returns the response.
    fn send(&self, request: GitHubHttpRequest) -> GitHubHttpResponse;
}

/// Blocking HTTP transport for GitHub API requests.
#[derive(Clone, Debug)]
pub struct GitHubHttpTransport {
    base_url: String,
    client: reqwest::blocking::Client,
}

impl GitHubHttpTransport {
    /// Creates a GitHub HTTP transport with a custom API base URL.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            client: reqwest::blocking::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(GITHUB_REQUEST_TIMEOUT)
                .build()
                .expect("fixed GitHub HTTP client configuration"),
        }
    }

    /// Creates a GitHub HTTP transport for the public GitHub API.
    #[must_use]
    pub fn public_api() -> Self {
        Self::new(GITHUB_API_BASE_URL)
    }

    fn request_url(&self, path: &str) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), path)
    }
}

impl GitHubTransport for GitHubHttpTransport {
    fn send(&self, request: GitHubHttpRequest) -> GitHubHttpResponse {
        let Ok(method) = reqwest::Method::from_bytes(request.method.as_bytes()) else {
            return transport_error(format!("invalid HTTP method: {}", request.method));
        };
        let mut builder = self
            .client
            .request(method, self.request_url(&request.path))
            .body(request.body);
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        match builder.send() {
            Ok(response) => {
                let status = response.status().as_u16();
                match response.text() {
                    Ok(body) => GitHubHttpResponse { status, body },
                    Err(error) => {
                        transport_error(format!("failed to read GitHub response: {error}"))
                    }
                }
            }
            Err(error) => transport_error(format!("GitHub transport failed: {error}")),
        }
    }
}

/// Errors returned by the GitHub API adapter.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum GitHubApiError {
    /// GitHub returned a non-success status code.
    #[error("GitHub API returned {status}: {body}")]
    UnsuccessfulStatus {
        /// HTTP status code.
        status: u16,
        /// Response body.
        body: String,
    },
    /// GitHub response JSON could not be parsed.
    #[error("GitHub API response could not be parsed: {0}")]
    InvalidJson(String),
    /// GitHub response lacked a required field.
    #[error("GitHub API response missing field: {field}")]
    MissingField {
        /// Missing field name.
        field: &'static str,
    },
}

/// GitHub API client that reads source-of-truth state through an injected transport.
#[derive(Clone, Eq, PartialEq)]
pub struct GitHubApiClient<Transport> {
    token: Option<String>,
    transport: Transport,
}

impl<Transport> std::fmt::Debug for GitHubApiClient<Transport> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("GitHubApiClient([redacted])")
    }
}

impl<Transport> GitHubApiClient<Transport>
where
    Transport: GitHubTransport,
{
    /// Creates a GitHub API client using a bearer token.
    #[must_use]
    pub fn new(token: impl Into<String>, transport: Transport) -> Self {
        Self {
            token: Some(token.into()),
            transport,
        }
    }

    /// Creates an explicitly anonymous client for public source-of-truth reads.
    #[must_use]
    pub fn anonymous(transport: Transport) -> Self {
        Self {
            token: None,
            transport,
        }
    }

    /// Captures the canonical repository and exact default-branch commit for fixed local import.
    /// This does not fetch source bytes or choose a caller-supplied ref or endpoint.
    pub fn read_import_source(
        &self,
        repository: &RepositorySlug,
    ) -> Result<RepositoryImportSource, GitHubApiError> {
        let response = self.transport.send(GitHubHttpRequest {
            method: "GET".to_owned(),
            path: format!("/repos/{}", repository.as_str()),
            headers: github_headers(&self.token),
            body: String::new(),
        });
        let payload = parse_success_json(response)?;
        let canonical = required_str(&payload, "full_name")?;
        if !canonical.eq_ignore_ascii_case(repository.as_str()) {
            return Err(GitHubApiError::MissingField {
                field: "matching_repository",
            });
        }
        let repository = RepositorySlug::new(canonical)
            .map_err(|_| GitHubApiError::MissingField { field: "full_name" })?;
        let branch = BranchName::new(required_str(&payload, "default_branch")?).map_err(|_| {
            GitHubApiError::MissingField {
                field: "default_branch",
            }
        })?;
        let response = self.transport.send(GitHubHttpRequest {
            method: "GET".to_owned(),
            path: format!(
                "/repos/{}/git/ref/heads/{}",
                repository.as_str(),
                path_segment(branch.as_str())
            ),
            headers: github_headers(&self.token),
            body: String::new(),
        });
        if matches!(response.status, 404 | 409) {
            // Neither status proves a missing ref or emptiness. Require a successful complete
            // empty branch list first; native still must prove that no tag/other ref exists.
            let branches = self.transport.send(GitHubHttpRequest {
                method: "GET".to_owned(),
                path: format!("/repos/{}/branches?per_page=1", repository.as_str()),
                headers: github_headers(&self.token),
                body: String::new(),
            });
            let branches = parse_success_json(branches)?;
            if !branches.as_array().is_some_and(Vec::is_empty) {
                return Err(GitHubApiError::MissingField {
                    field: "missing_default_ref",
                });
            }
            return Ok(RepositoryImportSource {
                repository,
                branch,
                commit: None,
            });
        }
        let payload = parse_success_json(response)?;
        if required_nested_str(&payload, "object", "type")? != "commit" {
            return Err(GitHubApiError::MissingField {
                field: "commit_object",
            });
        }
        let sha = required_nested_str(&payload, "object", "sha")?;
        if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(GitHubApiError::MissingField {
                field: "commit_sha",
            });
        }
        Ok(RepositoryImportSource {
            repository,
            branch,
            commit: Some(ActorId::new(sha).map_err(|_| GitHubApiError::MissingField {
                field: "commit_sha",
            })?),
        })
    }

    /// Reads repository state directly from GitHub.
    pub fn read_repository(
        &self,
        repository: &RepositorySlug,
    ) -> Result<RepositoryProjection, GitHubApiError> {
        let response = self.transport.send(GitHubHttpRequest {
            method: "GET".to_owned(),
            path: format!("/repos/{}", repository.as_str()),
            headers: github_headers(&self.token),
            body: String::new(),
        });
        if !(200..300).contains(&response.status) {
            return Err(GitHubApiError::UnsuccessfulStatus {
                status: response.status,
                body: response.body,
            });
        }
        let payload = serde_json::from_str::<serde_json::Value>(&response.body)
            .map_err(|error| GitHubApiError::InvalidJson(error.to_string()))?;
        let default_branch = payload
            .get("default_branch")
            .and_then(serde_json::Value::as_str)
            .ok_or(GitHubApiError::MissingField {
                field: "default_branch",
            })?;
        Ok(RepositoryProjection::from_source_of_truth(
            repository.clone(),
            default_branch,
        ))
    }

    /// Reads pull request state directly from GitHub.
    pub fn read_pull_request(
        &self,
        repository: &RepositorySlug,
        number: u64,
    ) -> Result<PullRequestProjection, GitHubApiError> {
        let response = self.transport.send(GitHubHttpRequest {
            method: "GET".to_owned(),
            path: format!("/repos/{}/pulls/{number}", repository.as_str()),
            headers: github_headers(&self.token),
            body: String::new(),
        });
        let payload = parse_success_json(response)?;
        let number = required_u64(&payload, "number")?;
        let head_branch = required_nested_str(&payload, "head", "ref")?;
        let base_branch = required_nested_str(&payload, "base", "ref")?;
        let draft = required_bool(&payload, "draft")?;
        let mergeable = optional_bool(&payload, "mergeable");
        let mergeable_state = required_str(&payload, "mergeable_state")?;
        Ok(PullRequestProjection::from_source_of_truth(
            repository.clone(),
            number,
            head_branch,
            base_branch,
            draft,
            mergeable,
            mergeable_state,
        ))
    }

    /// Lists check runs for a branch, tag, or commit SHA directly from GitHub.
    pub fn list_check_runs_for_ref(
        &self,
        repository: &RepositorySlug,
        git_ref: &str,
    ) -> Result<Vec<CheckRunProjection>, GitHubApiError> {
        let response = self.transport.send(GitHubHttpRequest {
            method: "GET".to_owned(),
            path: format!(
                "/repos/{}/commits/{}/check-runs",
                repository.as_str(),
                path_segment(git_ref)
            ),
            headers: github_headers(&self.token),
            body: String::new(),
        });
        let payload = parse_success_json(response)?;
        let check_runs = payload.get("check_runs").and_then(Value::as_array).ok_or(
            GitHubApiError::MissingField {
                field: "check_runs",
            },
        )?;
        check_runs
            .iter()
            .map(CheckRunProjection::from_source_of_truth)
            .collect()
    }
}

/// Immutable GitHub source binding captured before the original native import is admitted.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryImportSource {
    /// Canonical official GitHub repository, with no credentials or arbitrary URL.
    pub repository: RepositorySlug,
    /// Default branch observed from GitHub, never selected by a model.
    pub branch: BranchName,
    /// Exact source commit, or unresolved default ref requiring positive native empty-ref proof.
    /// None alone never means empty and cannot select a different branch.
    pub commit: Option<ActorId>,
}

impl<T: GitHubTransport + ?Sized> GitHubTransport for std::sync::Arc<T> {
    fn send(&self, request: GitHubHttpRequest) -> GitHubHttpResponse {
        (**self).send(request)
    }
}

/// Source-of-truth GitHub repository projection.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Deserialize, Serialize)]
pub struct RepositoryProjection {
    /// GitHub repository slug.
    pub repository: RepositorySlug,
    /// Default branch reported by GitHub.
    pub default_branch: String,
    /// Whether the value came directly from GitHub instead of local cache.
    pub source_of_truth: bool,
}

impl RepositoryProjection {
    /// Builds a projection that explicitly represents a fresh GitHub read.
    #[must_use]
    pub fn from_source_of_truth(
        repository: RepositorySlug,
        default_branch: impl Into<String>,
    ) -> Self {
        Self {
            repository,
            default_branch: default_branch.into(),
            source_of_truth: true,
        }
    }
}

/// Source-of-truth GitHub pull request projection.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Deserialize, Serialize)]
pub struct PullRequestProjection {
    /// GitHub repository slug.
    pub repository: RepositorySlug,
    /// Pull request number.
    pub number: u64,
    /// Pull request head branch.
    pub head_branch: String,
    /// Pull request base branch.
    pub base_branch: String,
    /// Whether GitHub marks the pull request as draft.
    pub draft: bool,
    /// GitHub mergeability value. `None` means GitHub has not computed it yet.
    pub mergeable: Option<bool>,
    /// GitHub mergeability state string.
    pub mergeable_state: String,
    /// Whether the value came directly from GitHub instead of local cache.
    pub source_of_truth: bool,
}

impl PullRequestProjection {
    /// Builds a projection that explicitly represents a fresh GitHub read.
    #[must_use]
    pub fn from_source_of_truth(
        repository: RepositorySlug,
        number: u64,
        head_branch: impl Into<String>,
        base_branch: impl Into<String>,
        draft: bool,
        mergeable: Option<bool>,
        mergeable_state: impl Into<String>,
    ) -> Self {
        Self {
            repository,
            number,
            head_branch: head_branch.into(),
            base_branch: base_branch.into(),
            draft,
            mergeable,
            mergeable_state: mergeable_state.into(),
            source_of_truth: true,
        }
    }
}

/// Normalized GitHub check-run status.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckRunStatus {
    /// Check run is queued.
    Queued,
    /// Check run is running.
    InProgress,
    /// Check run completed.
    Completed,
    /// GitHub returned an unrecognized status.
    Unknown,
}

/// Normalized GitHub check-run conclusion.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckRunConclusion {
    /// Check run succeeded.
    Success,
    /// Check run failed.
    Failure,
    /// Check run was cancelled.
    Cancelled,
    /// Check run was skipped.
    Skipped,
    /// Check run timed out.
    TimedOut,
    /// Check run requires action.
    ActionRequired,
    /// Check run completed neutrally.
    Neutral,
    /// Check run is stale.
    Stale,
    /// GitHub returned an unrecognized conclusion.
    Unknown,
}

/// Source-of-truth GitHub check-run projection.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Deserialize, Serialize)]
pub struct CheckRunProjection {
    /// Check-run name.
    pub name: String,
    /// Normalized check-run status.
    pub status: CheckRunStatus,
    /// Normalized check-run conclusion when GitHub has one.
    pub conclusion: Option<CheckRunConclusion>,
    /// Whether the value came directly from GitHub instead of local cache.
    pub source_of_truth: bool,
}

impl CheckRunProjection {
    fn from_source_of_truth(value: &Value) -> Result<Self, GitHubApiError> {
        Ok(Self {
            name: required_str(value, "name")?.to_owned(),
            status: normalize_check_status(required_str(value, "status")?),
            conclusion: value
                .get("conclusion")
                .and_then(Value::as_str)
                .map(normalize_check_conclusion),
            source_of_truth: true,
        })
    }
}

fn github_headers(token: &Option<String>) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Accept".to_owned(), GITHUB_ACCEPT_HEADER.to_owned()),
        (
            "X-GitHub-Api-Version".to_owned(),
            GITHUB_API_VERSION.to_owned(),
        ),
        ("User-Agent".to_owned(), IRONLOOM_USER_AGENT.to_owned()),
    ];
    if let Some(token) = token {
        headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
    }
    headers
}

fn parse_success_json(response: GitHubHttpResponse) -> Result<Value, GitHubApiError> {
    if !(200..300).contains(&response.status) {
        return Err(GitHubApiError::UnsuccessfulStatus {
            status: response.status,
            body: response.body,
        });
    }
    serde_json::from_str::<Value>(&response.body)
        .map_err(|error| GitHubApiError::InvalidJson(error.to_string()))
}

fn required_str<'a>(value: &'a Value, field: &'static str) -> Result<&'a str, GitHubApiError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or(GitHubApiError::MissingField { field })
}

fn required_u64(value: &Value, field: &'static str) -> Result<u64, GitHubApiError> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or(GitHubApiError::MissingField { field })
}

fn required_bool(value: &Value, field: &'static str) -> Result<bool, GitHubApiError> {
    value
        .get(field)
        .and_then(Value::as_bool)
        .ok_or(GitHubApiError::MissingField { field })
}

fn optional_bool(value: &Value, field: &'static str) -> Option<bool> {
    value.get(field).and_then(Value::as_bool)
}

fn required_nested_str<'a>(
    value: &'a Value,
    parent: &'static str,
    field: &'static str,
) -> Result<&'a str, GitHubApiError> {
    value
        .get(parent)
        .and_then(|nested| nested.get(field))
        .and_then(Value::as_str)
        .ok_or(GitHubApiError::MissingField { field })
}

fn normalize_check_status(status: &str) -> CheckRunStatus {
    match status {
        "queued" => CheckRunStatus::Queued,
        "in_progress" => CheckRunStatus::InProgress,
        "completed" => CheckRunStatus::Completed,
        _ => CheckRunStatus::Unknown,
    }
}

fn normalize_check_conclusion(conclusion: &str) -> CheckRunConclusion {
    match conclusion {
        "success" => CheckRunConclusion::Success,
        "failure" => CheckRunConclusion::Failure,
        "cancelled" => CheckRunConclusion::Cancelled,
        "skipped" => CheckRunConclusion::Skipped,
        "timed_out" => CheckRunConclusion::TimedOut,
        "action_required" => CheckRunConclusion::ActionRequired,
        "neutral" => CheckRunConclusion::Neutral,
        "stale" => CheckRunConclusion::Stale,
        _ => CheckRunConclusion::Unknown,
    }
}

fn path_segment(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn transport_error(body: String) -> GitHubHttpResponse {
    GitHubHttpResponse {
        status: TRANSPORT_ERROR_STATUS,
        body,
    }
}
