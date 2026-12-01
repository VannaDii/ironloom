//! Fixed authenticated Git push; runtime supplies authority and durable original admission.
use crate::{
    lifecycle::{Workspace, WorkspaceError, configured_command, output},
    projects::ProjectToken,
};
use ironloom_core::{ActorId, BranchName, RepositorySlug, git::GitIdentity};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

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
    async fn publication_command(
        &self,
        request: &GitPublication,
        token: &ProjectToken,
    ) -> Result<Command, WorkspaceError> {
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
        let url = format!("https://github.com/{}.git", request.repository.as_str());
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
