//! Content-addressed service-built executable publication inside the existing private state root.
use super::{ManagedError, new_private_file, private_directory, require_private_directory};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

const EXECUTABLES: &str = "executables";
#[cfg(unix)]
const EXECUTABLE_MODE: u32 = 0o500;
#[cfg(unix)]
const UNSAFE_ROOT_WRITES: u32 = 0o022;

/// Verified immutable packaged executable location and content identity; contains no execution authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedExecutable {
    path: PathBuf,
    digest: [u8; 32],
}
impl ManagedExecutable {
    /// Absolute storage-owned path, never selected from worker or browser input.
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// SHA-256 of the exact packaged bytes verified at this path.
    pub fn sha256(&self) -> [u8; 32] {
        self.digest
    }
}
/// Publishes trusted build bytes without executing them or replacing existing unknown state.
/// The supplied state root must already exist and be protected against writes by other users.
/// Its executable child remains private even when the root is readable. Concurrent publishers of
/// identical bytes converge on one verified file; corrupt, linked or unsafe existing files fail closed.
pub fn materialize_executable(
    root: &Path,
    bytes: &[u8],
) -> Result<ManagedExecutable, ManagedError> {
    if !root.is_absolute() || bytes.is_empty() {
        return Err(ManagedError);
    }
    let root_metadata = fs::symlink_metadata(root).map_err(|_| ManagedError)?;
    if !root_metadata.is_dir() {
        return Err(ManagedError);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if root_metadata.permissions().mode() & UNSAFE_ROOT_WRITES != 0 {
            return Err(ManagedError);
        }
    }
    let directory = root.join(EXECUTABLES);
    if !directory.exists() {
        match private_directory(&directory) {
            Ok(()) => {}
            Err(_) if directory.exists() => {}
            Err(error) => return Err(error),
        }
    }
    require_private_directory(&directory)?;
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let path = directory.join(hex::encode(digest));
    match fs::symlink_metadata(&path) {
        Ok(_) => return verify(path, digest, bytes.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(ManagedError),
    }
    let temporary = directory.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = new_private_file(&temporary)?;
        file.write_all(bytes).map_err(|_| ManagedError)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(EXECUTABLE_MODE))
                .map_err(|_| ManagedError)?;
        }
        #[cfg(not(unix))]
        {
            return Err(ManagedError);
        }
        file.sync_all().map_err(|_| ManagedError)?;
        match fs::hard_link(&temporary, &path) {
            Ok(()) => File::open(&directory)
                .and_then(|directory| directory.sync_all())
                .map_err(|_| ManagedError)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(ManagedError),
        }
        verify(path, digest, bytes.len())
    })();
    let _ = fs::remove_file(temporary);
    result
}
fn verify(
    path: PathBuf,
    digest: [u8; 32],
    length: usize,
) -> Result<ManagedExecutable, ManagedError> {
    let before = fs::symlink_metadata(&path).map_err(|_| ManagedError)?;
    if !before.is_file() || before.len() != length as u64 {
        return Err(ManagedError);
    }
    let mut file = File::open(&path).map_err(|_| ManagedError)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let after = file.metadata().map_err(|_| ManagedError)?;
        let owner = fs::metadata(path.parent().ok_or(ManagedError)?)
            .map_err(|_| ManagedError)?
            .uid();
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || after.mode() & 0o7777 != EXECUTABLE_MODE
            || after.uid() != owner
        {
            return Err(ManagedError);
        }
    }
    let mut actual = Vec::new();
    Read::by_ref(&mut file)
        .take(length as u64 + 1)
        .read_to_end(&mut actual)
        .map_err(|_| ManagedError)?;
    if actual.len() != length || <[u8; 32]>::from(Sha256::digest(&actual)) != digest {
        return Err(ManagedError);
    }
    Ok(ManagedExecutable { path, digest })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    #[test]
    fn concurrent_publication_reuses_exact_bytes_without_execution() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        std::thread::scope(|scope| {
            let tasks = (0..8)
                .map(|_| {
                    scope.spawn(|| materialize_executable(root.path(), b"inert fixture").unwrap())
                })
                .collect::<Vec<_>>();
            let values = tasks
                .into_iter()
                .map(|task| task.join().unwrap())
                .collect::<Vec<_>>();
            assert!(values.iter().all(|value| value == &values[0]));
            assert_eq!(fs::read(values[0].path()).unwrap(), b"inert fixture");
        });
        assert_eq!(
            fs::read_dir(root.path().join(EXECUTABLES)).unwrap().count(),
            1
        );
    }
    #[test]
    fn readable_existing_root_does_not_require_a_new_setup_permission() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let executable = materialize_executable(root.path(), b"inert").unwrap();
        assert_eq!(
            fs::metadata(executable.path().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(materialize_executable(root.path(), b"inert").is_err());
    }
    #[test]
    fn tampered_linked_and_unsafe_files_are_rejected_without_replacement() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let installed = materialize_executable(root.path(), b"original").unwrap();
        fs::set_permissions(installed.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(materialize_executable(root.path(), b"original").is_err());
        fs::write(installed.path(), b"modified").unwrap();
        fs::set_permissions(
            installed.path(),
            fs::Permissions::from_mode(EXECUTABLE_MODE),
        )
        .unwrap();
        assert!(materialize_executable(root.path(), b"original").is_err());
        assert_eq!(fs::read(installed.path()).unwrap(), b"modified");
        fs::remove_file(installed.path()).unwrap();
        let target = root.path().join("foreign");
        fs::write(&target, b"original").unwrap();
        symlink(&target, installed.path()).unwrap();
        assert!(materialize_executable(root.path(), b"original").is_err());
        assert_eq!(fs::read(target).unwrap(), b"original");
    }
}
