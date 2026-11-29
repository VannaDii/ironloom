//! Fixed creator-owned repository initialization under an existing configured project root.
use crate::lifecycle::{WorkspaceError, output};
use ironloom_core::{ActorId, ProjectId};
use std::path::{Path, PathBuf};
use tokio::process::Command;

const GIT_BINARY: &str = "/usr/bin/git";
const INITIAL_BRANCH: &str = "main";
const PROJECT_KEY: &str = "ironloom.project";
const OPERATION_KEY: &str = "ironloom.creation";

/// Exact native repository origin, recorded by the service before any filesystem effect.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRepository {
    root: PathBuf,
    project: ProjectId,
    operation: ActorId,
}
impl ProjectRepository {
    /// Captures an existing configured root and service-assigned identities without creating it.
    /// Display names and arbitrary caller paths never select a repository directory.
    pub async fn prepare(
        root: &Path,
        project: ProjectId,
        operation: ActorId,
    ) -> Result<Self, WorkspaceError> {
        if !root.is_absolute()
            || !crate::files::ordinary_path(project.as_str())
            || project.as_str().contains('/')
        {
            return Err(WorkspaceError);
        }
        directory(root).await?;
        if tokio::fs::try_exists(root.join(project.as_str()))
            .await
            .map_err(|_| WorkspaceError)?
        {
            return Err(WorkspaceError);
        }
        Ok(Self {
            root: root.to_owned(),
            project,
            operation,
        })
    }
    /// Returns the immutable service-owned native creation identity.
    #[must_use]
    pub fn operation(&self) -> &ActorId {
        &self.operation
    }
    /// Returns only this service-assigned repository location, never an arbitrary source root.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.root.join(self.project.as_str()).join("repository")
    }
    /// Initializes one new empty repository after its original operation is durable.
    /// Existing/partial directories are never replaced or retried; observe the original instead.
    /// No author identity or source commit is invented for an empty repository.
    pub async fn initialize(&self) -> Result<(), WorkspaceError> {
        self.validate()?;
        directory(&self.root).await?;
        let project = self.root.join(self.project.as_str());
        tokio::fs::create_dir(&project)
            .await
            .map_err(|_| WorkspaceError)?;
        let repository = self.path();
        tokio::fs::create_dir(&repository)
            .await
            .map_err(|_| WorkspaceError)?;
        self.git(&["init", "--initial-branch", INITIAL_BRANCH])
            .await?;
        self.git(&["config", "--local", PROJECT_KEY, self.project.as_str()])
            .await?;
        self.git(&["config", "--local", OPERATION_KEY, self.operation.as_str()])
            .await?;
        self.observe().await
    }
    /// Observes only the exact original initialized repository; absence/partial state is unknown.
    /// This never recreates a missing root, resets content, or claims an initial commit exists.
    pub async fn observe(&self) -> Result<(), WorkspaceError> {
        self.validate()?;
        for path in [
            self.root.clone(),
            self.root.join(self.project.as_str()),
            self.path(),
            self.path().join(".git"),
        ] {
            directory(&path).await?;
        }
        if self
            .git(&["config", "--local", "--get", PROJECT_KEY])
            .await?
            != format!("{}\n", self.project.as_str()).as_bytes()
            || self
                .git(&["config", "--local", "--get", OPERATION_KEY])
                .await?
                != format!("{}\n", self.operation.as_str()).as_bytes()
            || self.git(&["rev-parse", "--is-bare-repository"]).await? != b"false\n"
            || self.git(&["rev-parse", "--show-toplevel"]).await?
                != format!("{}\n", self.path().display()).as_bytes()
        {
            return Err(WorkspaceError);
        }
        Ok(())
    }
    fn validate(&self) -> Result<(), WorkspaceError> {
        if !self.root.is_absolute()
            || !crate::files::ordinary_path(self.project.as_str())
            || self.project.as_str().contains('/')
        {
            return Err(WorkspaceError);
        }
        Ok(())
    }
    async fn git(&self, args: &[&str]) -> Result<Vec<u8>, WorkspaceError> {
        let mut command = Command::new(GIT_BINARY);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-C",
            ])
            .arg(self.path())
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let result = output(command).await?;
        if !result.status.success() {
            return Err(WorkspaceError);
        }
        Ok(result.stdout)
    }
}
async fn directory(path: &Path) -> Result<(), WorkspaceError> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| WorkspaceError)?;
    if metadata.is_dir() && !metadata.is_symlink() {
        Ok(())
    } else {
        Err(WorkspaceError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn original_creation_is_observed_without_reinitializing_or_losing_dirty_work() {
        let root = tempfile::tempdir().unwrap();
        let original = ProjectRepository::prepare(
            root.path(),
            ProjectId::new("assigned").unwrap(),
            ActorId::new("creation").unwrap(),
        )
        .await
        .unwrap();
        assert!(!original.path().exists());
        assert!(original.observe().await.is_err());
        original.initialize().await.unwrap();
        tokio::fs::write(original.path().join("kept"), b"existing work")
            .await
            .unwrap();
        original.observe().await.unwrap();
        assert!(original.initialize().await.is_err());
        assert_eq!(
            tokio::fs::read(original.path().join("kept")).await.unwrap(),
            b"existing work"
        );
        assert!(
            original
                .git(&["rev-parse", "--verify", "HEAD"])
                .await
                .is_err()
        );
        let mut foreign = original.clone();
        foreign.operation = ActorId::new("different-operation").unwrap();
        assert!(foreign.observe().await.is_err());
        assert!(
            ProjectRepository::prepare(
                root.path(),
                original.project.clone(),
                ActorId::new("other").unwrap()
            )
            .await
            .is_err()
        );
    }
    #[tokio::test]
    async fn missing_configured_root_and_partial_or_escaping_paths_are_not_replaced() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            ProjectRepository::prepare(
                &root.path().join("missing"),
                ProjectId::new("p").unwrap(),
                ActorId::new("op").unwrap()
            )
            .await
            .is_err()
        );
        assert!(
            ProjectRepository::prepare(
                root.path(),
                ProjectId::new("../escape").unwrap(),
                ActorId::new("op").unwrap()
            )
            .await
            .is_err()
        );
        let original = ProjectRepository::prepare(
            root.path(),
            ProjectId::new("partial").unwrap(),
            ActorId::new("op").unwrap(),
        )
        .await
        .unwrap();
        tokio::fs::create_dir(root.path().join("partial"))
            .await
            .unwrap();
        assert!(original.initialize().await.is_err());
        assert!(original.observe().await.is_err());
        assert!(!original.path().exists());
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn linked_project_paths_are_unavailable_without_following_or_writing_them() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let original = ProjectRepository::prepare(
            root.path(),
            ProjectId::new("p").unwrap(),
            ActorId::new("op").unwrap(),
        )
        .await
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("p")).unwrap();
        assert!(original.initialize().await.is_err());
        assert!(original.observe().await.is_err());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }
}
