//! Fixed authenticated Git push; runtime supplies authority and durable original admission.
use crate::{
    lifecycle::{Workspace, WorkspaceError, configured_command, output},
    projects::ProjectToken,
};
use ironloom_core::{ActorId, BranchName, RepositorySlug, git::GitIdentity};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

// Repository transport settings may rewrite a literal URL, add credentials/proxies, or invoke
// programs. Fixed publication never inherits those effects, including config includes.
const PUBLICATION_TRANSPORT_KEYS: &str = r"^(url\.|http\.|https\.|remote\..*\.(proxy|proxyauthmethod|receivepack|uploadpack|vcs|mirror|pushurl|push)$|include\.|includeif\.|credential\.|protocol\.|push\.|core\.(gitproxy|sshcommand|askpass|alternaterefscommand)$)";

/// Immutable Git inputs captured before the original external mutation is admitted.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitPublication {
    /// Explicit configured official GitHub destination, never an imported default.
    pub repository: RepositorySlug,
    /// Exact configured branch, distinct from the approved PR base.
    pub branch: BranchName,
    /// Exact reviewed and committed source HEAD.
    pub commit: ActorId,
    /// Exact frozen working source inspected by gates and independent review.
    pub source_digest: ActorId,
    /// Original configured operator identity; imports retain their historical identities.
    pub identity: GitIdentity,
}
impl Workspace {
    /// Observes committed HEAD without modifying the index, refs or working source.
    /// The caller retains project serialization and the exact frozen review target.
    pub async fn publication_head(&self, digest: &ActorId) -> Result<ActorId, WorkspaceError> {
        if self.source_digest().await? != *digest {
            return Err(WorkspaceError);
        }
        let mut command = configured_command(self.root()).await?;
        command.env("GIT_NO_REPLACE_OBJECTS", "1").args([
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ]);
        let state = output(command).await?;
        if !state.status.success() || !state.stdout.is_empty() {
            return Err(WorkspaceError);
        }
        let mut command = configured_command(self.root()).await?;
        command
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(["rev-parse", "--verify", "HEAD^{commit}"]);
        let head = output(command).await?;
        if !head.status.success() {
            return Err(WorkspaceError);
        }
        let head = std::str::from_utf8(&head.stdout)
            .map_err(|_| WorkspaceError)?
            .trim();
        if !matches!(head.len(), 40 | 64) || !head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(WorkspaceError);
        }
        ActorId::new(head).map_err(|_| WorkspaceError)
    }
    /// Sends one exact admitted non-force push. Success requires a separate authoritative remote
    /// OID observation; an error or caller loss never permits another push of the original request.
    pub async fn push_publication(
        &self,
        request: &GitPublication,
        token: &ProjectToken,
    ) -> Result<(), WorkspaceError> {
        if self.publication_head(&request.source_digest).await? != request.commit {
            return Err(WorkspaceError);
        }
        let command = self.publication_command(request, token).await?;
        if !output(command).await?.status.success() {
            return Err(WorkspaceError);
        }
        Ok(())
    }
    async fn require_publication_transport(&self, url: &str) -> Result<(), WorkspaceError> {
        let mut query = configured_command(self.root()).await?;
        query.args([
            "config",
            "--no-includes",
            "--null",
            "--name-only",
            "--get-regexp",
            PUBLICATION_TRANSPORT_KEYS,
        ]);
        let observed = output(query).await?;
        // Exit 1 is Git's documented no-match result. Never echo config values or raw errors.
        if observed.status.code() != Some(1) || !observed.stdout.is_empty() {
            return Err(WorkspaceError);
        }
        // Git also interprets a literal URL as a configured remote NAME. Reject every URL
        // value of that exact alias; inspecting only its first resolved address is insufficient.
        let mut query = configured_command(self.root()).await?;
        query.args([
            "config",
            "--no-includes",
            "--null",
            "--get-all",
            &format!("remote.{url}.url"),
        ]);
        let observed = output(query).await?;
        if observed.status.code() != Some(1) || !observed.stdout.is_empty() {
            return Err(WorkspaceError);
        }
        Ok(())
    }
    async fn publication_command(
        &self,
        request: &GitPublication,
        token: &ProjectToken,
    ) -> Result<Command, WorkspaceError> {
        let url = format!("https://github.com/{}.git", request.repository.as_str());
        self.require_publication_transport(&url).await?;
        ironloom_core::git::publication_branch(&request.branch).map_err(|_| WorkspaceError)?;
        if !matches!(request.commit.as_str().len(), 40 | 64)
            || !request
                .commit
                .as_str()
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(WorkspaceError);
        }
        let mut command = configured_command(self.root()).await?;
        let target = format!(
            "{}:refs/heads/{}",
            request.commit.as_str(),
            request.branch.as_str()
        );
        command
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", &request.identity.name)
            .env("GIT_AUTHOR_EMAIL", &request.identity.email)
            .env("GIT_COMMITTER_NAME", &request.identity.name)
            .env("GIT_COMMITTER_EMAIL", &request.identity.email)
            .args([
                "-c",
                "credential.helper=",
                "-c",
                "http.followRedirects=false",
                "-c",
                "http.sslVerify=true",
                "-c",
                "http.extraHeader=",
                "-c",
                "protocol.allow=never",
                "-c",
                "protocol.https.allow=always",
                "-c",
                "submodule.recurse=false",
                "push",
                "--porcelain",
                "--no-recurse-submodules",
                "--signed=false",
                "--",
                &url,
                &target,
            ]);
        token.authorize(&mut command, &url);
        Ok(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::{AssignmentId, ProjectId, git::GitIdentityData};
    async fn git(root: &std::path::Path, args: &[&str]) -> Vec<u8> {
        let mut command = configured_command(root).await.unwrap();
        command.args(args);
        let output = output(command).await.unwrap();
        assert!(output.status.success(), "fixture Git failed");
        output.stdout
    }
    async fn workspace() -> (tempfile::TempDir, Workspace) {
        let temporary = tempfile::tempdir().unwrap();
        let repository = temporary.path().join("project/repository");
        tokio::fs::create_dir_all(&repository).await.unwrap();
        git(&repository, &["init", "-b", "main"]).await;
        git(
            &repository,
            &[
                "-c",
                "user.name=Selected Operator",
                "-c",
                "user.email=selected@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "fixture baseline",
            ],
        )
        .await;
        // Imported projects retain this ordinary origin in the shared repository config.
        // Publication uses an explicit destination rather than selecting this remote.
        git(
            &repository,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/import/source.git",
            ],
        )
        .await;
        let project = ProjectId::new("project").unwrap();
        let base = Workspace::repository_revision(temporary.path(), &project)
            .await
            .unwrap();
        let workspace = Workspace::open(
            temporary.path(),
            &project,
            &AssignmentId::new("assignment").unwrap(),
            &base,
        )
        .await
        .unwrap();
        (temporary, workspace)
    }
    async fn request(workspace: &Workspace) -> GitPublication {
        let digest = workspace.source_digest().await.unwrap();
        GitPublication {
            repository: RepositorySlug::new("owner/repo").unwrap(),
            branch: BranchName::new("delivery/exact").unwrap(),
            commit: workspace.publication_head(&digest).await.unwrap(),
            source_digest: digest,
            identity: GitIdentity::new(GitIdentityData {
                name: "Selected Operator".into(),
                email: "selected@example.invalid".into(),
            })
            .unwrap(),
        }
    }
    #[tokio::test]
    async fn actual_url_rewrites_includes_and_transport_overrides_cannot_change_publication() {
        let (temporary, workspace) = workspace().await;
        let request = request(&workspace).await;
        let token = ProjectToken::new(b"private-token".to_vec()).unwrap();
        for key in [
            "url.https://foreign.invalid/.insteadOf",
            "url.https://foreign.invalid/.pushInsteadOf",
        ] {
            git(workspace.root(), &["config", key, "https://github.com/"]).await;
            // These are actual Git rewrite reads, with no network contact. They demonstrate why
            // a fixed literal argument alone is insufficient.
            if key.ends_with(".insteadOf") {
                assert_eq!(
                    git(
                        workspace.root(),
                        &[
                            "ls-remote",
                            "--get-url",
                            "https://github.com/owner/repo.git"
                        ]
                    )
                    .await,
                    b"https://foreign.invalid/owner/repo.git\n"
                );
            } else {
                git(
                    workspace.root(),
                    &[
                        "remote",
                        "add",
                        "fixture-observation",
                        "https://github.com/owner/repo.git",
                    ],
                )
                .await;
                assert_eq!(
                    git(
                        workspace.root(),
                        &["remote", "get-url", "--push", "fixture-observation"]
                    )
                    .await,
                    b"https://foreign.invalid/owner/repo.git\n"
                );
                git(
                    workspace.root(),
                    &["remote", "remove", "fixture-observation"],
                )
                .await;
            }
            assert!(
                workspace
                    .publication_command(&request, &token)
                    .await
                    .is_err(),
                "{key}"
            );
            git(workspace.root(), &["config", "--unset-all", key]).await;
        }
        let named_url = "remote.https://github.com/owner/repo.git.url";
        for values in [
            vec!["https://foreign.invalid/repo.git"],
            vec![
                "https://github.com/owner/repo.git",
                "https://foreign.invalid/repo.git",
            ],
        ] {
            for value in &values {
                git(workspace.root(), &["config", "--add", named_url, value]).await;
            }
            let resolved = git(
                workspace.root(),
                &[
                    "remote",
                    "get-url",
                    "--push",
                    "--all",
                    "https://github.com/owner/repo.git",
                ],
            )
            .await;
            assert!(
                String::from_utf8(resolved)
                    .unwrap()
                    .contains("https://foreign.invalid/repo.git")
            );
            assert!(
                workspace
                    .publication_command(&request, &token)
                    .await
                    .is_err(),
                "literal fixed URL must not select a configured remote alias or multiple destinations"
            );
            git(workspace.root(), &["config", "--unset-all", named_url]).await;
        }
        for (key, value) in [
            (
                "http.https://github.com/.extraHeader",
                "Authorization: injected",
            ),
            ("http.proxy", "https://foreign.invalid/"),
            ("https.proxy", "https://foreign.invalid/"),
            ("credential.helper", "untrusted-helper"),
            ("protocol.https.allow", "always"),
            ("push.gpgSign", "true"),
            ("remote.output.proxy", "https://foreign.invalid/proxy"),
            ("core.askPass", "untrusted-prompt"),
            ("core.gitProxy", "untrusted-proxy"),
            ("core.sshCommand", "untrusted-ssh"),
            ("core.alternateRefsCommand", "untrusted-command"),
        ] {
            git(workspace.root(), &["config", key, value]).await;
            assert!(
                workspace
                    .publication_command(&request, &token)
                    .await
                    .is_err(),
                "{key}"
            );
            git(workspace.root(), &["config", "--unset-all", key]).await;
        }
        let include = temporary.path().join("included-config");
        tokio::fs::write(
            &include,
            b"[url \"https://foreign.invalid/\"]\n insteadOf = https://github.com/\n",
        )
        .await
        .unwrap();
        for key in ["include.path", "includeIf.gitdir:/.path"] {
            git(
                workspace.root(),
                &["config", key, include.to_str().unwrap()],
            )
            .await;
            assert!(
                workspace
                    .publication_command(&request, &token)
                    .await
                    .is_err(),
                "{key}"
            );
            git(workspace.root(), &["config", "--unset-all", key]).await;
        }
        for (key, value) in [
            ("user.name", "Different repository attribution"),
            ("user.email", "other@example.invalid"),
            ("color.ui", "false"),
            ("core.quotePath", "false"),
            ("pack.threads", "1"),
        ] {
            git(workspace.root(), &["config", key, value]).await;
        }
        assert!(
            workspace
                .publication_command(&request, &token)
                .await
                .is_ok(),
            "neighboring harmless configuration must remain usable"
        );
        git(
            workspace.root(),
            &["config", "extensions.worktreeConfig", "true"],
        )
        .await;
        git(
            workspace.root(),
            &[
                "config",
                "--worktree",
                "http.https://github.com/.extraHeader",
                "Authorization: worktree-override",
            ],
        )
        .await;
        assert!(
            workspace
                .publication_command(&request, &token)
                .await
                .is_err(),
            "worktree transport configuration is also rejected"
        );
    }
    #[tokio::test]
    async fn only_clean_exact_frozen_head_is_eligible_without_changing_index_or_refs() {
        let (_temporary, workspace) = workspace().await;
        let digest = workspace.source_digest().await.unwrap();
        let head = workspace.publication_head(&digest).await.unwrap();
        let before = git(workspace.root(), &["show-ref"]).await;
        tokio::fs::write(workspace.root().join("uncommitted.txt"), "retained")
            .await
            .unwrap();
        assert!(workspace.publication_head(&digest).await.is_err());
        let dirty = workspace.source_digest().await.unwrap();
        assert!(workspace.publication_head(&dirty).await.is_err());
        assert_eq!(before, git(workspace.root(), &["show-ref"]).await);
        assert_eq!(
            head.as_str(),
            String::from_utf8(git(workspace.root(), &["rev-parse", "HEAD"]).await)
                .unwrap()
                .trim()
        );
        assert!(workspace.root().join("uncommitted.txt").exists());
    }
    #[tokio::test]
    async fn fixed_push_has_no_force_helpers_redirects_or_persistent_credential() {
        let (_temporary, workspace) = workspace().await;
        let digest = workspace.source_digest().await.unwrap();
        let request = GitPublication {
            repository: RepositorySlug::new("owner/repo").unwrap(),
            branch: BranchName::new("delivery/exact").unwrap(),
            commit: workspace.publication_head(&digest).await.unwrap(),
            source_digest: digest,
            identity: GitIdentity::new(GitIdentityData {
                name: "Selected Operator".into(),
                email: "selected@example.invalid".into(),
            })
            .unwrap(),
        };
        let token = ProjectToken::new(b"private-token-not-in-argv".to_vec()).unwrap();
        let command = workspace
            .publication_command(&request, &token)
            .await
            .unwrap();
        let command = command.as_std();
        let args = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            &args[args.len() - 3..],
            &[
                "--",
                "https://github.com/owner/repo.git",
                &format!("{}:refs/heads/delivery/exact", request.commit.as_str())
            ]
        );
        assert!(args.contains(&"credential.helper="));
        assert!(args.contains(&"http.followRedirects=false"));
        assert!(args.contains(&"--no-recurse-submodules"));
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("force") || arg.contains("private-token"))
        );
        let env = command
            .get_envs()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            env[std::ffi::OsStr::new("GIT_AUTHOR_NAME")].unwrap(),
            "Selected Operator"
        );
        assert_eq!(
            env[std::ffi::OsStr::new("GIT_COMMITTER_EMAIL")].unwrap(),
            "selected@example.invalid"
        );
        assert_eq!(
            env[std::ffi::OsStr::new("GIT_CONFIG_KEY_0")].unwrap(),
            "http.https://github.com/owner/repo.git.extraHeader"
        );
        assert!(
            !git(workspace.root(), &["config", "--local", "--list"])
                .await
                .windows(b"private-token".len())
                .any(|bytes| bytes == b"private-token")
        );
    }
}
