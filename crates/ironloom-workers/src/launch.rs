//! Validated platform-independent command grants; OS adapters enforce the launch.
use ironloom_worktrees::factory::WorkerPaths;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

pub(crate) const MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Redacted containment failure, without command text, output or host paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("required command containment unavailable or invalid")]
pub struct SandboxError;

/// Trusted assignment launch resolved from approved scope. Every boundary validates it again.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub(crate) worktree: PathBuf,
    pub(crate) artifact_root: PathBuf,
    pub(crate) paths: WorkerPaths,
    pub(crate) command: Vec<String>,
}
impl Launch {
    /// Requires explicit absolute roots and an immutable validated path grant; no root is created.
    pub fn new(
        worktree: PathBuf,
        artifact_root: PathBuf,
        paths: WorkerPaths,
        command: Vec<String>,
    ) -> Result<Self, SandboxError> {
        let value = Self {
            worktree,
            artifact_root,
            paths,
            command,
        };
        value.validate()?;
        Ok(value)
    }
    pub(crate) fn validate(&self) -> Result<(), SandboxError> {
        if !self.worktree.is_absolute()
            || !self.artifact_root.is_absolute()
            || self.command.is_empty()
            || self.command[0].trim().is_empty()
            || self.command.iter().any(|arg| arg.contains('\0'))
            || self
                .command
                .iter()
                .try_fold(0usize, |sum, arg| sum.checked_add(arg.len()))
                .is_none_or(|size| size > MAX_REQUEST_BYTES)
        {
            return Err(SandboxError);
        }
        for path in self
            .paths
            .write_directories
            .iter()
            .chain(self.paths.write_files.iter())
            .chain(std::iter::once(&self.paths.artifact_area))
        {
            if Path::new(path).components().any(
                |part| !matches!(part,Component::Normal(name) if name!=".git" && name!=".ironloom"),
            ) {
                return Err(SandboxError);
            }
        }
        let paths = &self.paths.write_directories;
        for (index, path) in paths.iter().enumerate() {
            if paths.iter().skip(index + 1).any(|other| {
                Path::new(path).starts_with(other) || Path::new(other).starts_with(path)
            }) {
                return Err(SandboxError);
            }
        }
        Ok(())
    }
}
