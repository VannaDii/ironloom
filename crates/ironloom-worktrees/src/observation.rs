//! Native first-change observation for a single existing source tree.
//!
//! Register before validating or admitting frozen work. Notifications supplement the existing
//! digest checks; they do not make writable source immutable. In particular, Linux inotify does
//! not report mmap/msync changes or remote network-filesystem writes. There is no polling fallback.
//! macOS uses native vnode notifications, but this implementation has no macOS qualification claim.

use crate::lifecycle::WorkspaceError;
use nix::{
    dir::Dir,
    fcntl::{AtFlags, OFlag, open, openat},
    sys::stat::{Mode, SFlag, fstat, fstatat},
};
use std::{
    fs::File,
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Component, Path, PathBuf},
    time::Instant,
};
use tokio::{sync::oneshot, task::JoinHandle};

#[cfg(target_os = "linux")]
#[path = "observation/linux.rs"]
mod native;
#[cfg(target_os = "macos")]
#[path = "observation/macos.rs"]
mod native;

/// Result of intentionally finishing the same native source observer.
/// This is a finite notification drain, not a filesystem absence or immutability proof.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceFinish {
    /// A relevant source event was retained before intentional cancellation completed.
    Changed,
    /// The original waiter joined after clean intentional cancellation.
    Cancelled,
}

/// One native observation, retaining the original watched objects until change, error or closure.
///
/// `changed` latches its first result. An error, deadline or missing notification capability must
/// deny use, never select a timed status-read fallback. Drop wakes cancellation; `close` also joins
/// the bounded owned waiter. This type neither freezes source nor authorizes any process effect.
pub struct SourceObservation {
    cancel: Option<UnixStream>,
    receiver: oneshot::Receiver<Result<SourceFinish, WorkspaceError>>,
    waiter: Option<JoinHandle<()>>,
    result: Option<Result<SourceFinish, WorkspaceError>>,
}

impl SourceObservation {
    pub(super) async fn register(root: PathBuf, deadline: Instant) -> Result<Self, WorkspaceError> {
        let (cancel, cancelled) = UnixStream::pair().map_err(|_| WorkspaceError)?;
        let backend = tokio::task::spawn_blocking(move || {
            let mut backend = native::Observation::new(cancelled, deadline)?;
            let (original_root, ancestors) = anchor_path(&root, &mut backend, deadline)?;
            let parent = ancestors.last().ok_or(WorkspaceError)?;
            backend.watch(&parent.0, &parent.1, true, &root)?;
            let root_identity = original_root.metadata().map_err(|_| WorkspaceError)?;
            register_tree(&root, original_root, &mut backend, deadline)?;
            // Verify the original path chain once after every native registration. A path changed
            // during setup cannot silently substitute a different tree before initial validation.
            for (path, original) in ancestors {
                if !same_object(
                    &original.metadata().map_err(|_| WorkspaceError)?,
                    &std::fs::symlink_metadata(path).map_err(|_| WorkspaceError)?,
                ) {
                    return Err(WorkspaceError);
                }
                backend.retain(original);
            }
            if !same_object(
                &root_identity,
                &std::fs::symlink_metadata(&root).map_err(|_| WorkspaceError)?,
            ) {
                return Err(WorkspaceError);
            }
            Ok::<_, WorkspaceError>(backend)
        })
        .await
        .map_err(|_| WorkspaceError)??;
        let (sender, receiver) = oneshot::channel();
        let waiter = tokio::task::spawn_blocking(move || {
            let _ = sender.send(backend.wait(deadline));
        });
        Ok(Self {
            cancel: Some(cancel),
            receiver,
            waiter: Some(waiter),
            result: None,
        })
    }

    /// Awaits and retains the first relevant native change, or a fail-closed observation error.
    /// Cancellation of this future does not lose an already queued native notification.
    pub async fn changed(&mut self) -> Result<(), WorkspaceError> {
        let result = match self.result {
            Some(result) => result,
            None => {
                let result = (&mut self.receiver).await.unwrap_or(Err(WorkspaceError));
                self.result = Some(result);
                result
            }
        };
        match result {
            Ok(SourceFinish::Changed) => Ok(()),
            Ok(SourceFinish::Cancelled) | Err(_) => Err(WorkspaceError),
        }
    }

    /// Intentionally finishes and joins this observer, retaining queued source/error events.
    /// Native source events take precedence over cancellation; no replacement observer is created.
    pub async fn finish(mut self) -> Result<SourceFinish, WorkspaceError> {
        self.cancel.take();
        let result = match self.result {
            Some(result) => result,
            None => (&mut self.receiver).await.unwrap_or(Err(WorkspaceError)),
        };
        if let Some(waiter) = self.waiter.take() {
            waiter.await.map_err(|_| WorkspaceError)?;
        }
        result
    }

    /// Cancels observation and waits until its retained descriptors have actually been released.
    pub async fn close(mut self) -> Result<(), WorkspaceError> {
        self.cancel.take();
        if let Some(waiter) = self.waiter.take() {
            waiter.await.map_err(|_| WorkspaceError)?;
        }
        Ok(())
    }
}

fn open_directory(path: &Path) -> Result<File, WorkspaceError> {
    open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|_| WorkspaceError)
}

fn same_object(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino() && a.mode() == b.mode()
}

fn anchor_path(
    root: &Path,
    backend: &mut native::Observation,
    deadline: Instant,
) -> Result<(File, Vec<(PathBuf, File)>), WorkspaceError> {
    if !root.is_absolute() || root.file_name().is_none() {
        return Err(WorkspaceError);
    }
    let mut path = PathBuf::from("/");
    let first = open_directory(&path)?;
    backend.anchor(&first)?;
    let mut ancestors = vec![(path.clone(), first)];
    for component in root.components() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => return Err(WorkspaceError),
        };
        if Instant::now() >= deadline {
            return Err(WorkspaceError);
        }
        let original = File::from(
            openat(
                &ancestors.last().ok_or(WorkspaceError)?.1,
                name,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| WorkspaceError)?,
        );
        path.push(name);
        if path == root {
            return Ok((original, ancestors));
        }
        backend.anchor(&original)?;
        ancestors.push((path.clone(), original));
    }
    Err(WorkspaceError)
}

fn register_tree(
    root: &Path,
    original_root: File,
    backend: &mut native::Observation,
    deadline: Instant,
) -> Result<(), WorkspaceError> {
    let mut pending = vec![(root.to_path_buf(), original_root)];
    while let Some((path, file)) = pending.pop() {
        if Instant::now() >= deadline {
            return Err(WorkspaceError);
        }
        backend.watch(&path, &file, false, root)?;
        let metadata = file.metadata().map_err(|_| WorkspaceError)?;
        if metadata.is_dir() {
            // Use original directory descriptors, never a replaced intermediate pathname.
            let mut directory = Dir::openat(
                &file,
                ".",
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| WorkspaceError)?;
            for entry in directory.iter() {
                if Instant::now() >= deadline {
                    return Err(WorkspaceError);
                }
                let entry = entry.map_err(|_| WorkspaceError)?;
                let name = entry.file_name().to_str().map_err(|_| WorkspaceError)?;
                if matches!(name, "." | "..") {
                    continue;
                }
                let child = path.join(name);
                let relative = child.strip_prefix(root).map_err(|_| WorkspaceError)?;
                let relative = relative.to_str().ok_or(WorkspaceError)?;
                if relative != ".git" && !crate::files::ordinary_path(relative) {
                    return Err(WorkspaceError);
                }
                let before = fstatat(&file, name, AtFlags::AT_SYMLINK_NOFOLLOW)
                    .map_err(|_| WorkspaceError)?;
                let kind = SFlag::from_bits_truncate(before.st_mode);
                if relative == ".git" && (kind != SFlag::S_IFREG || before.st_nlink != 1) {
                    return Err(WorkspaceError);
                }
                if kind == SFlag::S_IFLNK {
                    // Parent notifications cover link replacement; the digest still owns link
                    // containment/cycle validation. Never follow a link to install watches.
                    continue;
                }
                if kind != SFlag::S_IFDIR && (kind != SFlag::S_IFREG || before.st_nlink != 1) {
                    return Err(WorkspaceError);
                }
                let child_file = File::from(
                    openat(
                        &file,
                        name,
                        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(|_| WorkspaceError)?,
                );
                let after = fstat(&child_file).map_err(|_| WorkspaceError)?;
                if before.st_dev != after.st_dev
                    || before.st_ino != after.st_ino
                    || before.st_mode != after.st_mode
                {
                    return Err(WorkspaceError);
                }
                pending.push((child, child_file));
            }
        }
        // Keep actual registered descriptors, not aliases with different descriptor IDs.
        backend.retain(file);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
