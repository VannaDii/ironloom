#![forbid(unsafe_code)]

use ironloom_core::RepositorySlug;
use ironloom_github::{CheckRunConclusion, CheckRunStatus, GitHubHttpTransport};
use ironloom_sonarcloud::{QualityGateStatus, SonarCloudHttpTransport, SonarCloudIssueSeverity};

const IRONLOOM_GITHUB_PULL_REQUEST_NUMBER_ENV: &str = "IRONLOOM_GITHUB_PULL_REQUEST_NUMBER";
const IRONLOOM_GITHUB_CHECK_REF_ENV: &str = "IRONLOOM_GITHUB_CHECK_REF";

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Some("sandbox-child") => {
            if ironloom_workers::sandbox::child_main().is_err() {
                eprintln!("required command containment unavailable or invalid");
                std::process::exit(1);
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Some(ironloom_core::SANDBOX_RELEASE_EXEC) => {
            if ironloom_workers::sandbox::release_main(args.collect()).is_err() {
                eprintln!("required command release unavailable or invalid");
                std::process::exit(1);
            }
        }
        Some("serve") => {
            let bind_addr =
                std::env::var("IRONLOOM_BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_owned());
            let result = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|_| {
                    ironloom_runtime::server::ServiceTeardown::from(
                        ironloom_runtime::server::StartupError,
                    )
                })
                .and_then(|runtime| runtime.block_on(ironloom_runtime::server::serve(&bind_addr)));
            if let Err(error) = result {
                eprintln!("failed to start ironloom runtime: {error}");
                std::process::exit(1);
            }
        }
        Some("initialize") => {
            let result = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|_| "runtime startup failed".to_owned())
                .and_then(|runtime| {
                    runtime
                        .block_on(ironloom_runtime::server::initialize_selected_database())
                        .map_err(|error| error.to_string())
                });
            if let Err(error) = result {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        Some(command @ ("initialize-grant-events" | "check-grant-events")) => {
            let result = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|_| "grant metadata startup failed".to_owned())
                .and_then(|runtime| {
                    runtime
                        .block_on(async {
                            if command == "initialize-grant-events" {
                                ironloom_runtime::server::initialize_grant_events().await
                            } else {
                                ironloom_runtime::server::check_grant_events().await
                            }
                        })
                        .map_err(|error| error.to_string())
                });
            if let Err(error) = result {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        Some("external-probe") => {
            let repository = args.next();
            match repository {
                Some(repository) => {
                    if let Err(error) = probe_external_adapters(&repository) {
                        eprintln!("{error}");
                        std::process::exit(1);
                    }
                }
                None => {
                    eprintln!("usage: ironloom external-probe <github-owner/repo>");
                    std::process::exit(2);
                }
            }
        }
        _ => {
            println!("ironloom runtime");
        }
    }
}

fn probe_external_adapters(repository: &str) -> Result<(), String> {
    let repository =
        RepositorySlug::new(repository).map_err(|error| format!("invalid repository: {error}"))?;
    let config = ironloom_config::RuntimeConfig::from_environment()
        .map_err(|error| format!("failed to resolve runtime config: {error}"))?;
    let summary = ironloom_runtime::probe_runtime_external_services_with_options(
        &config,
        &repository,
        GitHubHttpTransport::public_api(),
        SonarCloudHttpTransport::public_api(),
        external_probe_options()?,
    )
    .map_err(|error| format!("external probe failed: {error}"))?;
    let issues = summary
        .open_sonarcloud_issues
        .iter()
        .map(|issue| {
            serde_json::json!({
                "key": issue.key,
                "severity": sonarcloud_issue_severity(&issue.severity),
                "type": issue.issue_type,
                "message": issue.message,
                "status": issue.status,
            })
        })
        .collect::<Vec<_>>();
    let mut output = serde_json::json!({
        "github_repository": {
            "repository": summary.github_repository.repository.as_str(),
            "default_branch": summary.github_repository.default_branch,
            "source_of_truth": summary.github_repository.source_of_truth,
        },
        "sonarcloud": {
            "quality_gate_status": quality_gate_status(&summary.quality_gate_status),
            "open_issue_count": issues.len(),
            "open_issues": issues,
        }
    });
    if let Some(pull_request) = &summary.github_pull_request {
        output["github_pull_request"] = serde_json::json!({
            "repository": pull_request.repository.as_str(),
            "number": pull_request.number,
            "head_branch": pull_request.head_branch,
            "base_branch": pull_request.base_branch,
            "draft": pull_request.draft,
            "mergeable": pull_request.mergeable,
            "mergeable_state": pull_request.mergeable_state,
            "source_of_truth": pull_request.source_of_truth,
        });
    }
    if !summary.github_check_runs.is_empty() {
        let check_runs = summary
            .github_check_runs
            .iter()
            .map(|check_run| {
                serde_json::json!({
                    "name": check_run.name,
                    "status": check_run_status(&check_run.status),
                    "conclusion": check_run.conclusion.as_ref().map(check_run_conclusion),
                    "source_of_truth": check_run.source_of_truth,
                })
            })
            .collect::<Vec<_>>();
        output["github_check_runs"] = serde_json::json!(check_runs);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
    );
    Ok(())
}

fn external_probe_options() -> Result<ironloom_runtime::RuntimeExternalProbeOptions, String> {
    let pull_request_number = match std::env::var(IRONLOOM_GITHUB_PULL_REQUEST_NUMBER_ENV) {
        Ok(value) if !value.trim().is_empty() => Some(value.parse::<u64>().map_err(|_| {
            format!("{IRONLOOM_GITHUB_PULL_REQUEST_NUMBER_ENV} must be an unsigned integer")
        })?),
        _ => None,
    };
    let check_ref = match std::env::var(IRONLOOM_GITHUB_CHECK_REF_ENV) {
        Ok(value) if !value.trim().is_empty() => Some(value),
        _ => None,
    };
    Ok(ironloom_runtime::RuntimeExternalProbeOptions {
        pull_request_number,
        check_ref,
    })
}

fn quality_gate_status(status: &QualityGateStatus) -> &'static str {
    match status {
        QualityGateStatus::Passed => "passed",
        QualityGateStatus::Failed => "failed",
        QualityGateStatus::Pending => "pending",
    }
}

fn check_run_status(status: &CheckRunStatus) -> &'static str {
    match status {
        CheckRunStatus::Queued => "queued",
        CheckRunStatus::InProgress => "in_progress",
        CheckRunStatus::Completed => "completed",
        CheckRunStatus::Unknown => "unknown",
    }
}

fn check_run_conclusion(conclusion: &CheckRunConclusion) -> &'static str {
    match conclusion {
        CheckRunConclusion::Success => "success",
        CheckRunConclusion::Failure => "failure",
        CheckRunConclusion::Cancelled => "cancelled",
        CheckRunConclusion::Skipped => "skipped",
        CheckRunConclusion::TimedOut => "timed_out",
        CheckRunConclusion::ActionRequired => "action_required",
        CheckRunConclusion::Neutral => "neutral",
        CheckRunConclusion::Stale => "stale",
        CheckRunConclusion::Unknown => "unknown",
    }
}

fn sonarcloud_issue_severity(severity: &SonarCloudIssueSeverity) -> &'static str {
    match severity {
        SonarCloudIssueSeverity::Blocker => "blocker",
        SonarCloudIssueSeverity::Critical => "critical",
        SonarCloudIssueSeverity::Major => "major",
        SonarCloudIssueSeverity::Minor => "minor",
        SonarCloudIssueSeverity::Info => "info",
        SonarCloudIssueSeverity::Unknown => "unknown",
    }
}
