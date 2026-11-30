//! Assignment Git worktree lifecycle. Runtime holds the project mutation fence during every call.
use ironloom_core::{ActorId, AssignmentId, BranchName, ProjectId};
use std::path::{Path, PathBuf};
use tokio::process::Command;

const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const GIT_BINARY: &str = "/usr/bin/git";
const FILTER_KEYS: &str = "^filter\\.";

/// Redacted workspace failure; missing or uncertain work is retained, never reset or recreated.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("assignment workspace unavailable or inconsistent")]
pub struct WorkspaceError;

/// One existing assignment worktree, resolved from trusted roots and service-owned identities.
pub struct Workspace {
    root: PathBuf,
    branch: BranchName,
}
impl Workspace {
    /// Resolves an existing project repository and creates or attaches its exact assignment worktree.
    /// The caller must hold the installation's project Git mutation lock and current node fence.
    /// An existing branch with a missing worktree is unavailable; this never discards retained work.
    pub async fn open(
        projects_root: &Path,
        project: &ProjectId,
        assignment: &AssignmentId,
        base_revision: &ActorId,
    ) -> Result<Self, WorkspaceError> {
        Self::resolve(projects_root, project, assignment, base_revision, true).await
    }
    /// Reattaches only existing verified work. Recovery never recreates a missing directory or branch.
    pub async fn attach(
        projects_root: &Path,
        project: &ProjectId,
        assignment: &AssignmentId,
        base_revision: &ActorId,
    ) -> Result<Self, WorkspaceError> {
        Self::resolve(projects_root, project, assignment, base_revision, false).await
    }
    async fn resolve(
        projects_root: &Path,
        project: &ProjectId,
        assignment: &AssignmentId,
        base_revision: &ActorId,
        create: bool,
    ) -> Result<Self, WorkspaceError> {
        let base_revision = base_revision.as_str();
        if !projects_root.is_absolute()
            || !component(project.as_str())
            || !component(assignment.as_str())
            || !matches!(base_revision.len(), 40 | 64)
            || !base_revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(WorkspaceError);
        }
        let project_root = projects_root.join(project.as_str());
        let repository = project_root.join("repository");
        for directory in [
            projects_root,
            &project_root,
            &repository,
            &repository.join(".git"),
        ] {
            ordinary_directory(directory).await?;
        }
        let branch = BranchName::new(format!("assignment/{}", assignment.as_str()))
            .map_err(|_| WorkspaceError)?;
        let directory = project_root.join("worktrees");
        match tokio::fs::symlink_metadata(&directory).await {
            Ok(_) => ordinary_directory(&directory).await?,
            Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {
                tokio::fs::create_dir(&directory)
                    .await
                    .map_err(|_| WorkspaceError)?;
            }
            Err(_) => return Err(WorkspaceError),
        }
        let root = directory.join(assignment.as_str());
        match tokio::fs::symlink_metadata(&root).await {
            Ok(_) => ordinary_directory(&root).await?,
            Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {
                // Only an absent branch may be created. Never reset or reuse another worktree's branch.
                let reference = format!("refs/heads/{}", branch.as_str());
                let status = git(
                    &repository,
                    &["show-ref", "--verify", "--quiet", &reference],
                )
                .await?;
                if status.status.code() != Some(1) {
                    return Err(WorkspaceError);
                }
                let entries = success(
                    git(
                        &repository,
                        &["ls-tree", "-r", "--name-only", "-z", base_revision],
                    )
                    .await?,
                )?;
                for entry in entries
                    .split(|byte| *byte == 0)
                    .filter(|entry| !entry.is_empty())
                {
                    if !crate::files::ordinary_path(
                        std::str::from_utf8(entry).map_err(|_| WorkspaceError)?,
                    ) {
                        return Err(WorkspaceError);
                    }
                }
                let target = root.to_str().ok_or(WorkspaceError)?;
                success(
                    git(
                        &repository,
                        &[
                            "worktree",
                            "add",
                            "-b",
                            branch.as_str(),
                            target,
                            base_revision,
                        ],
                    )
                    .await?,
                )?;
            }
            Err(_) => return Err(WorkspaceError),
        }
        ordinary_directory(&root).await?;
        let common = success(
            git(
                &root,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .await?,
        )?;
        let common = PathBuf::from(
            String::from_utf8(common)
                .map_err(|_| WorkspaceError)?
                .trim(),
        );
        if tokio::fs::canonicalize(common)
            .await
            .map_err(|_| WorkspaceError)?
            != tokio::fs::canonicalize(repository.join(".git"))
                .await
                .map_err(|_| WorkspaceError)?
        {
            return Err(WorkspaceError);
        }
        let git_dir = success(git(&root, &["rev-parse", "--absolute-git-dir"]).await?)?;
        let git_dir = PathBuf::from(
            String::from_utf8(git_dir)
                .map_err(|_| WorkspaceError)?
                .trim(),
        );
        let git_dir = tokio::fs::canonicalize(git_dir)
            .await
            .map_err(|_| WorkspaceError)?;
        let registered = tokio::fs::canonicalize(repository.join(".git/worktrees"))
            .await
            .map_err(|_| WorkspaceError)?;
        if git_dir.parent() != Some(registered.as_path()) {
            return Err(WorkspaceError);
        }
        // Git's initializing/retention lock must never be cleared or treated as a completed checkout.
        match tokio::fs::symlink_metadata(git_dir.join("locked")).await {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(WorkspaceError),
        }
        let pointer = root.join(".git");
        let metadata = tokio::fs::symlink_metadata(&pointer)
            .await
            .map_err(|_| WorkspaceError)?;
        if !metadata.is_file() || metadata.is_symlink() {
            return Err(WorkspaceError);
        }
        let backlink = tokio::fs::read_to_string(git_dir.join("gitdir"))
            .await
            .map_err(|_| WorkspaceError)?;
        let backlink = PathBuf::from(backlink.trim());
        let backlink = if backlink.is_absolute() {
            backlink
        } else {
            git_dir.join(backlink)
        };
        if tokio::fs::canonicalize(backlink)
            .await
            .map_err(|_| WorkspaceError)?
            != tokio::fs::canonicalize(&pointer)
                .await
                .map_err(|_| WorkspaceError)?
        {
            return Err(WorkspaceError);
        }
        let current = success(git(&root, &["symbolic-ref", "--short", "HEAD"]).await?)?;
        if String::from_utf8(current)
            .map_err(|_| WorkspaceError)?
            .trim()
            != branch.as_str()
        {
            return Err(WorkspaceError);
        }
        success(
            git(
                &root,
                &["merge-base", "--is-ancestor", base_revision, "HEAD"],
            )
            .await?,
        )?;
        Ok(Self { root, branch })
    }
    /// Reads the exact current project commit while the caller holds its Git mutation lock.
    /// Missing project storage is unavailable; this never initializes a replacement repository.
    pub async fn repository_revision(
        projects_root: &Path,
        project: &ProjectId,
    ) -> Result<ActorId, WorkspaceError> {
        if !projects_root.is_absolute() || !component(project.as_str()) {
            return Err(WorkspaceError);
        }
        let project_root = projects_root.join(project.as_str());
        let repository = project_root.join("repository");
        for directory in [
            projects_root,
            &project_root,
            &repository,
            &repository.join(".git"),
        ] {
            ordinary_directory(directory).await?;
        }
        let revision =
            success(git(&repository, &["rev-parse", "--verify", "HEAD^{commit}"]).await?)?;
        let revision = String::from_utf8(revision).map_err(|_| WorkspaceError)?;
        let revision = revision.trim();
        if !matches!(revision.len(), 40 | 64)
            || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(WorkspaceError);
        }
        ActorId::new(revision).map_err(|_| WorkspaceError)
    }
    /// Hashes exact source paths, file bytes, executable bits and contained symbolic links.
    /// Includes dirty, untracked and ignored files; only the validated root Git pointer is omitted.
    /// The caller must first freeze/drain source mutations and keep that ownership until validation
    /// and coordinated commit finish. Revalidate before consuming a result: this detects observed
    /// drift, but does not turn an externally writable directory into a read-only snapshot.
    /// Escaping/cyclic links, metadata paths, hard-link aliases and nonregular entries fail closed.
    pub async fn source_digest(&self) -> Result<ActorId, WorkspaceError> {
        #[cfg(unix)]
        {
            let root = self.root.clone();
            tokio::task::spawn_blocking(move || crate::content::digest(&root, || {}))
                .await
                .map_err(|_| WorkspaceError)?
        }
        #[cfg(not(unix))]
        {
            Err(WorkspaceError)
        }
    }
    /// Registers native source notifications before the caller validates or admits frozen work.
    /// This supplements, and never replaces, admission/result digest and authority checks.
    /// The absolute deadline bounds the owned native waiter, including caller loss.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub async fn observe_source(
        &self,
        deadline: std::time::Instant,
    ) -> Result<crate::observation::SourceObservation, WorkspaceError> {
        crate::observation::SourceObservation::register(self.root.clone(), deadline).await
    }
    /// The existing shared assignment worktree; every role uses this same directory.
    pub fn root(&self) -> &Path {
        &self.root
    }
    /// Service-assigned branch, never supplied by a worker tool argument.
    pub fn branch(&self) -> &BranchName {
        &self.branch
    }
}
fn component(value: &str) -> bool {
    crate::files::ordinary_path(value) && !value.contains('/')
}
async fn ordinary_directory(path: &Path) -> Result<(), WorkspaceError> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| WorkspaceError)?;
    if metadata.is_dir() && !metadata.is_symlink() {
        Ok(())
    } else {
        Err(WorkspaceError)
    }
}
fn command(root: &Path) -> Command {
    let mut command = Command::new(GIT_BINARY);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "--no-optional-locks",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
            "-C",
        ])
        .arg(root)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    command
}
pub(super) async fn output(mut command: Command) -> Result<std::process::Output, WorkspaceError> {
    tokio::time::timeout(GIT_TIMEOUT, command.output())
        .await
        .map_err(|_| WorkspaceError)?
        .map_err(|_| WorkspaceError)
}
async fn git(root: &Path, arguments: &[&str]) -> Result<std::process::Output, WorkspaceError> {
    let mut command = configured_command(root).await?;
    command.args(arguments);
    output(command).await
}
/// Builds the same hardened Git command for fixed operations, without permitting arbitrary execution.
pub(super) async fn configured_command(root: &Path) -> Result<Command, WorkspaceError> {
    // Checkout must never run a repository-configured filter outside the controlled tool gateway.
    let mut query = command(root);
    query.args([
        "config",
        "--null",
        "--name-only",
        "--get-regexp",
        FILTER_KEYS,
    ]);
    let names = output(query).await?;
    if !names.status.success() && names.status.code() != Some(1) {
        return Err(WorkspaceError);
    }
    let mut command = command(root);
    for key in names
        .stdout
        .split(|byte| *byte == 0)
        .filter(|key| !key.is_empty())
    {
        let key = std::str::from_utf8(key).map_err(|_| WorkspaceError)?;
        if !key.starts_with("filter.") {
            return Err(WorkspaceError);
        }
        let value = if key.ends_with(".required") {
            "false"
        } else {
            ""
        };
        command.arg("-c").arg(format!("{key}={value}"));
    }
    Ok(command)
}

fn success(output: std::process::Output) -> Result<Vec<u8>, WorkspaceError> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(WorkspaceError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn run(root: &Path, args: &[&str]) -> Vec<u8> {
        success(git(root, args).await.unwrap()).unwrap()
    }
    #[tokio::test]
    async fn roles_reattach_one_worktree_and_missing_or_conflicting_work_is_preserved() {
        let temporary = tempfile::tempdir().unwrap();
        let project = ProjectId::new("project").unwrap();
        let assignment = AssignmentId::new("assignment").unwrap();
        let repository = temporary.path().join("project/repository");
        tokio::fs::create_dir_all(&repository).await.unwrap();
        run(&repository, &["init", "-b", "main"]).await;
        run(
            &repository,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )
        .await;
        let base = String::from_utf8(run(&repository, &["rev-parse", "HEAD"]).await).unwrap();
        assert_eq!(
            Workspace::repository_revision(temporary.path(), &project)
                .await
                .unwrap()
                .as_str(),
            base.trim()
        );
        let first = Workspace::open(
            temporary.path(),
            &project,
            &assignment,
            &ActorId::new(base.trim()).unwrap(),
        )
        .await
        .unwrap();
        tokio::fs::write(first.root().join("retained.txt"), b"uncommitted work")
            .await
            .unwrap();
        let registered_root = temporary.path().join("registered-original");
        run(
            &repository,
            &[
                "worktree",
                "move",
                first.root().to_str().unwrap(),
                registered_root.to_str().unwrap(),
            ],
        )
        .await;
        tokio::fs::create_dir(first.root()).await.unwrap();
        tokio::fs::copy(registered_root.join(".git"), first.root().join(".git"))
            .await
            .unwrap();
        assert!(
            Workspace::attach(
                temporary.path(),
                &project,
                &assignment,
                &ActorId::new(base.trim()).unwrap()
            )
            .await
            .is_err(),
            "an unregistered copied pointer must not share the original index"
        );
        assert_eq!(
            tokio::fs::read(registered_root.join("retained.txt"))
                .await
                .unwrap(),
            b"uncommitted work"
        );
        tokio::fs::remove_file(first.root().join(".git"))
            .await
            .unwrap();
        tokio::fs::remove_dir(first.root()).await.unwrap();
        run(
            &repository,
            &[
                "worktree",
                "move",
                registered_root.to_str().unwrap(),
                first.root().to_str().unwrap(),
            ],
        )
        .await;
        run(
            &repository,
            &[
                "worktree",
                "lock",
                "--reason",
                "initializing",
                first.root().to_str().unwrap(),
            ],
        )
        .await;
        assert!(
            Workspace::attach(
                temporary.path(),
                &project,
                &assignment,
                &ActorId::new(base.trim()).unwrap()
            )
            .await
            .is_err(),
            "an initializing/uncertain checkout stays unavailable"
        );
        run(
            &repository,
            &["worktree", "unlock", first.root().to_str().unwrap()],
        )
        .await;
        let second = Workspace::open(
            temporary.path(),
            &project,
            &assignment,
            &ActorId::new(base.trim()).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(first.root(), second.root());
        assert_eq!(second.branch().as_str(), "assignment/assignment");
        assert_eq!(
            tokio::fs::read(second.root().join("retained.txt"))
                .await
                .unwrap(),
            b"uncommitted work"
        );
        run(first.root(), &["checkout", "--detach"]).await;
        assert!(
            Workspace::open(
                temporary.path(),
                &project,
                &assignment,
                &ActorId::new(base.trim()).unwrap()
            )
            .await
            .is_err()
        );
        assert!(first.root().join("retained.txt").is_file());
        let moved = temporary.path().join("retained-worktree");
        tokio::fs::rename(first.root(), &moved).await.unwrap();
        assert!(
            Workspace::open(
                temporary.path(),
                &project,
                &assignment,
                &ActorId::new(base.trim()).unwrap()
            )
            .await
            .is_err()
        );
        assert!(!first.root().exists());
        assert!(moved.join("retained.txt").is_file());
    }
    #[tokio::test]
    async fn configured_checkout_filters_cannot_execute_outside_the_gateway() {
        let temporary = tempfile::tempdir().unwrap();
        let project = ProjectId::new("project").unwrap();
        let assignment = AssignmentId::new("filtered").unwrap();
        let repository = temporary.path().join("project/repository");
        tokio::fs::create_dir_all(&repository).await.unwrap();
        run(&repository, &["init", "-b", "main"]).await;
        let marker = temporary.path().join("filter-ran");
        let filter = format!("touch {}", marker.display());
        run(&repository, &["config", "filter.fixture.smudge", &filter]).await;
        run(&repository, &["config", "filter.fixture.process", &filter]).await;
        run(&repository, &["config", "filter.fixture.required", "true"]).await;
        tokio::fs::write(
            repository.join(".gitattributes"),
            b"model.txt filter=fixture\n",
        )
        .await
        .unwrap();
        tokio::fs::write(repository.join("model.txt"), b"plain content\n")
            .await
            .unwrap();
        run(&repository, &["add", ".gitattributes", "model.txt"]).await;
        run(
            &repository,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "fixture",
            ],
        )
        .await;
        let revision = Workspace::repository_revision(temporary.path(), &project)
            .await
            .unwrap();
        assert!(
            Workspace::attach(temporary.path(), &project, &assignment, &revision)
                .await
                .is_err()
        );
        assert!(!temporary.path().join("project/worktrees").exists());
        let workspace = Workspace::open(temporary.path(), &project, &assignment, &revision)
            .await
            .unwrap();
        assert!(
            !marker.exists(),
            "repository filters must never run as trusted service commands"
        );
        assert_eq!(
            tokio::fs::read(workspace.root().join("model.txt"))
                .await
                .unwrap(),
            b"plain content\n"
        );
    }
    #[tokio::test]
    async fn tracked_service_metadata_is_rejected_without_materializing_it() {
        let temporary = tempfile::tempdir().unwrap();
        let project = ProjectId::new("project").unwrap();
        let assignment = AssignmentId::new("reserved").unwrap();
        let repository = temporary.path().join("project/repository");
        tokio::fs::create_dir_all(&repository).await.unwrap();
        run(&repository, &["init", "-b", "main"]).await;
        tokio::fs::write(repository.join("ordinary.txt"), b"fixture")
            .await
            .unwrap();
        run(&repository, &["add", "ordinary.txt"]).await;
        let hash =
            String::from_utf8(run(&repository, &["hash-object", "ordinary.txt"]).await).unwrap();
        // Index-only fixture: no crate accesses an actual .ironloom directory.
        let cache = format!("100644,{},.ironloom/private", hash.trim());
        run(
            &repository,
            &["update-index", "--add", "--cacheinfo", &cache],
        )
        .await;
        run(
            &repository,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "reserved fixture",
            ],
        )
        .await;
        let revision = Workspace::repository_revision(temporary.path(), &project)
            .await
            .unwrap();
        assert!(
            Workspace::open(temporary.path(), &project, &assignment, &revision)
                .await
                .is_err()
        );
        assert!(!temporary.path().join("project/worktrees/reserved").exists());
    }
    #[tokio::test]
    async fn missing_projects_unpinned_revisions_and_symlink_targets_never_create_replacements() {
        let temporary = tempfile::tempdir().unwrap();
        let project = ProjectId::new("project").unwrap();
        let assignment = AssignmentId::new("assignment").unwrap();
        for revision in ["main", "../escape", &"a".repeat(40)] {
            assert!(
                Workspace::open(
                    temporary.path(),
                    &project,
                    &assignment,
                    &ActorId::new(revision).unwrap()
                )
                .await
                .is_err()
            );
        }
        assert!(!temporary.path().join("project").exists());
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), temporary.path().join("project")).unwrap();
            assert!(
                Workspace::open(
                    temporary.path(),
                    &project,
                    &assignment,
                    &ActorId::new("a".repeat(40)).unwrap()
                )
                .await
                .is_err()
            );
            assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
        }
    }
}
