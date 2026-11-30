//! Fixed Git metadata effects over frozen source. These ports grant no task or delivery authority.
use crate::lifecycle::{Workspace, configured_command, output};
use ironloom_core::{ActorId, validation::required};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::process::Output;

/// Actionable fixed-operation failure. Source/index state is never reset to recover from a failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CommitError {
    /// Another staged change is present; preserve it and resolve its ownership before retrying.
    #[error("existing staged changes must be handled before committing approved paths")]
    StagedChanges,
    /// An explicitly requested new path is ignored; this operation never force-adds it.
    #[error("an explicitly requested path is ignored by the repository")]
    IgnoredPath,
    /// No requested staged content differs from the original parent.
    #[error("the requested paths contain no commit changes")]
    NoChanges,
    /// Required Git identity or consistent worktree/index facts could not be established.
    #[error("configured Git identity or consistent commit inputs are unavailable")]
    Unavailable,
    /// Original source, index or ref changed before a native effect was admitted.
    #[error("original frozen source or Git inputs changed")]
    Changed,
    /// A native effect may have occurred; retain its original journal and inspect, never blindly retry.
    #[error("original commit outcome is uncertain; retain ownership and inspect it")]
    Uncertain,
}

/// Immutable service-journal inputs captured before staging; construction is read-only.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitPreparation {
    /// Original canonical assignment root.
    pub(super) root: std::path::PathBuf,
    /// Original symbolic assignment reference.
    pub(super) reference: String,
    /// Original exact destination parent.
    pub(super) parent: ActorId,
    /// Original parent tree.
    pub(super) original_tree: ActorId,
    /// Original raw index fingerprint.
    pub(super) original_index: ActorId,
    /// Exact inspected working source.
    pub(super) source_digest: ActorId,
    /// Explicit approved staging paths.
    pub(super) paths: Vec<String>,
    /// Original commit message.
    pub(super) message: String,
    /// Explicit captured author identity.
    pub(super) author: Identity,
    /// Explicit captured committer identity.
    pub(super) committer: Identity,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    /// Explicit configured name.
    pub(super) name: String,
    /// Explicit configured email.
    pub(super) email: String,
    /// Captured original Git date.
    pub(super) date: String,
}
/// The observed approved index tree, to persist before creating a commit or changing its ref.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedCommit {
    /// Original immutable commit preparation.
    pub(super) original: CommitPreparation,
    /// Observed staged tree.
    pub(super) tree: ActorId,
    /// Observed raw index fingerprint.
    pub(super) index: ActorId,
}
/// Exact observed local commit. It does not grant branch publication, merge or deployment permission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceCommit {
    commit: ActorId,
    parent: ActorId,
    tree: ActorId,
    source_digest: ActorId,
}
impl SourceCommit {
    /// Exact resulting local commit identity.
    pub fn commit(&self) -> &ActorId {
        &self.commit
    }
    /// Original expected parent, protected by the ref compare-and-swap.
    pub fn parent(&self) -> &ActorId {
        &self.parent
    }
    /// Exact approved staged tree used by commit-tree.
    pub fn tree(&self) -> &ActorId {
        &self.tree
    }
    /// Frozen source content retained unchanged through this metadata-only operation.
    pub fn source_digest(&self) -> &ActorId {
        &self.source_digest
    }
}
impl Workspace {
    /// Reads exact original inputs without staging or modifying source. The runtime must hold its
    /// project Git lock and current frozen task/content/gates/review authority, then journal these inputs.
    /// Preexisting staged changes remain unavailable; only the supplied product identity selects attribution.
    pub async fn inspect_commit(
        &self,
        selected_identity: &ironloom_core::git::GitIdentity,
        source_digest: &ActorId,
        paths: &[String],
        message: &str,
    ) -> Result<CommitPreparation, CommitError> {
        if paths.is_empty() || required("message", message).is_err() || message.contains('\0') {
            return Err(CommitError::Unavailable);
        }
        let mut unique = std::collections::BTreeSet::new();
        for path in paths {
            if !crate::files::ordinary_path(path) || !unique.insert(path) {
                return Err(CommitError::Unavailable);
            }
        }
        if self
            .source_digest()
            .await
            .map_err(|_| CommitError::Unavailable)?
            != *source_digest
        {
            return Err(CommitError::Changed);
        }
        let reference = self.commit_reference().await?;
        let parent = self.git_hash(&["rev-parse", "--verify", "HEAD"]).await?;
        let original_tree = self
            .git_hash(&["rev-parse", "--verify", "HEAD^{tree}"])
            .await?;
        let clean = self
            .commit_git(&[
                "diff",
                "--cached",
                "--quiet",
                "--ignore-submodules=none",
                "--no-ext-diff",
                "--no-textconv",
                "--ita-visible-in-index",
                "HEAD",
                "--",
            ])
            .await?;
        if clean.status.code() == Some(1) {
            return Err(CommitError::StagedChanges);
        }
        if !clean.status.success() {
            return Err(CommitError::Unavailable);
        }
        for path in paths {
            let ignored = self
                .commit_git(&["check-ignore", "--quiet", "--", path])
                .await?;
            match ignored.status.code() {
                Some(0) => return Err(CommitError::IgnoredPath),
                Some(1) => {}
                _ => return Err(CommitError::Unavailable),
            }
        }
        let identity = self.commit_identity(selected_identity).await?;
        let result = CommitPreparation {
            root: self.root().into(),
            reference,
            parent,
            original_tree,
            original_index: self.commit_index().await?,
            source_digest: source_digest.clone(),
            paths: paths.to_vec(),
            message: message.into(),
            author: identity.clone(),
            committer: identity,
        };
        self.check_commit_original(&result, &result.original_index)
            .await?;
        Ok(result)
    }
    /// Stages only the original explicit approved paths, with ordinary ignore rules and no force-add.
    /// The caller must have persisted the original journal and rechecked its exact current authority.
    /// A failed native effect remains uncertain; no index reset, source repair or automatic retry occurs.
    pub async fn stage_frozen_commit(
        &self,
        original: &CommitPreparation,
    ) -> Result<StagedCommit, CommitError> {
        self.check_commit_original(original, &original.original_index)
            .await?;
        let mut args = vec!["add", "-A", "--"];
        args.extend(original.paths.iter().map(String::as_str));
        let staged = self
            .commit_git(&args)
            .await
            .map_err(|_| CommitError::Uncertain)?;
        if !staged.status.success() {
            return Err(CommitError::Uncertain);
        }
        let tree = self
            .git_hash(&["write-tree"])
            .await
            .map_err(|_| CommitError::Uncertain)?;
        let index = self
            .commit_index()
            .await
            .map_err(|_| CommitError::Uncertain)?;
        self.check_commit_original(original, &index)
            .await
            .map_err(|_| CommitError::Uncertain)?;
        if tree == original.original_tree {
            return Err(CommitError::NoChanges);
        }
        Ok(StagedCommit {
            original: original.clone(),
            tree,
            index,
        })
    }
    /// Commits the exact recorded staged tree and updates only the original assignment ref by CAS.
    /// The runtime persists `staged` and rechecks current original authority before this call.
    /// Identity was captured from existing repository configuration; hooks, filters and signing do not run.
    pub async fn commit_frozen(&self, staged: &StagedCommit) -> Result<SourceCommit, CommitError> {
        self.check_commit_original(&staged.original, &staged.index)
            .await?;
        if self.git_hash(&["write-tree"]).await? != staged.tree {
            return Err(CommitError::Changed);
        }
        let mut command = self.commit_command().await?;
        command.args([
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            "--no-gpg-sign",
            staged.tree.as_str(),
            "-p",
            staged.original.parent.as_str(),
            "-m",
            &staged.original.message,
        ]);
        for (prefix, identity) in [
            ("GIT_AUTHOR", &staged.original.author),
            ("GIT_COMMITTER", &staged.original.committer),
        ] {
            command
                .env(format!("{prefix}_NAME"), &identity.name)
                .env(format!("{prefix}_EMAIL"), &identity.email)
                .env(format!("{prefix}_DATE"), &identity.date);
        }
        let created = output(command).await.map_err(|_| CommitError::Uncertain)?;
        let commit = hash_output(created).map_err(|_| CommitError::Uncertain)?;
        // Ref mutation is never attempted after observing new source/index/parent facts.
        self.check_commit_original(&staged.original, &staged.index)
            .await
            .map_err(|_| CommitError::Uncertain)?;
        let updated = self
            .commit_git(&[
                "update-ref",
                &staged.original.reference,
                commit.as_str(),
                staged.original.parent.as_str(),
            ])
            .await
            .map_err(|_| CommitError::Uncertain)?;
        if !updated.status.success() {
            return Err(CommitError::Uncertain);
        }
        self.observe_frozen_commit(staged)
            .await
            .map_err(|_| CommitError::Uncertain)
    }

    /// Reads the actual existing assignment head without changing source, index or references.
    /// A caller must separately validate the service-owned assignment binding and current access.
    pub async fn observed_revision(&self) -> Result<ActorId, CommitError> {
        let reference = self.commit_reference().await?;
        let revision = self.git_hash(&["rev-parse", "--verify", "HEAD"]).await?;
        if self.commit_reference().await? != reference {
            return Err(CommitError::Changed);
        }
        Ok(revision)
    }

    /// Verifies an immutable previously observed source commit for separately authorized integration.
    /// Unlike the original live-workspace guard this does not assert current source/index equality,
    /// revive an expired source claim or authorize result use; the runtime supplies that authority.
    pub async fn verify_source_commit_object(
        &self,
        original: &CommitPreparation,
        staged: &StagedCommit,
        expected: &SourceCommit,
    ) -> Result<(), CommitError> {
        validate_original(&staged.original)?;
        if original != &staged.original
            || expected.parent != staged.original.parent
            || expected.tree != staged.tree
            || expected.source_digest != staged.original.source_digest
        {
            return Err(CommitError::Changed);
        }
        let object = self
            .git_hash(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{}^{{commit}}", expected.commit.as_str()),
            ])
            .await?;
        if object != expected.commit {
            return Err(CommitError::Changed);
        }
        let actual = self
            .commit_git(&["cat-file", "commit", object.as_str()])
            .await?;
        if !actual.status.success() || actual.stdout != expected_commit_body(staged).as_bytes() {
            return Err(CommitError::Changed);
        }
        Ok(())
    }

    /// Observes an original staged operation without creating objects, restaging or updating refs.
    /// Only the exact recorded parent/tree/message/author/committer and unchanged source/index/ref
    /// establish its completed result. Anything else retains uncertainty; absence never permits retry.
    pub async fn observe_frozen_commit(
        &self,
        staged: &StagedCommit,
    ) -> Result<SourceCommit, CommitError> {
        validate_original(&staged.original)?;
        if self.root() != staged.original.root
            || self.commit_reference().await? != staged.original.reference
            || self.commit_index().await? != staged.index
            || self
                .source_digest()
                .await
                .map_err(|_| CommitError::Unavailable)?
                != staged.original.source_digest
        {
            return Err(CommitError::Changed);
        }
        let commit = self.git_hash(&["rev-parse", "--verify", "HEAD"]).await?;
        let actual = self
            .commit_git(&["cat-file", "commit", commit.as_str()])
            .await?;
        if !actual.status.success() || actual.stdout != expected_commit_body(staged).as_bytes() {
            return Err(CommitError::Changed);
        }
        Ok(SourceCommit {
            commit,
            parent: staged.original.parent.clone(),
            tree: staged.tree.clone(),
            source_digest: staged.original.source_digest.clone(),
        })
    }
    /// Checks exact captured source, original index, parent and assignment reference.
    pub(super) async fn check_commit_original(
        &self,
        original: &CommitPreparation,
        index: &ActorId,
    ) -> Result<(), CommitError> {
        validate_original(original)?;
        if self.root() != original.root
            || self.commit_reference().await? != original.reference
            || self.git_hash(&["rev-parse", "--verify", "HEAD"]).await? != original.parent
            || self.commit_index().await? != *index
            || self
                .source_digest()
                .await
                .map_err(|_| CommitError::Unavailable)?
                != original.source_digest
        {
            return Err(CommitError::Changed);
        }
        Ok(())
    }
    /// Requires the existing symbolic assignment reference.
    pub(super) async fn commit_reference(&self) -> Result<String, CommitError> {
        let result = self
            .commit_git(&["symbolic-ref", "--quiet", "HEAD"])
            .await?;
        let reference = text_output(result)?;
        if reference != format!("refs/heads/{}", self.branch().as_str()) {
            return Err(CommitError::Changed);
        }
        Ok(reference)
    }
    /// Captures the exact selected identity and an original operation timestamp, without repo fallback.
    pub(super) async fn commit_identity(
        &self,
        selected: &ironloom_core::git::GitIdentity,
    ) -> Result<Identity, CommitError> {
        let mut command = self.commit_command().await?;
        for prefix in ["GIT_AUTHOR", "GIT_COMMITTER"] {
            command
                .env(format!("{prefix}_NAME"), &selected.name)
                .env(format!("{prefix}_EMAIL"), &selected.email);
        }
        command.args(["var", "GIT_AUTHOR_IDENT"]);
        let value = text_output(
            output(command)
                .await
                .map_err(|_| CommitError::Unavailable)?,
        )?;
        let (name_email, date) = value.rsplit_once("> ").ok_or(CommitError::Unavailable)?;
        let (name, email) = name_email
            .rsplit_once(" <")
            .ok_or(CommitError::Unavailable)?;
        if name != selected.name || email != selected.email || date.is_empty() {
            return Err(CommitError::Unavailable);
        }
        Ok(Identity {
            name: name.into(),
            email: email.into(),
            date: date.into(),
        })
    }
    /// Hashes raw index entries without porcelain diff configuration.
    pub(super) async fn commit_index(&self) -> Result<ActorId, CommitError> {
        let value = self.commit_git(&["ls-files", "--stage", "-z"]).await?;
        if !value.status.success() {
            return Err(CommitError::Unavailable);
        }
        ActorId::new(hex::encode(Sha256::digest(value.stdout)))
            .map_err(|_| CommitError::Unavailable)
    }
    /// Reads one exact native Git object identity.
    pub(super) async fn git_hash(&self, args: &[&str]) -> Result<ActorId, CommitError> {
        hash_output(self.commit_git(args).await?)
    }
    /// Builds the existing hardened command for fixed native Git phases.
    pub(super) async fn commit_command(&self) -> Result<tokio::process::Command, CommitError> {
        let mut command = configured_command(self.root())
            .await
            .map_err(|_| CommitError::Unavailable)?;
        command.env("GIT_NO_REPLACE_OBJECTS", "1").args([
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ]);
        Ok(command)
    }
    /// Runs fixed Git arguments with the owning hardened environment.
    pub(super) async fn commit_git(&self, args: &[&str]) -> Result<Output, CommitError> {
        let mut command = self.commit_command().await?;
        // check-ignore consumes literal filenames and rejects Git's global pathspec-magic flag.
        if args.first() == Some(&"add") {
            command.arg("--literal-pathspecs");
        }
        command.args(args);
        output(command).await.map_err(|_| CommitError::Unavailable)
    }
}
fn text_output(output: Output) -> Result<String, CommitError> {
    if !output.status.success() {
        return Err(CommitError::Unavailable);
    }
    let value = String::from_utf8(output.stdout).map_err(|_| CommitError::Unavailable)?;
    Ok(value.trim_end_matches('\n').into())
}
fn hash_output(output: Output) -> Result<ActorId, CommitError> {
    let hash = text_output(output)?;
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CommitError::Unavailable);
    }
    ActorId::new(hash).map_err(|_| CommitError::Unavailable)
}

fn validate_original(original: &CommitPreparation) -> Result<(), CommitError> {
    let mut unique = std::collections::BTreeSet::new();
    if !original.root.is_absolute()
        || original.paths.is_empty()
        || original
            .paths
            .iter()
            .any(|path| !crate::files::ordinary_path(path) || !unique.insert(path))
        || required("message", &original.message).is_err()
        || original.message.contains('\0')
        || [&original.author, &original.committer]
            .iter()
            .any(|identity| {
                [
                    identity.name.as_str(),
                    identity.email.as_str(),
                    identity.date.as_str(),
                ]
                .iter()
                .any(|value| value.is_empty() || value.contains(['\0', '\r', '\n']))
            })
    {
        return Err(CommitError::Unavailable);
    }
    Ok(())
}
/// Reconstructs exact original single-parent commit bytes for observation only.
pub(super) fn expected_commit_body(staged: &StagedCommit) -> String {
    let original = &staged.original;
    let mut body = format!(
        "tree {}\nparent {}\nauthor {} <{}> {}\ncommitter {} <{}> {}\n\n{}",
        staged.tree.as_str(),
        original.parent.as_str(),
        original.author.name,
        original.author.email,
        original.author.date,
        original.committer.name,
        original.committer.email,
        original.committer.date,
        original.message
    );
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture_identity() -> ironloom_core::git::GitIdentity {
        ironloom_core::git::GitIdentity::new(ironloom_core::git::GitIdentityData {
            name: "Fixture Author".into(),
            email: "fixture@example.invalid".into(),
        })
        .unwrap()
    }
    use ironloom_core::{AssignmentId, ProjectId};
    async fn git(root: &std::path::Path, args: &[&str]) -> Vec<u8> {
        let mut command = configured_command(root).await.unwrap();
        command.args(args);
        let result = output(command).await.unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    }
    async fn workspace() -> (tempfile::TempDir, Workspace) {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("project/repository");
        tokio::fs::create_dir_all(&repository).await.unwrap();
        git(&repository, &["init", "-b", "main"]).await;
        git(&repository, &["config", "user.name", "Fixture Author"]).await;
        git(
            &repository,
            &["config", "user.email", "fixture@example.invalid"],
        )
        .await;
        for (path, bytes) in [
            ("approved.txt", "before"),
            ("unrelated.txt", "retained"),
            (".gitignore", "private.bin\n"),
        ] {
            tokio::fs::write(repository.join(path), bytes)
                .await
                .unwrap();
        }
        git(
            &repository,
            &["add", "--", "approved.txt", "unrelated.txt", ".gitignore"],
        )
        .await;
        git(&repository, &["commit", "-m", "initial"]).await;
        let project = ProjectId::new("project").unwrap();
        let base = Workspace::repository_revision(root.path(), &project)
            .await
            .unwrap();
        let workspace = Workspace::open(
            root.path(),
            &project,
            &AssignmentId::new("assignment").unwrap(),
            &base,
        )
        .await
        .unwrap();
        (root, workspace)
    }
    #[tokio::test]
    async fn immutable_source_object_observation_does_not_claim_current_working_source_authority() {
        let (_temporary, workspace) = workspace().await;
        tokio::fs::write(
            workspace.root().join("approved.txt"),
            "sealed original change",
        )
        .await
        .unwrap();
        let digest = workspace.source_digest().await.unwrap();
        let original = workspace
            .inspect_commit(
                &fixture_identity(),
                &digest,
                &["approved.txt".into()],
                "Original reviewed source",
            )
            .await
            .unwrap();
        let staged = workspace.stage_frozen_commit(&original).await.unwrap();
        let committed = workspace.commit_frozen(&staged).await.unwrap();
        assert_eq!(
            workspace.observed_revision().await.unwrap(),
            *committed.commit()
        );
        tokio::fs::write(
            workspace.root().join("approved.txt"),
            "later uncommitted work",
        )
        .await
        .unwrap();
        let current = workspace.source_digest().await.unwrap();
        assert!(workspace.observe_frozen_commit(&staged).await.is_err());
        workspace
            .verify_source_commit_object(&original, &staged, &committed)
            .await
            .unwrap();
        assert_eq!(workspace.source_digest().await.unwrap(), current);
        let mut wrong_original = original.clone();
        wrong_original.message.push_str(" changed original");
        assert_eq!(
            workspace
                .verify_source_commit_object(&wrong_original, &staged, &committed)
                .await
                .unwrap_err(),
            CommitError::Changed
        );
        let mut wrong = committed.clone();
        wrong.source_digest = current;
        assert_eq!(
            workspace
                .verify_source_commit_object(&original, &staged, &wrong)
                .await
                .unwrap_err(),
            CommitError::Changed
        );
    }

    #[tokio::test]
    async fn configured_submodule_diff_cannot_hide_unrelated_staged_gitlink() {
        let (_temporary, workspace) = workspace().await;
        git(
            workspace.root(),
            &["config", "diff.ignoreSubmodules", "all"],
        )
        .await;
        let head = git(workspace.root(), &["rev-parse", "HEAD"]).await;
        let head = std::str::from_utf8(&head).unwrap().trim();
        git(
            workspace.root(),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},unrelated-module"),
            ],
        )
        .await;
        tokio::fs::write(workspace.root().join("approved.txt"), "approved new source")
            .await
            .unwrap();
        let index = git(workspace.root(), &["ls-files", "--stage", "-z"]).await;
        let digest = workspace.source_digest().await.unwrap();
        assert_eq!(
            workspace
                .inspect_commit(
                    &fixture_identity(),
                    &digest,
                    &["approved.txt".into()],
                    "fix: approved source only"
                )
                .await
                .unwrap_err(),
            CommitError::StagedChanges,
            "repository diff settings must not hide an unrelated staged gitlink"
        );
        assert_eq!(
            git(workspace.root(), &["ls-files", "--stage", "-z"]).await,
            index,
            "denial must preserve the exact unrelated staged entry"
        );
        assert_eq!(
            git(workspace.root(), &["rev-parse", "HEAD"]).await,
            format!("{head}\n").as_bytes()
        );
        assert_eq!(workspace.source_digest().await.unwrap(), digest);
        // Later phases compare raw original index entries, not configured porcelain diff output.
        git(
            workspace.root(),
            &["update-index", "--force-remove", "unrelated-module"],
        )
        .await;
        let original = workspace
            .inspect_commit(
                &fixture_identity(),
                &digest,
                &["approved.txt".into()],
                "fix: approved source only",
            )
            .await
            .unwrap();
        git(
            workspace.root(),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},unrelated-module"),
            ],
        )
        .await;
        assert_eq!(
            workspace.stage_frozen_commit(&original).await.unwrap_err(),
            CommitError::Changed
        );
        assert_eq!(
            git(workspace.root(), &["ls-files", "--stage", "-z"]).await,
            index
        );
        git(
            workspace.root(),
            &["update-index", "--force-remove", "unrelated-module"],
        )
        .await;
        let staged = workspace.stage_frozen_commit(&original).await.unwrap();
        git(
            workspace.root(),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},unrelated-module"),
            ],
        )
        .await;
        let retained = git(workspace.root(), &["ls-files", "--stage", "-z"]).await;
        assert_eq!(
            workspace.commit_frozen(&staged).await.unwrap_err(),
            CommitError::Changed
        );
        assert_eq!(
            git(workspace.root(), &["ls-files", "--stage", "-z"]).await,
            retained
        );
        assert_eq!(
            git(workspace.root(), &["rev-parse", "HEAD"]).await,
            format!("{head}\n").as_bytes()
        );
        git(
            workspace.root(),
            &["update-index", "--force-remove", "unrelated-module"],
        )
        .await;
        workspace.commit_frozen(&staged).await.unwrap();
        git(
            workspace.root(),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},unrelated-module"),
            ],
        )
        .await;
        let committed = git(workspace.root(), &["rev-parse", "HEAD"]).await;
        assert_eq!(
            workspace.observe_frozen_commit(&staged).await.unwrap_err(),
            CommitError::Changed
        );
        assert_eq!(
            git(workspace.root(), &["rev-parse", "HEAD"]).await,
            committed
        );
        assert_eq!(workspace.source_digest().await.unwrap(), digest);
    }

    #[tokio::test]
    async fn fixed_commit_preserves_all_inspected_source_but_only_commits_approved_paths() {
        let (temporary, workspace) = workspace().await;
        let marker = temporary.path().join("must-not-run");
        let repository = temporary.path().join("project/repository");
        for key in ["author.name", "committer.name"] {
            git(&repository, &["config", key, "Repository Override"]).await;
        }
        for key in ["author.email", "committer.email"] {
            git(&repository, &["config", key, "override@example.invalid"]).await;
        }
        let hook = repository.join(".git/hooks/pre-commit");
        tokio::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display()))
            .await
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))
                .await
                .unwrap();
        }
        git(
            &repository,
            &[
                "config",
                "filter.fixture.clean",
                &format!("touch '{}'; cat", marker.display()),
            ],
        )
        .await;
        git(&repository, &["config", "filter.fixture.required", "true"]).await;
        tokio::fs::write(
            workspace.root().join(".gitattributes"),
            "*.txt filter=fixture\n",
        )
        .await
        .unwrap();
        tokio::fs::write(workspace.root().join("approved.txt"), "after")
            .await
            .unwrap();
        tokio::fs::write(
            workspace.root().join("unrelated.txt"),
            "dirty retained source",
        )
        .await
        .unwrap();
        tokio::fs::write(
            workspace.root().join("private.bin"),
            "ignored retained source",
        )
        .await
        .unwrap();
        tokio::fs::create_dir(workspace.root().join("empty"))
            .await
            .unwrap();
        let digest = workspace.source_digest().await.unwrap();
        let original = workspace
            .inspect_commit(
                &fixture_identity(),
                &digest,
                &["approved.txt".into()],
                "feat: exact approved change",
            )
            .await
            .unwrap();
        let parent = original.parent.clone();
        assert_eq!(original.author.name, fixture_identity().name);
        assert_eq!(original.author.email, fixture_identity().email);
        assert_eq!(original.author, original.committer);
        let staged = workspace.stage_frozen_commit(&original).await.unwrap();
        assert_eq!(workspace.source_digest().await.unwrap(), digest);
        let committed = workspace.commit_frozen(&staged).await.unwrap();
        assert_eq!(committed.parent(), &parent);
        assert_eq!(committed.source_digest(), &digest);
        assert_ne!(committed.commit(), &parent);
        assert_eq!(
            git(
                workspace.root(),
                &["show", "-s", "--format=%an <%ae>%n%cn <%ce>", "HEAD"]
            )
            .await,
            b"Fixture Author <fixture@example.invalid>\nFixture Author <fixture@example.invalid>\n"
        );
        assert_eq!(
            git(workspace.root(), &["show", "HEAD:approved.txt"]).await,
            b"after"
        );
        assert_eq!(
            git(workspace.root(), &["show", "HEAD:unrelated.txt"]).await,
            b"retained"
        );
        assert_eq!(
            tokio::fs::read(workspace.root().join("unrelated.txt"))
                .await
                .unwrap(),
            b"dirty retained source"
        );
        assert_eq!(
            tokio::fs::read(workspace.root().join("private.bin"))
                .await
                .unwrap(),
            b"ignored retained source"
        );
        assert!(workspace.root().join("empty").is_dir());
        assert_eq!(workspace.source_digest().await.unwrap(), digest);
        assert!(
            !marker.exists(),
            "configured hooks and filters must not execute"
        );
        assert_eq!(
            workspace
                .inspect_commit(
                    &fixture_identity(),
                    &digest,
                    &["private.bin".into()],
                    "private"
                )
                .await
                .unwrap_err(),
            CommitError::IgnoredPath
        );
    }
    #[tokio::test]
    async fn recovery_observes_only_exact_original_commit_without_retry_or_source_changes() {
        let (_temporary, workspace) = workspace().await;
        tokio::fs::write(workspace.root().join("approved.txt"), "exact change")
            .await
            .unwrap();
        let digest = workspace.source_digest().await.unwrap();
        let original = workspace
            .inspect_commit(
                &fixture_identity(),
                &digest,
                &["approved.txt".into()],
                "feat: observed original\n\nExact second paragraph",
            )
            .await
            .unwrap();
        let staged = workspace.stage_frozen_commit(&original).await.unwrap();
        let before = workspace.commit_index().await.unwrap();
        assert_eq!(
            workspace.observe_frozen_commit(&staged).await.unwrap_err(),
            CommitError::Changed,
            "a staged index is not a completed commit"
        );
        assert_eq!(workspace.commit_index().await.unwrap(), before);
        let committed = workspace.commit_frozen(&staged).await.unwrap();
        let saved = staged.clone();
        assert_eq!(
            workspace.observe_frozen_commit(&saved).await.unwrap(),
            committed
        );
        assert_eq!(
            workspace.observe_frozen_commit(&saved).await.unwrap(),
            committed,
            "observation is repeatable and does not create another commit"
        );
        assert_eq!(workspace.source_digest().await.unwrap(), digest);
        let mut foreign = saved.clone();
        foreign.original.message = "Another operation".into();
        assert_eq!(
            workspace.observe_frozen_commit(&foreign).await.unwrap_err(),
            CommitError::Changed
        );
        foreign = saved.clone();
        foreign.original.author.email = "other@example.invalid".into();
        assert_eq!(
            workspace.observe_frozen_commit(&foreign).await.unwrap_err(),
            CommitError::Changed
        );
        foreign = saved.clone();
        foreign.original.paths = vec![".ironloom/private".into()];
        assert_eq!(
            workspace.observe_frozen_commit(&foreign).await.unwrap_err(),
            CommitError::Unavailable
        );
        assert_eq!(
            workspace
                .stage_frozen_commit(&foreign.original)
                .await
                .unwrap_err(),
            CommitError::Unavailable
        );
        assert_eq!(workspace.commit_index().await.unwrap(), before);
        assert_eq!(
            workspace.git_hash(&["rev-parse", "HEAD"]).await.unwrap(),
            *committed.commit()
        );
    }
    #[tokio::test]
    async fn unrelated_staged_changes_are_rejected_without_touching_the_index_or_source() {
        let (_temporary, workspace) = workspace().await;
        tokio::fs::write(
            workspace.root().join("approved.txt"),
            "approved dirty source",
        )
        .await
        .unwrap();
        tokio::fs::write(
            workspace.root().join("unrelated.txt"),
            "someone else staged this",
        )
        .await
        .unwrap();
        git(workspace.root(), &["add", "--", "unrelated.txt"]).await;
        let index_path = text_output(
            workspace
                .commit_git(&["rev-parse", "--git-path", "index"])
                .await
                .unwrap(),
        )
        .unwrap();
        let index_path = std::path::PathBuf::from(index_path);
        let index_path = if index_path.is_absolute() {
            index_path
        } else {
            workspace.root().join(index_path)
        };
        let bytes = tokio::fs::read(&index_path).await.unwrap();
        let digest = workspace.source_digest().await.unwrap();
        let head = workspace.git_hash(&["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(
            workspace
                .inspect_commit(
                    &fixture_identity(),
                    &digest,
                    &["approved.txt".into()],
                    "approved"
                )
                .await
                .unwrap_err(),
            CommitError::StagedChanges
        );
        assert_eq!(tokio::fs::read(index_path).await.unwrap(), bytes);
        assert_eq!(workspace.source_digest().await.unwrap(), digest);
        assert_eq!(
            workspace.git_hash(&["rev-parse", "HEAD"]).await.unwrap(),
            head
        );
    }
    #[tokio::test]
    async fn original_source_index_and_explicit_identity_are_required_without_repair_or_retry() {
        let (temporary, workspace) = workspace().await;
        let repository = temporary.path().join("project/repository");
        tokio::fs::write(workspace.root().join("approved.txt"), "approved")
            .await
            .unwrap();
        let digest = workspace.source_digest().await.unwrap();
        git(&repository, &["config", "--unset", "user.email"]).await;
        let selected = workspace
            .inspect_commit(
                &fixture_identity(),
                &digest,
                &["approved.txt".into()],
                "approved",
            )
            .await
            .unwrap();
        assert_eq!(selected.author.email, "fixture@example.invalid");
        assert_eq!(selected.author, selected.committer);
        git(
            &repository,
            &["config", "user.email", "fixture@example.invalid"],
        )
        .await;
        let original = workspace
            .inspect_commit(
                &fixture_identity(),
                &digest,
                &["approved.txt".into()],
                "approved",
            )
            .await
            .unwrap();
        tokio::fs::write(workspace.root().join("unrelated.txt"), "new drift")
            .await
            .unwrap();
        assert_eq!(
            workspace.stage_frozen_commit(&original).await.unwrap_err(),
            CommitError::Changed
        );
        assert_eq!(
            workspace.commit_index().await.unwrap(),
            original.original_index
        );
        let current = workspace.source_digest().await.unwrap();
        let original = workspace
            .inspect_commit(
                &fixture_identity(),
                &current,
                &["approved.txt".into()],
                "approved",
            )
            .await
            .unwrap();
        let staged = workspace.stage_frozen_commit(&original).await.unwrap();
        git(workspace.root(), &["add", "--", "unrelated.txt"]).await;
        let foreign_index = workspace.commit_index().await.unwrap();
        assert_eq!(
            workspace.commit_frozen(&staged).await.unwrap_err(),
            CommitError::Changed
        );
        assert_eq!(workspace.commit_index().await.unwrap(), foreign_index);
        assert_eq!(
            workspace.git_hash(&["rev-parse", "HEAD"]).await.unwrap(),
            original.parent
        );
    }
}
