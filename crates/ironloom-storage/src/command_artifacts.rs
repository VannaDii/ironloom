//! Managed role command artifact roots. Private state paths are resolved only inside storage.
use crate::{ARTIFACTS_DIR, STATE_DIR, StorageError, StorageResult};
use ironloom_core::{AssignmentId, ProjectId};
use ironloom_worktrees::factory::WorkerPaths;
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

#[cfg(unix)]
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;

/// Existing assignment's managed artifact namespace; commands mount only their granted role area.
pub struct CommandArtifacts {
    root: PathBuf,
}
impl CommandArtifacts {
    /// Creates only the granted role area below the storage-owned assignment artifact root.
    /// Requires an existing absolute trusted project root and rejects metadata/path aliases.
    pub fn open(
        projects_root: &Path,
        project: &ProjectId,
        assignment: &AssignmentId,
        paths: &WorkerPaths,
    ) -> StorageResult<Self> {
        if !projects_root.is_absolute()
            || paths.assignment_id != *assignment
            || !component(project.as_str())
            || !component(assignment.as_str())
        {
            return Err(invalid());
        }
        ordinary(projects_root)?;
        let project_root = projects_root.join(project.as_str());
        ordinary(&project_root)?;
        let state = project_root.join(STATE_DIR);
        private_directory(&state)?;
        let artifacts = state.join(ARTIFACTS_DIR);
        private_directory(&artifacts)?;
        let root = artifacts.join(assignment.as_str());
        private_directory(&root)?;
        let mut area = root.clone();
        if !ironloom_worktrees::files::ordinary_path(&paths.artifact_area) {
            return Err(invalid());
        }
        for part in Path::new(&paths.artifact_area).components() {
            let Component::Normal(name) = part else {
                return Err(invalid());
            };
            area.push(name);
            private_directory(&area)?;
        }
        Ok(Self { root })
    }
    /// Trusted absolute parent of role areas, never a worker-supplied path.
    pub fn root(&self) -> &Path {
        &self.root
    }
}
fn component(value: &str) -> bool {
    let mut parts = Path::new(value).components();
    matches!(parts.next(),Some(Component::Normal(name)) if name!=".git" && name!=".ironloom")
        && parts.next().is_none()
}
fn invalid() -> StorageError {
    StorageError::Io(io::Error::new(
        io::ErrorKind::InvalidInput,
        "managed command artifacts unavailable",
    ))
}
fn ordinary(path: &Path) -> StorageResult<()> {
    let value = fs::symlink_metadata(path)?;
    if !value.is_dir() || value.file_type().is_symlink() {
        return Err(invalid());
    }
    Ok(())
}
fn private_directory(path: &Path) -> StorageResult<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(PRIVATE_DIRECTORY_MODE);
    }
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => ordinary(path),
        Err(error) => Err(StorageError::Io(error)),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn paths(assignment: &AssignmentId) -> WorkerPaths {
        serde_json::from_value(serde_json::json!({"assignment_id":assignment,"worker_id":"role-worker","write_files":[],"write_directories":[],"artifact_area":"roles/role-worker"})).unwrap()
    }
    #[test]
    fn reattachment_preserves_artifacts_and_rejects_foreign_assignment_or_private_alias() {
        let temp = tempfile::tempdir().unwrap();
        let project = ProjectId::new("project").unwrap();
        let assignment = AssignmentId::new("assignment").unwrap();
        fs::create_dir(temp.path().join(project.as_str())).unwrap();
        let paths = paths(&assignment);
        let first = CommandArtifacts::open(temp.path(), &project, &assignment, &paths).unwrap();
        let retained = first.root().join(&paths.artifact_area).join("result.txt");
        fs::write(&retained, "retained output").unwrap();
        let second = CommandArtifacts::open(temp.path(), &project, &assignment, &paths).unwrap();
        assert_eq!(second.root(), first.root());
        assert_eq!(fs::read_to_string(&retained).unwrap(), "retained output");
        assert!(
            CommandArtifacts::open(
                temp.path(),
                &project,
                &AssignmentId::new("foreign").unwrap(),
                &paths
            )
            .is_err()
        );
        assert!(
            CommandArtifacts::open(
                temp.path(),
                &ProjectId::new("../outside").unwrap(),
                &assignment,
                &paths
            )
            .is_err()
        );
        #[cfg(unix)]
        {
            let other = tempfile::tempdir().unwrap();
            fs::create_dir(temp.path().join("aliased")).unwrap();
            std::os::unix::fs::symlink(other.path(), temp.path().join("aliased").join(STATE_DIR))
                .unwrap();
            assert!(
                CommandArtifacts::open(
                    temp.path(),
                    &ProjectId::new("aliased").unwrap(),
                    &assignment,
                    &paths
                )
                .is_err()
            );
            assert!(fs::read_dir(other.path()).unwrap().next().is_none());
        }
    }
}
