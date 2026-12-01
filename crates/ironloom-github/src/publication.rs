//! Fixed GitHub publication requests. These methods grant no authority and never merge a PR.
use super::*;
use ironloom_core::{Counter, validation};

const PUBLICATION_PAGE: usize = 100;
/// GitHub publication titles are bounded at admission, before any external write.
pub const MAX_TITLE_BYTES: usize = 256;
const MAX_BODY_BYTES: usize = 65536;

ironloom_core::contract! {
/// Exact original PR request, captured by the service before external admission.
PublicationRequest, PublicationRequestData {
    /// Original durable operation identity, not supplied by a model.
    operation: ActorId,
    /// Explicit configured destination.
    repository: RepositorySlug,
    /// Exact configured publication branch.
    branch: BranchName,
    /// Exact configured base branch; publication never mutates it.
    base_branch: BranchName,
    /// Exact reviewed local commit expected at the publication branch.
    commit: ActorId,
    /// Original role-authored title.
    title: String,
    /// Original role-authored description, without credentials.
    body: String,
} |value| {
    validation::required("title", &value.title)?;
    ironloom_core::git::publication_branch(&value.branch)?;
    ironloom_core::git::publication_branch(&value.base_branch)?;
    if value.title.contains(['\r','\n']) || value.title.len() > MAX_TITLE_BYTES || value.body.len() > MAX_BODY_BYTES
        || value.branch == value.base_branch || !object_id(value.commit.as_str()) {
        return Err(validation::ValidationErrors::field("publication", "exact_request_required"));
    }
    Ok(())
}
}
ironloom_core::contract! {
/// Observed original PR, bound to both exact destination branches and the reviewed commit.
PublishedPullRequest, PublishedPullRequestData {
    /// GitHub's positive repository-local PR number.
    number: Counter,
    /// Canonical public GitHub URL, never a response-selected host.
    url: String,
    /// Whether this observed PR remains open; existence alone grants no merge authority.
    open: bool,
} |value| {
    validation::positive("number",value.number)?;
    let url = url::Url::parse(&value.url).map_err(|_|validation::ValidationErrors::field("url","github_pr_required"))?;
    if url.scheme()!="https" || url.host_str()!=Some("github.com") || !url.username().is_empty()
        || url.password().is_some() || url.port().is_some() || url.query().is_some() || url.fragment().is_some()
        || !url.path().ends_with(&format!("/pull/{}",value.number.get())) {
        return Err(validation::ValidationErrors::field("url","github_pr_required"));
    }
    Ok(())
}
}
fn object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
fn exact_error() -> GitHubApiError {
    GitHubApiError::MissingField {
        field: "exact_original_publication",
    }
}
fn marked_body(request: &PublicationRequest) -> String {
    format!(
        "{}\n\n<!-- ironloom-publication:{} -->",
        request.body,
        request.operation.as_str()
    )
}
fn repository_matches(selected: &RepositorySlug, observed: &Value) -> bool {
    observed
        .as_str()
        .is_some_and(|name| selected.as_str().eq_ignore_ascii_case(name))
}
fn observed(
    request: &PublicationRequest,
    value: &Value,
) -> Result<PublishedPullRequest, GitHubApiError> {
    let number = required_u64(value, "number")?;
    if number == 0
        || value["head"]["ref"] != request.branch.as_str()
        || value["base"]["ref"] != request.base_branch.as_str()
        || value["head"]["sha"] != request.commit.as_str()
        || !repository_matches(&request.repository, &value["head"]["repo"]["full_name"])
        || !repository_matches(&request.repository, &value["base"]["repo"]["full_name"])
        || value["title"] != request.title
        || value["body"] != marked_body(request)
        || !matches!(value["state"].as_str(), Some("open" | "closed"))
    {
        return Err(exact_error());
    }
    PublishedPullRequest::new(PublishedPullRequestData {
        number: Counter::new(number),
        url: format!(
            "https://github.com/{}/pull/{number}",
            value["base"]["repo"]["full_name"]
                .as_str()
                .ok_or_else(exact_error)?
        ),
        open: value["state"] == "open",
    })
    .map_err(|_| exact_error())
}
impl<T: GitHubTransport> GitHubApiClient<T> {
    /// Reads one exact configured branch. Absence never proves an earlier admitted write did not run.
    pub fn publication_branch(
        &self,
        repository: &RepositorySlug,
        branch: &BranchName,
    ) -> Result<Option<ActorId>, GitHubApiError> {
        let response = self.transport.send(GitHubHttpRequest {
            method: "GET".into(),
            path: format!(
                "/repos/{}/git/ref/heads/{}",
                repository.as_str(),
                path_segment(branch.as_str())
            ),
            headers: github_headers(&self.token),
            body: String::new(),
        });
        if response.status == 404 {
            return Ok(None);
        }
        let value = parse_success_json(response)?;
        let sha = required_nested_str(&value, "object", "sha")?;
        if value["ref"] != format!("refs/heads/{}", branch.as_str())
            || value["object"]["type"] != "commit"
            || !object_id(sha)
        {
            return Err(exact_error());
        }
        Ok(Some(ActorId::new(sha).map_err(|_| exact_error())?))
    }
    /// Sends exactly one admitted PR creation. Transport loss is uncertain, never retry permission.
    pub fn create_publication(
        &self,
        request: &PublicationRequest,
    ) -> Result<PublishedPullRequest, GitHubApiError> {
        if self.token.is_none() {
            return Err(exact_error());
        }
        let response = self.transport.send(GitHubHttpRequest {
            method: "POST".into(),
            path: format!("/repos/{}/pulls", request.repository.as_str()),
            headers: github_headers(&self.token),
            body: serde_json::json!({"head":request.branch,"base":request.base_branch,
                "title":request.title,"body":marked_body(request),"draft":false})
            .to_string(),
        });
        observed(request, &parse_success_json(response)?)
    }
    /// Makes one bounded authoritative reconciliation read. No match stays uncertain; it never resends.
    pub fn observe_publication(
        &self,
        request: &PublicationRequest,
    ) -> Result<Option<PublishedPullRequest>, GitHubApiError> {
        let owner = request
            .repository
            .as_str()
            .split('/')
            .next()
            .ok_or_else(exact_error)?;
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("state", "all")
            .append_pair("head", &format!("{owner}:{}", request.branch.as_str()))
            .append_pair("base", request.base_branch.as_str())
            .append_pair("per_page", &PUBLICATION_PAGE.to_string());
        let response = self.transport.send(GitHubHttpRequest {
            method: "GET".into(),
            path: format!(
                "/repos/{}/pulls?{}",
                request.repository.as_str(),
                query.finish()
            ),
            headers: github_headers(&self.token),
            body: String::new(),
        });
        let values = parse_success_json(response)?;
        let values = values
            .as_array()
            .filter(|values| values.len() <= PUBLICATION_PAGE)
            .ok_or_else(exact_error)?;
        let mut result = None;
        for value in values {
            if value["body"] == marked_body(request) {
                if result.is_some() {
                    return Err(exact_error());
                }
                result = Some(observed(request, value)?);
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct Script {
        requests: Mutex<Vec<GitHubHttpRequest>>,
        responses: Mutex<VecDeque<GitHubHttpResponse>>,
    }
    impl GitHubTransport for Arc<Script> {
        fn send(&self, request: GitHubHttpRequest) -> GitHubHttpResponse {
            self.requests.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("one finite request")
        }
    }
    fn request() -> PublicationRequest {
        PublicationRequest::new(PublicationRequestData {
            operation: ActorId::new("original-publication").unwrap(),
            repository: RepositorySlug::new("owner/repo").unwrap(),
            branch: BranchName::new("delivery/exact").unwrap(),
            base_branch: BranchName::new("main").unwrap(),
            commit: ActorId::new("a".repeat(40)).unwrap(),
            title: "Approved scope".into(),
            body: "Original root completion".into(),
        })
        .unwrap()
    }
    fn pr(request: &PublicationRequest) -> Value {
        serde_json::json!({"number":17,"state":"open","title":request.title,"body":marked_body(request),
            "head":{"ref":request.branch,"sha":request.commit,"repo":{"full_name":request.repository}},
            "base":{"ref":request.base_branch,"repo":{"full_name":request.repository}}})
    }
    fn script(values: Vec<(u16, Value)>) -> Arc<Script> {
        Arc::new(Script {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(
                values
                    .into_iter()
                    .map(|(status, body)| GitHubHttpResponse {
                        status,
                        body: body.to_string(),
                    })
                    .collect(),
            ),
        })
    }
    #[test]
    fn localhost_http_preserves_original_request_and_exact_observation() {
        use std::io::{BufRead, Read, Write};
        const HTTP_BOUND: std::time::Duration = std::time::Duration::from_secs(5);
        const MAX_FIXTURE_BYTES: usize = 131_072;
        let original = request();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let expected = original.clone();
        let server = std::thread::spawn(move || {
            for method in ["POST", "GET"] {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(HTTP_BOUND)).unwrap();
                socket.set_write_timeout(Some(HTTP_BOUND)).unwrap();
                let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("{method} /repos/owner/repo/pulls")));
                assert!(!line.contains("merge"));
                let mut length = 0;
                let mut authorized = false;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    assert!(line.len() <= MAX_FIXTURE_BYTES);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.trim().split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse::<usize>().unwrap();
                        }
                        if key.eq_ignore_ascii_case("authorization") {
                            authorized = value.trim() == "Bearer fixture-http-token";
                        }
                    }
                }
                assert!(authorized);
                assert!(length <= MAX_FIXTURE_BYTES);
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                if method == "POST" {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(body["head"], expected.branch.as_str());
                    assert_eq!(body["base"], expected.base_branch.as_str());
                    assert_eq!(body["title"], expected.title);
                    assert_eq!(body["body"], marked_body(&expected));
                    assert!(!body.to_string().contains("fixture-http-token"));
                } else {
                    assert!(body.is_empty());
                }
                let response = if method == "POST" {
                    pr(&expected)
                } else {
                    serde_json::json!([pr(&expected)])
                }
                .to_string();
                write!(socket, "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", if method == "POST" {201} else {200}, response.len(), response).unwrap();
            }
        });
        let client = GitHubApiClient::new(
            "fixture-http-token",
            crate::GitHubHttpTransport::new(format!("http://{address}")),
        );
        let created = client.create_publication(&original).unwrap();
        assert_eq!(
            client.observe_publication(&original).unwrap(),
            Some(created)
        );
        server.join().unwrap();
    }
    #[test]
    fn lost_create_response_is_reconciled_by_exact_original_read_without_second_write() {
        let request = request();
        let transport = script(vec![
            (599, serde_json::json!({"error":"lost response"})),
            (200, serde_json::json!([pr(&request)])),
        ]);
        let client = GitHubApiClient::new("secret-not-in-body", transport.clone());
        assert!(client.create_publication(&request).is_err());
        let found = client.observe_publication(&request).unwrap().unwrap();
        assert_eq!(found.url, "https://github.com/owner/repo/pull/17");
        let sent = transport.requests.lock().unwrap();
        assert_eq!(
            sent.iter().map(|r| r.method.as_str()).collect::<Vec<_>>(),
            vec!["POST", "GET"]
        );
        assert_eq!(sent[0].path, "/repos/owner/repo/pulls");
        assert!(!sent[0].body.contains("secret-not-in-body"));
        assert!(sent[1].path.contains("head=owner%3Adelivery%2Fexact"));
        assert!(!sent.iter().any(|r| r.path.contains("merge")));
    }
    #[test]
    fn foreign_head_base_repo_or_changed_original_never_proves_delivery() {
        let request = request();
        for pointer in [
            "/head/ref",
            "/head/sha",
            "/head/repo/full_name",
            "/base/ref",
            "/base/repo/full_name",
            "/title",
        ] {
            let mut wrong = pr(&request);
            *wrong.pointer_mut(pointer).unwrap() = Value::String("foreign".into());
            let transport = script(vec![(200, serde_json::json!([wrong]))]);
            assert!(
                GitHubApiClient::new("token", transport)
                    .observe_publication(&request)
                    .is_err(),
                "{pointer}"
            );
        }
        let mut wrong = pr(&request);
        wrong["body"] = Value::String("another original operation".into());
        assert!(
            GitHubApiClient::new("token", script(vec![(200, serde_json::json!([wrong]))]))
                .observe_publication(&request)
                .unwrap()
                .is_none()
        );
        assert!(
            GitHubApiClient::new("token", script(vec![(200, serde_json::json!([]))]))
                .observe_publication(&request)
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn canonical_repository_case_is_the_same_destination_but_branch_case_is_exact() {
        let original = request();
        let mut selected = (*original).clone();
        selected.repository = RepositorySlug::new("OWNER/Repo").unwrap();
        let selected = PublicationRequest::new(selected).unwrap();
        let mut response = pr(&selected);
        response["head"]["repo"]["full_name"] = Value::String("owner/repo".into());
        response["base"]["repo"]["full_name"] = Value::String("Owner/Repo".into());
        let transport = script(vec![
            (201, response.clone()),
            (200, serde_json::json!([response.clone()])),
        ]);
        let client = GitHubApiClient::new("token", transport);
        let created = client.create_publication(&selected).unwrap();
        assert_eq!(
            client.observe_publication(&selected).unwrap().as_ref(),
            Some(&created)
        );
        assert_eq!(
            selected.repository.as_str(),
            "OWNER/Repo",
            "original spelling remains immutable"
        );
        response["head"]["ref"] = Value::String("Delivery/exact".into());
        assert!(observed(&selected, &response).is_err());
        response = pr(&selected);
        response["base"]["repo"]["full_name"] = Value::String("other/repo".into());
        assert!(observed(&selected, &response).is_err());
    }
    #[test]
    fn anonymous_writes_and_duplicate_receipts_fail_closed() {
        let request = request();
        let transport = script(Vec::new());
        assert!(
            GitHubApiClient::anonymous(transport.clone())
                .create_publication(&request)
                .is_err()
        );
        assert!(transport.requests.lock().unwrap().is_empty());
        assert!(
            GitHubApiClient::new(
                "token",
                script(vec![(200, serde_json::json!([pr(&request), pr(&request)]))])
            )
            .observe_publication(&request)
            .is_err()
        );
        let mut json = serde_json::to_value(&request).unwrap();
        json["commit"] = Value::String("not-an-object".into());
        assert!(
            ironloom_core::validation::decode::<PublicationRequest>(
                &serde_json::to_vec(&json).unwrap()
            )
            .is_err()
        );
    }
}
