//! Infrastructure root isolation, including existing symlink aliases and not-yet-created descendants.
use std::path::{Component, Path, PathBuf};

/// Redacted storage-root conflict or unavailable alias resolution.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("configured persistence roots overlap or cannot be resolved")]
pub struct RootError;

/// Rejects private state below/above a worker-writable root, and overlapping writable roots.
/// Resolution creates nothing. Missing descendants resolve through their existing ancestor; dangling
/// symlinks and inaccessible ancestors fail closed. Private roots may share their own parent/root.
pub fn validate_private_roots(private: &[&Path], writable: &[&Path]) -> Result<(), RootError> {
    let private = private
        .iter()
        .map(|path| resolve(path))
        .collect::<Result<Vec<_>, _>>()?;
    let writable = writable
        .iter()
        .map(|path| resolve(path))
        .collect::<Result<Vec<_>, _>>()?;
    let overlap = |left: &Path, right: &Path| left.starts_with(right) || right.starts_with(left);
    for (index, root) in writable.iter().enumerate() {
        if writable[..index].iter().any(|other| overlap(root, other))
            || private.iter().any(|other| overlap(root, other))
        {
            return Err(RootError);
        }
    }
    Ok(())
}
fn resolve(path: &Path) -> Result<PathBuf, RootError> {
    if !path.is_absolute() {
        return Err(RootError);
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => current.push(component),
            Component::CurDir => {}
            // Reject traversal rather than interpreting it before symlink resolution.
            _ => return Err(RootError),
        }
    }
    let mut missing = vec![];
    loop {
        match std::fs::symlink_metadata(&current) {
            Ok(_) => {
                let mut resolved = std::fs::canonicalize(&current).map_err(|_| RootError)?;
                if !std::fs::metadata(&resolved)
                    .map_err(|_| RootError)?
                    .is_dir()
                {
                    return Err(RootError);
                }
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(current.file_name().ok_or(RootError)?.to_owned());
                if !current.pop() {
                    return Err(RootError);
                }
            }
            Err(_) => return Err(RootError),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_or_equal_private_and_worker_roots_fail_without_creating_missing_storage() {
        let root = tempfile::tempdir().unwrap();
        let projects = root.path().join("projects");
        let models = root.path().join("models");
        let state = root.path().join("private");
        assert!(validate_private_roots(&[&state], &[&projects, &models]).is_ok());
        for private in [&projects, &projects.join("nested"), root.path()] {
            assert!(validate_private_roots(&[private], &[&projects, &models]).is_err());
        }
        assert!(validate_private_roots(&[&state], &[&projects, &projects.join("models")]).is_err());
        assert!(!projects.exists());
        assert!(!models.exists());
        assert!(!state.exists());
        assert!(
            validate_private_roots(&[&root.path().join("projects/../private")], &[&projects])
                .is_err()
        );
    }
    #[cfg(unix)]
    #[test]
    fn symlink_aliases_and_dangling_roots_cannot_expose_private_state() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        std::fs::create_dir(&private).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&private, &alias).unwrap();
        assert!(validate_private_roots(&[&private], &[&alias]).is_err());
        assert!(validate_private_roots(&[&alias.join("future-state")], &[&private]).is_err());
        let dangling = root.path().join("dangling");
        std::os::unix::fs::symlink(root.path().join("missing"), &dangling).unwrap();
        assert!(validate_private_roots(&[&dangling], &[&root.path().join("projects")]).is_err());
    }
}
