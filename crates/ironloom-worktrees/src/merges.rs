//! Fixed two-parent integration retains original trees, index and conflict state without repair guesses.
use crate::{
    commits::{CommitError, CommitPreparation, StagedCommit, expected_commit_body},
    factory::WorkerPaths,
    files::FileAction,
    lifecycle::{Workspace, output},
};
use ironloom_core::ActorId;
use serde::{Deserialize, Serialize};

const EXTERNAL_MERGE_DRIVER: &str = "^merge\\..*\\.driver$";
const GIT_OBJECT_LENGTHS: [usize; 2] = [40, 64];

/// Fixed merge failure; missing or uncertain native observations never authorize replacement.
#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum MergeError {
    /// Existing fixed commit validation failed without changing its meaning.
    #[error(transparent)]
    Commit(#[from] CommitError),
    /// The repository requires an unavailable or unsafe native merge behavior.
    #[error("fixed integration inputs or built-in merge support are unavailable")]
    Unavailable,
    /// Affected paths are outside the actual approved implementor scope.
    #[error("integration affects paths outside the approved implementor scope")]
    Scope,
    /// Applying the computed tree would overwrite retained source work.
    #[error("integration would overwrite existing dirty or untracked source")]
    DirtyOverlap,
    /// Original native effect may have begun; retain its exact ownership and inspect it.
    #[error("the original integration effect remains uncertain")]
    Uncertain,
}
/// Exact inputs to journal before computing/materializing the fixed integration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergePreparation {
    original: CommitPreparation,
    source: ActorId,
    scope: WorkerPaths,
}
/// One observed computed tree, including exact conflict paths rather than a resolution heuristic.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputedMerge {
    original: MergePreparation,
    tree: ActorId,
    paths: Vec<String>,
    conflicts: Vec<String>,
}
impl ComputedMerge {
    /// Exact paths whose tracked content changes from the original destination tree.
    pub fn paths(&self) -> &[String] {
        &self.paths
    }
    /// Conflicts reported by the fixed native merge; none implies no repair judgment by the service.
    pub fn conflicts(&self) -> &[String] {
        &self.conflicts
    }
}
/// Confirmed materialization is not a completed integration step or a passing review.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterializedMerge {
    computed: ComputedMerge,
    index: ActorId,
    source_digest: ActorId,
}
impl MaterializedMerge {
    /// Exact conflict paths retained for a real scoped implementor decision.
    pub fn conflicts(&self) -> &[String] {
        self.computed.conflicts()
    }
    /// Exact post-materialization source identity, including retained unrelated dirty source.
    pub fn source_digest(&self) -> &ActorId {
        &self.source_digest
    }
}
/// Original reviewed finalization inputs, journaled separately before explicit staging.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeFinalization {
    original: CommitPreparation,
    source: ActorId,
}
/// Observed staged combined tree; the runtime must persist it before native commit/ref effects.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedMerge {
    staged: StagedCommit,
    source: ActorId,
}
/// Exact observed two-parent result, eligible only after independent current runtime checks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeCommit {
    commit: ActorId,
    destination: ActorId,
    source: ActorId,
    tree: ActorId,
    source_digest: ActorId,
}
impl MergeCommit {
    /// Actual resulting head used as the next approved ordered step's expected destination.
    pub fn commit(&self) -> &ActorId {
        &self.commit
    }
    /// Original first parent, not an arbitrary replacement reference.
    pub fn destination(&self) -> &ActorId {
        &self.destination
    }
    /// Exact approved source commit retained as second parent.
    pub fn source(&self) -> &ActorId {
        &self.source
    }
    /// Combined reviewed tree used by the native commit.
    pub fn tree(&self) -> &ActorId {
        &self.tree
    }
    /// Actual reviewed working source, retained unchanged through finalization.
    pub fn source_digest(&self) -> &ActorId {
        &self.source_digest
    }
}
impl Workspace {
    /// Captures exact original parents, source/index and approved scope. No merge is performed here.
    /// The caller must bind service-approved source provenance and hold its existing project Git lock.
    pub async fn inspect_merge(
        &self,
        selected_identity: &ironloom_core::git::GitIdentity,
        source: &ActorId,
        expected_destination: &ActorId,
        source_digest: &ActorId,
        scope: &WorkerPaths,
        message: &str,
    ) -> Result<MergePreparation, MergeError> {
        if !object_id(source.as_str()) || !object_id(expected_destination.as_str()) {
            return Err(MergeError::Unavailable);
        }
        self.require_builtin_merge().await?;
        let paths: Vec<String> = scope
            .write_files
            .iter()
            .chain(&scope.write_directories)
            .cloned()
            .collect();
        let original = self
            .inspect_commit(selected_identity, source_digest, &paths, message)
            .await?;
        if original.parent != *expected_destination
            || self
                .git_hash(&[
                    "rev-parse",
                    "--verify",
                    &format!("{}^{{commit}}", source.as_str()),
                ])
                .await?
                != *source
        {
            return Err(CommitError::Changed.into());
        }
        Ok(MergePreparation {
            original,
            source: source.clone(),
            scope: scope.clone(),
        })
    }
    /// Computes the fixed built-in merge tree after the original inputs are durable. It never edits
    /// working source/index/ref; created Git objects alone do not complete the integration.
    pub async fn compute_merge(
        &self,
        original: &MergePreparation,
    ) -> Result<ComputedMerge, MergeError> {
        self.require_merge_original(original).await?;
        let merged = self
            .commit_git(&[
                "-c",
                "merge.renormalize=false",
                "-c",
                "merge.conflictStyle=merge",
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                "-z",
                original.original.parent.as_str(),
                original.source.as_str(),
            ])
            .await?;
        let conflict = match merged.status.code() {
            Some(0) => false,
            Some(1) => true,
            _ => return Err(MergeError::Uncertain),
        };
        let mut fields = merged.stdout.split(|byte| *byte == 0);
        let tree = parse_object(fields.next().ok_or(MergeError::Unavailable)?)?;
        let conflicts = paths(fields.filter(|path| !path.is_empty()))?;
        if conflict == conflicts.is_empty() {
            return Err(MergeError::Unavailable);
        }
        let changed = self
            .merge_changed_paths(&original.original.original_tree, &tree)
            .await?;
        for path in &changed {
            FileAction::Remove { path: path.clone() }
                .scope(&original.scope)
                .map_err(|_| MergeError::Scope)?;
        }
        self.require_merge_original(original).await?;
        Ok(ComputedMerge {
            original: original.clone(),
            tree,
            paths: changed,
            conflicts,
        })
    }
    /// Materializes only the original computed approved tree. Dirty/untracked overlap fails without
    /// reset/abort/clean. The runtime retains uncertainty if any native write may have begun.
    pub async fn materialize_merge(
        &self,
        computed: &ComputedMerge,
    ) -> Result<MaterializedMerge, MergeError> {
        self.require_merge_original(&computed.original).await?;
        if !object_id(computed.tree.as_str()) {
            return Err(MergeError::Unavailable);
        }
        if self
            .merge_changed_paths(&computed.original.original.original_tree, &computed.tree)
            .await?
            != computed.paths
        {
            return Err(MergeError::Scope);
        }
        for path in &computed.paths {
            FileAction::Remove { path: path.clone() }
                .scope(&computed.original.scope)
                .map_err(|_| MergeError::Scope)?;
            let tracked = self
                .commit_git(&["ls-files", "--error-unmatch", "--", path])
                .await?;
            if !tracked.status.success()
                && tokio::fs::symlink_metadata(self.root().join(path))
                    .await
                    .is_ok()
            {
                return Err(MergeError::DirtyOverlap);
            }
        }
        let args = [
            "read-tree",
            "-m",
            "-u",
            computed.original.original.original_tree.as_str(),
            computed.tree.as_str(),
        ];
        let dry = self
            .commit_git(&[
                "read-tree",
                "-n",
                "-m",
                "-u",
                computed.original.original.original_tree.as_str(),
                computed.tree.as_str(),
            ])
            .await?;
        if !dry.status.success() {
            return Err(MergeError::DirtyOverlap);
        }
        self.require_merge_original(&computed.original).await?;
        let applied = self
            .commit_git(&args)
            .await
            .map_err(|_| MergeError::Uncertain)?;
        if !applied.status.success() {
            return Err(MergeError::Uncertain);
        }
        self.observe_materialized_merge(computed)
            .await
            .map_err(|_| MergeError::Uncertain)
    }
    /// Observes original materialization only; no missing or mismatched state authorizes retry.
    pub async fn observe_materialized_merge(
        &self,
        computed: &ComputedMerge,
    ) -> Result<MaterializedMerge, MergeError> {
        if self.root() != computed.original.original.root
            || self.commit_reference().await? != computed.original.original.reference
            || self.git_hash(&["rev-parse", "HEAD"]).await? != computed.original.original.parent
            || self.git_hash(&["write-tree"]).await? != computed.tree
        {
            return Err(CommitError::Changed.into());
        }
        for path in &computed.paths {
            let changed = self
                .commit_git(&[
                    "diff-files",
                    "--quiet",
                    "--ignore-submodules=none",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--",
                    path,
                ])
                .await?;
            if !changed.status.success() {
                return Err(CommitError::Changed.into());
            }
        }
        Ok(MaterializedMerge {
            computed: computed.clone(),
            index: self.commit_index().await?,
            source_digest: self
                .source_digest()
                .await
                .map_err(|_| MergeError::Unavailable)?,
        })
    }
    /// Captures exact reviewed combined source after any explicit scoped repair. Conflict markers
    /// are never inspected as a heuristic: only actual configured gates/review may authorize use.
    pub async fn inspect_merge_finalization(
        &self,
        selected_identity: &ironloom_core::git::GitIdentity,
        materialized: &MaterializedMerge,
        reviewed_digest: &ActorId,
        requested_paths: &[String],
        message: &str,
    ) -> Result<MergeFinalization, MergeError> {
        let merge = &materialized.computed;
        let mut selected = std::collections::BTreeSet::new();
        for path in requested_paths {
            if !selected.insert(path) {
                return Err(MergeError::Scope);
            }
            FileAction::Remove { path: path.clone() }
                .scope(&merge.original.scope)
                .map_err(|_| MergeError::Scope)?;
            let ignored = self
                .commit_git(&["check-ignore", "--quiet", "--", path])
                .await?;
            if ignored.status.code() != Some(1) {
                return Err(MergeError::Scope);
            }
        }
        if !merge.paths.iter().all(|path| selected.contains(path))
            || requested_paths.is_empty()
            || ironloom_core::validation::required("message", message).is_err()
            || message.contains('\0')
        {
            return Err(MergeError::Scope);
        }
        if self.root() != merge.original.original.root
            || self.commit_reference().await? != merge.original.original.reference
            || self.git_hash(&["rev-parse", "HEAD"]).await? != merge.original.original.parent
            || self.commit_index().await? != materialized.index
            || self
                .source_digest()
                .await
                .map_err(|_| MergeError::Unavailable)?
                != *reviewed_digest
        {
            return Err(CommitError::Changed.into());
        }
        let mut original = merge.original.original.clone();
        original.original_index = materialized.index.clone();
        original.source_digest = reviewed_digest.clone();
        original.paths = requested_paths.to_vec();
        original.message = message.into();
        original.author = self.commit_identity(selected_identity).await?;
        original.committer = original.author.clone();
        Ok(MergeFinalization {
            original,
            source: merge.original.source.clone(),
        })
    }
    /// Stages only the finalization's original explicit paths after its own journal is durable.
    /// The original materialized index is permitted only for this exact continuation.
    pub async fn stage_merge_finalization(
        &self,
        finalization: &MergeFinalization,
    ) -> Result<StagedMerge, MergeError> {
        if !object_id(finalization.source.as_str()) {
            return Err(MergeError::Unavailable);
        }
        self.check_commit_original(
            &finalization.original,
            &finalization.original.original_index,
        )
        .await?;
        let mut args = vec!["add", "-A", "--"];
        args.extend(finalization.original.paths.iter().map(String::as_str));
        let staged = self
            .commit_git(&args)
            .await
            .map_err(|_| MergeError::Uncertain)?;
        if !staged.status.success() {
            return Err(MergeError::Uncertain);
        }
        let index = self
            .commit_index()
            .await
            .map_err(|_| MergeError::Uncertain)?;
        self.check_commit_original(&finalization.original, &index)
            .await
            .map_err(|_| MergeError::Uncertain)?;
        Ok(StagedMerge {
            staged: StagedCommit {
                original: finalization.original.clone(),
                tree: self.git_hash(&["write-tree"]).await?,
                index,
            },
            source: finalization.source.clone(),
        })
    }
    /// Creates only the captured two-parent commit and CAS-updates the original assignment ref.
    /// The runtime must persist the staged tree and recheck actual combined validation first.
    pub async fn commit_frozen_merge(
        &self,
        merge: &StagedMerge,
    ) -> Result<MergeCommit, MergeError> {
        let staged = &merge.staged;
        if !object_id(merge.source.as_str()) {
            return Err(MergeError::Unavailable);
        }
        self.check_commit_original(&staged.original, &staged.index)
            .await?;
        if self.git_hash(&["write-tree"]).await? != staged.tree {
            return Err(CommitError::Changed.into());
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
            "-p",
            merge.source.as_str(),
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
        let created = output(command).await.map_err(|_| MergeError::Uncertain)?;
        if !created.status.success() {
            return Err(MergeError::Uncertain);
        }
        let commit = parse_object(created.stdout.trim_ascii())?;
        self.check_commit_original(&staged.original, &staged.index)
            .await
            .map_err(|_| MergeError::Uncertain)?;
        let updated = self
            .commit_git(&[
                "update-ref",
                &staged.original.reference,
                commit.as_str(),
                staged.original.parent.as_str(),
            ])
            .await
            .map_err(|_| MergeError::Uncertain)?;
        if !updated.status.success() {
            return Err(MergeError::Uncertain);
        }
        self.observe_frozen_merge(merge)
            .await
            .map_err(|_| MergeError::Uncertain)
    }
    /// Observes exact original finalization bytes and unchanged reviewed source/index/ref only.
    pub async fn observe_frozen_merge(
        &self,
        merge: &StagedMerge,
    ) -> Result<MergeCommit, MergeError> {
        let staged = &merge.staged;
        if self.root() != staged.original.root
            || self.commit_reference().await? != staged.original.reference
            || self.commit_index().await? != staged.index
            || self
                .source_digest()
                .await
                .map_err(|_| MergeError::Unavailable)?
                != staged.original.source_digest
        {
            return Err(CommitError::Changed.into());
        }
        let commit = self.git_hash(&["rev-parse", "HEAD"]).await?;
        let actual = self
            .commit_git(&["cat-file", "commit", commit.as_str()])
            .await?;
        let expected = expected_merge_body(merge);
        if !actual.status.success() || actual.stdout != expected.as_bytes() {
            return Err(CommitError::Changed.into());
        }
        Ok(MergeCommit {
            commit,
            destination: staged.original.parent.clone(),
            source: merge.source.clone(),
            tree: staged.tree.clone(),
            source_digest: staged.original.source_digest.clone(),
        })
    }
    /// Verifies immutable original two-parent commit bytes for later ordered-step provenance.
    /// This never claims a current source digest, current review, live old claim or delivery grant.
    pub async fn verify_merge_commit_object(
        &self,
        original: &MergeFinalization,
        staged: &StagedMerge,
        expected: &MergeCommit,
    ) -> Result<(), MergeError> {
        if original.original != staged.staged.original
            || original.source != staged.source
            || expected.destination != staged.staged.original.parent
            || expected.source != staged.source
            || expected.tree != staged.staged.tree
            || expected.source_digest != staged.staged.original.source_digest
            || !object_id(expected.commit.as_str())
        {
            return Err(CommitError::Changed.into());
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
            return Err(CommitError::Changed.into());
        }
        let actual = self
            .commit_git(&["cat-file", "commit", object.as_str()])
            .await?;
        if !actual.status.success() || actual.stdout != expected_merge_body(staged).as_bytes() {
            return Err(CommitError::Changed.into());
        }
        Ok(())
    }
    /// Confirms the exact original merge object remains an ancestor of the delivered HEAD.
    /// This reads raw objects only; replacement refs never establish integration history.
    pub async fn verify_merge_in_history(
        &self,
        original: &MergeFinalization,
        staged: &StagedMerge,
        expected: &MergeCommit,
    ) -> Result<(), MergeError> {
        self.verify_merge_commit_object(original, staged, expected)
            .await?;
        let result = self
            .commit_git(&[
                "merge-base",
                "--is-ancestor",
                expected.commit.as_str(),
                "HEAD",
            ])
            .await?;
        if !result.status.success() {
            return Err(CommitError::Changed.into());
        }
        Ok(())
    }
    async fn merge_changed_paths(
        &self,
        before: &ActorId,
        after: &ActorId,
    ) -> Result<Vec<String>, MergeError> {
        if !object_id(before.as_str()) || !object_id(after.as_str()) {
            return Err(MergeError::Unavailable);
        }
        let changed = self
            .commit_git(&[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                "-z",
                "--ignore-submodules=none",
                "--no-ext-diff",
                "--no-textconv",
                before.as_str(),
                after.as_str(),
                "--",
            ])
            .await?;
        if !changed.status.success() {
            return Err(MergeError::Unavailable);
        }
        paths(
            changed
                .stdout
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty()),
        )
    }
    async fn require_merge_original(&self, original: &MergePreparation) -> Result<(), MergeError> {
        if !object_id(original.source.as_str()) {
            return Err(MergeError::Unavailable);
        }
        self.require_builtin_merge().await?;
        self.check_commit_original(&original.original, &original.original.original_index)
            .await?;
        Ok(())
    }
    async fn require_builtin_merge(&self) -> Result<(), MergeError> {
        let configured = self
            .commit_git(&[
                "config",
                "--name-only",
                "--get-regexp",
                EXTERNAL_MERGE_DRIVER,
            ])
            .await?;
        if configured.status.code() != Some(1) {
            return Err(MergeError::Unavailable);
        }
        Ok(())
    }
}
fn expected_merge_body(merge: &StagedMerge) -> String {
    let staged = &merge.staged;
    expected_commit_body(staged).replacen(
        &format!("parent {}\n", staged.original.parent.as_str()),
        &format!(
            "parent {}\nparent {}\n",
            staged.original.parent.as_str(),
            merge.source.as_str()
        ),
        1,
    )
}

fn object_id(value: &str) -> bool {
    GIT_OBJECT_LENGTHS.contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
fn parse_object(bytes: &[u8]) -> Result<ActorId, MergeError> {
    let value = std::str::from_utf8(bytes).map_err(|_| MergeError::Unavailable)?;
    if !object_id(value) {
        return Err(MergeError::Unavailable);
    }
    ActorId::new(value).map_err(|_| MergeError::Unavailable)
}
fn paths<'a>(values: impl Iterator<Item = &'a [u8]>) -> Result<Vec<String>, MergeError> {
    let mut paths = std::collections::BTreeSet::new();
    for value in values {
        let path = std::str::from_utf8(value).map_err(|_| MergeError::Unavailable)?;
        if !crate::files::ordinary_path(path) || !paths.insert(path.to_owned()) {
            return Err(MergeError::Unavailable);
        }
    }
    Ok(paths.into_iter().collect())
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
    use crate::{factory::WorkerPathsData, lifecycle::configured_command};
    use ironloom_core::{AssignmentId, ProjectId, WorkerId};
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
    async fn oid(root: &std::path::Path) -> ActorId {
        parse_object(git(root, &["rev-parse", "HEAD"]).await.trim_ascii()).unwrap()
    }
    async fn fixture(conflict: bool) -> (tempfile::TempDir, Workspace, ActorId, WorkerPaths) {
        let temporary = tempfile::tempdir().unwrap();
        let repository = temporary.path().join("project/repository");
        tokio::fs::create_dir_all(&repository).await.unwrap();
        git(&repository, &["init", "-b", "main"]).await;
        git(&repository, &["config", "user.name", "Fixture Implementor"]).await;
        git(
            &repository,
            &["config", "user.email", "fixture@example.invalid"],
        )
        .await;
        tokio::fs::write(repository.join("shared.txt"), "original shared content\n")
            .await
            .unwrap();
        tokio::fs::write(
            repository.join("unrelated.txt"),
            "original unrelated content\n",
        )
        .await
        .unwrap();
        tokio::fs::write(repository.join(".gitignore"), "private.bin\n")
            .await
            .unwrap();
        git(
            &repository,
            &["add", "--", "shared.txt", "unrelated.txt", ".gitignore"],
        )
        .await;
        git(&repository, &["commit", "-m", "original"]).await;
        let project = ProjectId::new("project").unwrap();
        let base = oid(&repository).await;
        let source = Workspace::open(
            temporary.path(),
            &project,
            &AssignmentId::new("source").unwrap(),
            &base,
        )
        .await
        .unwrap();
        let destination = Workspace::open(
            temporary.path(),
            &project,
            &AssignmentId::new("destination").unwrap(),
            &base,
        )
        .await
        .unwrap();
        let path = if conflict { "shared.txt" } else { "source.txt" };
        tokio::fs::write(source.root().join(path), "approved source change\n")
            .await
            .unwrap();
        git(source.root(), &["add", "--", path]).await;
        git(source.root(), &["commit", "-m", "source change"]).await;
        let source = oid(source.root()).await;
        let destination_path = if conflict {
            "shared.txt"
        } else {
            "destination.txt"
        };
        tokio::fs::write(
            destination.root().join(destination_path),
            "original destination change\n",
        )
        .await
        .unwrap();
        git(destination.root(), &["add", "--", destination_path]).await;
        git(destination.root(), &["commit", "-m", "destination change"]).await;
        let scope = WorkerPaths::new(WorkerPathsData {
            assignment_id: AssignmentId::new("destination").unwrap(),
            worker_id: WorkerId::new("implementor").unwrap(),
            write_files: vec![path.into()],
            write_directories: vec![],
            artifact_area: "worker-output".into(),
        })
        .unwrap();
        (temporary, destination, source, scope)
    }
    #[tokio::test]
    async fn clean_merge_preserves_unrelated_dirty_source_and_records_exact_two_parent_commit() {
        let (_temporary, workspace, source, scope) = fixture(false).await;
        tokio::fs::write(
            workspace.root().join("unrelated.txt"),
            "retained dirty unrelated content\n",
        )
        .await
        .unwrap();
        tokio::fs::write(
            workspace.root().join("private.bin"),
            "ignored local source\n",
        )
        .await
        .unwrap();
        let parent = oid(workspace.root()).await;
        let digest = workspace.source_digest().await.unwrap();
        let original = workspace
            .inspect_merge(
                &fixture_identity(),
                &source,
                &parent,
                &digest,
                &scope,
                "Merge exact approved source",
            )
            .await
            .unwrap();
        let computed = workspace.compute_merge(&original).await.unwrap();
        assert!(computed.conflicts().is_empty());
        assert_eq!(computed.paths(), &["source.txt"]);
        assert_eq!(
            workspace.source_digest().await.unwrap(),
            digest,
            "computation must not edit source"
        );
        let materialized = workspace.materialize_merge(&computed).await.unwrap();
        assert_eq!(
            oid(workspace.root()).await,
            parent,
            "materialization alone is not integration completion"
        );
        assert_eq!(
            tokio::fs::read(workspace.root().join("unrelated.txt"))
                .await
                .unwrap(),
            b"retained dirty unrelated content\n"
        );
        let reviewed = workspace.source_digest().await.unwrap();
        let finalization = workspace
            .inspect_merge_finalization(
                &fixture_identity(),
                &materialized,
                &reviewed,
                &["source.txt".into()],
                "Merge exact approved source",
            )
            .await
            .unwrap();
        let staged = workspace
            .stage_merge_finalization(&finalization)
            .await
            .unwrap();
        let committed = workspace.commit_frozen_merge(&staged).await.unwrap();
        assert_eq!(committed.destination(), &parent);
        assert_eq!(committed.source(), &source);
        assert_eq!(committed.source_digest(), &reviewed);
        assert_eq!(
            git(workspace.root(), &["show", "-s", "--format=%P", "HEAD"]).await,
            format!("{} {}\n", parent.as_str(), source.as_str()).as_bytes()
        );
        assert_eq!(
            git(workspace.root(), &["show", "HEAD:unrelated.txt"]).await,
            b"original unrelated content\n"
        );
        assert_eq!(workspace.source_digest().await.unwrap(), reviewed);
        assert_eq!(
            workspace.observe_frozen_merge(&staged).await.unwrap(),
            committed
        );
        assert_eq!(oid(workspace.root()).await, *committed.commit());
        tokio::fs::write(
            workspace.root().join("unrelated.txt"),
            "later uncommitted work",
        )
        .await
        .unwrap();
        assert!(workspace.observe_frozen_merge(&staged).await.is_err());
        workspace
            .verify_merge_commit_object(&finalization, &staged, &committed)
            .await
            .unwrap();
        workspace
            .verify_merge_in_history(&finalization, &staged, &committed)
            .await
            .unwrap();
        git(workspace.root(), &["reset", "--soft", parent.as_str()]).await;
        assert!(
            workspace
                .verify_merge_in_history(&finalization, &staged, &committed)
                .await
                .is_err(),
            "an existing object removed from HEAD history is not delivered integration"
        );
        let mut wrong = committed.clone();
        wrong.source = parent;
        assert!(
            workspace
                .verify_merge_commit_object(&finalization, &staged, &wrong)
                .await
                .is_err()
        );
        assert_eq!(
            tokio::fs::read(workspace.root().join("unrelated.txt"))
                .await
                .unwrap(),
            b"later uncommitted work"
        );
    }
    #[tokio::test]
    async fn decoded_computed_tree_cannot_erase_affected_path_scope() {
        let (_temporary, workspace, source, scope) = fixture(false).await;
        let parent = oid(workspace.root()).await;
        let digest = workspace.source_digest().await.unwrap();
        let original = workspace
            .inspect_merge(
                &fixture_identity(),
                &source,
                &parent,
                &digest,
                &scope,
                "Merge exact scope",
            )
            .await
            .unwrap();
        let computed = workspace.compute_merge(&original).await.unwrap();
        assert!(!computed.paths.is_empty());
        let index = workspace.commit_index().await.unwrap();
        let mut malformed = computed.clone();
        malformed.paths.clear();
        assert_eq!(
            workspace.materialize_merge(&malformed).await.unwrap_err(),
            MergeError::Scope
        );
        assert_eq!(oid(workspace.root()).await, parent);
        assert_eq!(workspace.source_digest().await.unwrap(), digest);
        assert_eq!(workspace.commit_index().await.unwrap(), index);
        assert!(!workspace.root().join("source.txt").exists());
    }

    #[tokio::test]
    async fn native_conflict_requires_explicit_scoped_repair_before_reviewed_finalization() {
        let (_temporary, workspace, source, scope) = fixture(true).await;
        let parent = oid(workspace.root()).await;
        let digest = workspace.source_digest().await.unwrap();
        let original = workspace
            .inspect_merge(
                &fixture_identity(),
                &source,
                &parent,
                &digest,
                &scope,
                "Merge repaired source",
            )
            .await
            .unwrap();
        let computed = workspace.compute_merge(&original).await.unwrap();
        assert_eq!(computed.conflicts(), &["shared.txt"]);
        let materialized = workspace.materialize_merge(&computed).await.unwrap();
        assert_eq!(materialized.conflicts(), &["shared.txt"]);
        assert_eq!(oid(workspace.root()).await, parent);
        // This is the fixture implementor's explicit repair. Production eligibility is determined
        // by a genuine scoped decision and fresh configured gates/review, never marker heuristics.
        tokio::fs::write(
            workspace.root().join("shared.txt"),
            "explicit implementor resolution\n",
        )
        .await
        .unwrap();
        let repaired = workspace.source_digest().await.unwrap();
        assert_ne!(&repaired, materialized.source_digest());
        let finalization = workspace
            .inspect_merge_finalization(
                &fixture_identity(),
                &materialized,
                &repaired,
                &["shared.txt".into()],
                "Merge repaired source",
            )
            .await
            .unwrap();
        let staged = workspace
            .stage_merge_finalization(&finalization)
            .await
            .unwrap();
        let committed = workspace.commit_frozen_merge(&staged).await.unwrap();
        assert_eq!(
            git(workspace.root(), &["show", "HEAD:shared.txt"]).await,
            b"explicit implementor resolution\n"
        );
        assert_eq!(workspace.source_digest().await.unwrap(), repaired);
        assert_eq!(
            workspace.observe_frozen_merge(&staged).await.unwrap(),
            committed
        );
    }
    #[tokio::test]
    async fn retained_staged_dirty_and_untracked_overlap_are_never_discarded() {
        for untracked in [false, true] {
            let (_temporary, workspace, source, scope) = fixture(false).await;
            let parent = oid(workspace.root()).await;
            let digest = workspace.source_digest().await.unwrap();
            let original = workspace
                .inspect_merge(
                    &fixture_identity(),
                    &source,
                    &parent,
                    &digest,
                    &scope,
                    "Preserve source",
                )
                .await
                .unwrap();
            let computed = workspace.compute_merge(&original).await.unwrap();
            tokio::fs::write(
                workspace.root().join(if untracked {
                    "source.txt"
                } else {
                    "unrelated.txt"
                }),
                "must be retained\n",
            )
            .await
            .unwrap();
            if !untracked {
                git(workspace.root(), &["add", "--", "unrelated.txt"]).await;
            }
            let index = git(workspace.root(), &["ls-files", "--stage", "-z"]).await;
            let changed = workspace.source_digest().await.unwrap();
            assert!(workspace.materialize_merge(&computed).await.is_err());
            assert_eq!(
                git(workspace.root(), &["ls-files", "--stage", "-z"]).await,
                index
            );
            assert_eq!(workspace.source_digest().await.unwrap(), changed);
            assert_eq!(oid(workspace.root()).await, parent);
        }
    }
    #[tokio::test]
    async fn flagged_dirty_tracked_source_is_never_silently_replaced() {
        let (_temporary, workspace, source, scope) = fixture(true).await;
        tokio::fs::write(
            workspace.root().join("shared.txt"),
            "retained dirty flagged source\n",
        )
        .await
        .unwrap();
        git(
            workspace.root(),
            &["update-index", "--assume-unchanged", "--", "shared.txt"],
        )
        .await;
        let parent = oid(workspace.root()).await;
        let digest = workspace.source_digest().await.unwrap();
        let original = workspace
            .inspect_merge(
                &fixture_identity(),
                &source,
                &parent,
                &digest,
                &scope,
                "Preserve flagged dirty source",
            )
            .await
            .unwrap();
        let computed = workspace.compute_merge(&original).await.unwrap();
        assert!(workspace.materialize_merge(&computed).await.is_err());
        assert_eq!(
            tokio::fs::read(workspace.root().join("shared.txt"))
                .await
                .unwrap(),
            b"retained dirty flagged source\n"
        );
        assert_eq!(workspace.source_digest().await.unwrap(), digest);
        assert_eq!(oid(workspace.root()).await, parent);
    }

    #[tokio::test]
    async fn external_merge_driver_configuration_is_rejected_without_execution() {
        let (temporary, workspace, source, scope) = fixture(false).await;
        let marker = temporary.path().join("external-driver-must-not-run");
        git(
            workspace.root(),
            &[
                "config",
                "merge.fixture.driver",
                &format!("touch '{}'", marker.display()),
            ],
        )
        .await;
        let parent = oid(workspace.root()).await;
        let digest = workspace.source_digest().await.unwrap();
        let index = git(workspace.root(), &["ls-files", "--stage", "-z"]).await;
        assert_eq!(
            workspace
                .inspect_merge(
                    &fixture_identity(),
                    &source,
                    &parent,
                    &digest,
                    &scope,
                    "Must not invoke external code"
                )
                .await
                .unwrap_err(),
            MergeError::Unavailable
        );
        assert!(!marker.exists());
        assert_eq!(
            git(workspace.root(), &["ls-files", "--stage", "-z"]).await,
            index
        );
        assert_eq!(workspace.source_digest().await.unwrap(), digest);
        assert_eq!(oid(workspace.root()).await, parent);
    }
}
