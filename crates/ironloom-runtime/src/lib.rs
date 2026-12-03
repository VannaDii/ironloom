#![forbid(unsafe_code)]

use ironloom_config::RuntimeConfig;
use ironloom_core::RepositorySlug;
use ironloom_github::{
    CheckRunProjection, GitHubApiClient, GitHubApiError, GitHubTransport, PullRequestProjection,
    RepositoryProjection,
};
use ironloom_sonarcloud::{
    QualityGateStatus, SonarCloudClient, SonarCloudError, SonarCloudIssue, SonarCloudTransport,
};
use thiserror::Error;

/// Summary produced by probing externally backed runtime adapters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeExternalProbeSummary {
    /// Repository projection read directly from GitHub.
    pub github_repository: RepositoryProjection,
    /// Pull request projection read directly from GitHub when requested.
    pub github_pull_request: Option<PullRequestProjection>,
    /// Check runs read directly from GitHub when requested.
    pub github_check_runs: Vec<CheckRunProjection>,
    /// Current SonarCloud quality gate status.
    pub quality_gate_status: QualityGateStatus,
    /// Current unresolved SonarCloud issues.
    pub open_sonarcloud_issues: Vec<SonarCloudIssue>,
}

/// Optional live reads included in the runtime external adapter probe.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RuntimeExternalProbeOptions {
    /// Pull request number to read from GitHub.
    pub pull_request_number: Option<u64>,
    /// Branch, tag, or commit SHA whose GitHub check runs should be read.
    pub check_ref: Option<String>,
}

/// Runtime external adapter probe errors.
#[derive(Debug, Error)]
pub enum RuntimeExternalProbeError {
    /// GitHub API probing failed.
    #[error(transparent)]
    GitHub(#[from] GitHubApiError),
    /// SonarCloud API probing failed.
    #[error(transparent)]
    SonarCloud(#[from] SonarCloudError),
}

/// Probes live adapter clients using the resolved runtime configuration.
pub fn probe_runtime_external_services<GitHub, SonarCloud>(
    config: &RuntimeConfig,
    repository: &RepositorySlug,
    github_transport: GitHub,
    sonarcloud_transport: SonarCloud,
) -> Result<RuntimeExternalProbeSummary, RuntimeExternalProbeError>
where
    GitHub: GitHubTransport,
    SonarCloud: SonarCloudTransport,
{
    probe_runtime_external_services_with_options(
        config,
        repository,
        github_transport,
        sonarcloud_transport,
        RuntimeExternalProbeOptions::default(),
    )
}

/// Probes live adapter clients with optional pull request and check-run reads.
pub fn probe_runtime_external_services_with_options<GitHub, SonarCloud>(
    config: &RuntimeConfig,
    repository: &RepositorySlug,
    github_transport: GitHub,
    sonarcloud_transport: SonarCloud,
    options: RuntimeExternalProbeOptions,
) -> Result<RuntimeExternalProbeSummary, RuntimeExternalProbeError>
where
    GitHub: GitHubTransport,
    SonarCloud: SonarCloudTransport,
{
    let github = GitHubApiClient::new(config.github_token_ref.clone(), github_transport);
    let sonarcloud = SonarCloudClient::new(
        config.sonarcloud_token_ref.clone(),
        config.sonarcloud_organization.clone(),
        config.sonarcloud_project_key.clone(),
        sonarcloud_transport,
    );
    let github_repository = github.read_repository(repository)?;
    let github_pull_request = match options.pull_request_number {
        Some(number) => Some(github.read_pull_request(repository, number)?),
        None => None,
    };
    let github_check_runs = match options.check_ref {
        Some(git_ref) => github.list_check_runs_for_ref(repository, &git_ref)?,
        None => Vec::new(),
    };
    Ok(RuntimeExternalProbeSummary {
        github_repository,
        github_pull_request,
        github_check_runs,
        quality_gate_status: sonarcloud.poll_quality_gate()?,
        open_sonarcloud_issues: sonarcloud.search_open_issues()?,
    })
}

/// HTTP transport codecs and API routing.
pub mod http;

/// Local/OIDC account authentication with durable opaque sessions and bootstrap recovery.
pub mod authentication;

/// Coordinated OpenFGA binding and live authority orchestration.
pub mod authorization;

/// Reads the required infrastructure transfer ceilings for injection into the source adapter.
/// Missing/invalid configuration blocks transfers; publisher metadata never supplies a fallback.
pub fn configured_download_limits()
-> Result<ironloom_config::factory::DownloadLimits, ironloom_core::validation::ValidationErrors> {
    let values = [
        ironloom_config::DOWNLOAD_MAX_FILE_BYTES_ENV,
        ironloom_config::DOWNLOAD_MAX_TRANSFER_BYTES_ENV,
    ]
    .into_iter()
    .filter_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| (name.to_owned(), value))
    })
    .collect();
    ironloom_config::download_limits(&values)
}

/// Authenticated Axum server and explicit fresh installation initialization.
pub mod server;

#[cfg(any(target_os = "linux", target_os = "macos", test))]
mod command_supervision;

/// Durable factory application orchestration over shared contracts and trusted adapter bindings.
pub mod backend;

/// Durable native transport and shared-service callback composition.
pub mod native;

/// Authorized source and verified-inventory file metadata transport.
pub mod model_files;

/// Selected external or owned native PostgreSQL/OpenFGA lifecycle.
pub mod dependencies;

/// Fenced durable model-download callback bindings.
pub mod downloads;

/// Request-scoped trusted provider credential resolution.
pub mod provider_credentials;

/// Service-owned source command and original transfer-handle composition.
pub mod source_downloads;
/// Trusted fresh model source transfer composition.
pub mod source_transfers;

/// Service-owned local engine maintenance and stream completion, separate from viewer delivery.
pub mod engine_lifetimes;

/// Original physical local engine routing over central resource authority.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod local_engines;
