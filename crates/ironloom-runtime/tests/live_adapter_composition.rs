use std::cell::RefCell;

use ironloom_config::RuntimeConfig;
use ironloom_core::RepositorySlug;
use ironloom_github::{GitHubHttpRequest, GitHubHttpResponse, GitHubTransport};
use ironloom_runtime::{
    RuntimeExternalProbeOptions, probe_runtime_external_services,
    probe_runtime_external_services_with_options,
};
use ironloom_sonarcloud::{
    QualityGateStatus, SonarCloudHttpRequest, SonarCloudHttpResponse, SonarCloudTransport,
};

#[test]
fn runtime_probe_reads_github_and_sonarcloud_through_configured_adapters() {
    let config = probe_config();
    let github = CapturingGitHubTransport::new([(200, r#"{"default_branch":"main"}"#)]);
    let sonarcloud = CapturingSonarCloudTransport::new([
        (200, r#"{"projectStatus":{"status":"OK"}}"#),
        (200, r#"{"issues":[]}"#),
    ]);

    let summary = probe_runtime_external_services(
        &config,
        &RepositorySlug::new("VannaDii/ironloom").expect("repository slug should be valid"),
        &github,
        &sonarcloud,
    )
    .expect("runtime probe should complete");

    assert_eq!("main", summary.github_repository.default_branch);
    assert_eq!(QualityGateStatus::Passed, summary.quality_gate_status);
    assert!(summary.open_sonarcloud_issues.is_empty());
    assert!(
        github
            .request()
            .headers
            .contains(&("Authorization".to_owned(), "Bearer github-token".to_owned()))
    );
    assert_eq!("/repos/VannaDii/ironloom", github.request().path);
    assert!(
        sonarcloud.requests()[0]
            .path
            .contains("organization=sonar-org")
    );
    assert!(
        sonarcloud.requests()[0]
            .path
            .contains("projectKey=sonar-project")
    );
    assert!(
        sonarcloud.requests()[1]
            .path
            .contains("componentKeys=sonar-project")
    );
    assert!(
        sonarcloud.requests()[0]
            .headers
            .contains(&("Authorization".to_owned(), "Bearer sonar-token".to_owned()))
    );
}

#[test]
fn runtime_probe_reads_pull_request_and_check_runs_when_requested() {
    let config = probe_config();
    let github = CapturingGitHubTransport::new([
        (200, r#"{"default_branch":"main"}"#),
        (
            200,
            r#"{
              "number": 42,
              "draft": false,
              "mergeable": true,
              "mergeable_state": "clean",
              "head": { "ref": "feature/runtime" },
              "base": { "ref": "main" }
            }"#,
        ),
        (
            200,
            r#"{
              "check_runs": [
                {
                  "name": "CI",
                  "status": "completed",
                  "conclusion": "success"
                }
              ]
            }"#,
        ),
    ]);
    let sonarcloud = CapturingSonarCloudTransport::new([
        (200, r#"{"projectStatus":{"status":"OK"}}"#),
        (200, r#"{"issues":[]}"#),
    ]);

    let summary = probe_runtime_external_services_with_options(
        &config,
        &RepositorySlug::new("VannaDii/ironloom").expect("repository slug should be valid"),
        &github,
        &sonarcloud,
        RuntimeExternalProbeOptions {
            pull_request_number: Some(42),
            check_ref: Some("feature/runtime".to_owned()),
        },
    )
    .expect("runtime probe should complete");

    let pull_request = summary
        .github_pull_request
        .expect("pull request should be read");
    assert_eq!(42, pull_request.number);
    assert_eq!("clean", pull_request.mergeable_state);
    assert_eq!(Some(true), pull_request.mergeable);
    assert_eq!(1, summary.github_check_runs.len());
    assert_eq!("CI", summary.github_check_runs[0].name);
    let requests = github.requests();
    assert_eq!("/repos/VannaDii/ironloom", requests[0].path);
    assert_eq!("/repos/VannaDii/ironloom/pulls/42", requests[1].path);
    assert_eq!(
        "/repos/VannaDii/ironloom/commits/feature%2Fruntime/check-runs",
        requests[2].path
    );
}

fn probe_config() -> RuntimeConfig {
    RuntimeConfig::from_environment_pairs([
        ("IRONLOOM_GITHUB_TOKEN", "github-token"),
        ("IRONLOOM_SONARCLOUD_TOKEN", "sonar-token"),
        ("IRONLOOM_SONARCLOUD_ORGANIZATION", "sonar-org"),
        ("IRONLOOM_SONARCLOUD_PROJECT_KEY", "sonar-project"),
    ])
    .expect("explicit adapter probe configuration")
}

struct CapturingGitHubTransport {
    responses: RefCell<Vec<(u16, String)>>,
    requests: RefCell<Vec<GitHubHttpRequest>>,
}

impl CapturingGitHubTransport {
    fn new<const COUNT: usize>(responses: [(u16, &str); COUNT]) -> Self {
        Self {
            responses: RefCell::new(
                responses
                    .into_iter()
                    .map(|(status, body)| (status, body.to_owned()))
                    .collect(),
            ),
            requests: RefCell::new(Vec::new()),
        }
    }

    fn request(&self) -> GitHubHttpRequest {
        self.requests()
            .into_iter()
            .next()
            .expect("GitHub request should be captured")
    }

    fn requests(&self) -> Vec<GitHubHttpRequest> {
        self.requests.borrow().clone()
    }
}

impl GitHubTransport for &CapturingGitHubTransport {
    fn send(&self, request: GitHubHttpRequest) -> GitHubHttpResponse {
        self.requests.borrow_mut().push(request);
        let (status, body) = self.responses.borrow_mut().remove(0);
        GitHubHttpResponse { status, body }
    }
}

struct CapturingSonarCloudTransport {
    responses: RefCell<Vec<(u16, String)>>,
    requests: RefCell<Vec<SonarCloudHttpRequest>>,
}

impl CapturingSonarCloudTransport {
    fn new<const COUNT: usize>(responses: [(u16, &str); COUNT]) -> Self {
        Self {
            responses: RefCell::new(
                responses
                    .into_iter()
                    .map(|(status, body)| (status, body.to_owned()))
                    .collect(),
            ),
            requests: RefCell::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<SonarCloudHttpRequest> {
        self.requests.borrow().clone()
    }
}

impl SonarCloudTransport for &CapturingSonarCloudTransport {
    fn send(&self, request: SonarCloudHttpRequest) -> SonarCloudHttpResponse {
        self.requests.borrow_mut().push(request);
        let (status, body) = self.responses.borrow_mut().remove(0);
        SonarCloudHttpResponse { status, body }
    }
}
