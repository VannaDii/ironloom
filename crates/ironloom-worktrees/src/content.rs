//! Descriptor-relative source hashing under the caller's existing frozen assignment ownership.
use crate::lifecycle::WorkspaceError;
use ironloom_core::ActorId;
use nix::{
    dir::Dir,
    fcntl::{AtFlags, OFlag, open, openat, readlinkat},
    sys::stat::{FileStat, Mode, SFlag, fstat, fstatat},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    io::Read,
    os::fd::OwnedFd,
    path::{Component, Path},
};

const BUFFER_BYTES: usize = 64 * 1024;
const FORMAT: &[u8] = b"ironloom-source-v1";
const DIRECTORY: u8 = 1;
const REGULAR: u8 = 2;
const LINK: u8 = 3;
const GIT_POINTER: u8 = 4;
const DIRECTORY_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
struct Entry {
    stat: FileStat,
    kind: u8,
    target: Option<String>,
    content: Option<Vec<u8>>,
}
fn same_stat(a: &FileStat, b: &FileStat) -> bool {
    a.st_dev == b.st_dev
        && a.st_ino == b.st_ino
        && a.st_mode == b.st_mode
        && a.st_nlink == b.st_nlink
        && a.st_size == b.st_size
        && a.st_mtime == b.st_mtime
        && a.st_mtime_nsec == b.st_mtime_nsec
        && a.st_ctime == b.st_ctime
        && a.st_ctime_nsec == b.st_ctime_nsec
}
fn directory(root: &OwnedFd, relative: &str) -> Result<OwnedFd, WorkspaceError> {
    let mut fd = openat(root, ".", DIRECTORY_FLAGS, Mode::empty()).map_err(|_| WorkspaceError)?;
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        fd = openat(&fd, part, DIRECTORY_FLAGS, Mode::empty()).map_err(|_| WorkspaceError)?;
    }
    Ok(fd)
}
fn snapshot(root: &OwnedFd, hash_files: bool) -> Result<BTreeMap<String, Entry>, WorkspaceError> {
    let mut result = BTreeMap::new();
    let mut pending = VecDeque::from([String::new()]);
    while let Some(relative) = pending.pop_front() {
        let fd = directory(root, &relative)?;
        let before = fstat(&fd).map_err(|_| WorkspaceError)?;
        if relative.is_empty() {
            result.insert(
                relative.clone(),
                Entry {
                    stat: before,
                    kind: DIRECTORY,
                    target: None,
                    content: None,
                },
            );
        } else if !same_stat(&result.get(&relative).ok_or(WorkspaceError)?.stat, &before) {
            return Err(WorkspaceError);
        }
        let mut entries =
            Dir::openat(&fd, ".", DIRECTORY_FLAGS, Mode::empty()).map_err(|_| WorkspaceError)?;
        let mut names = BTreeSet::new();
        for entry in entries.iter() {
            let entry = entry.map_err(|_| WorkspaceError)?;
            let name = entry.file_name().to_str().map_err(|_| WorkspaceError)?;
            if !matches!(name, "." | "..") {
                names.insert(name.to_owned());
            }
        }
        for name in names {
            let path = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            // Do not even stat service-private metadata. Only the already validated root Git
            // pointer is excluded; ignored/untracked/build files receive no special treatment.
            if path != ".git" && !crate::files::ordinary_path(&path) {
                return Err(WorkspaceError);
            }
            let stat = fstatat(&fd, name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW)
                .map_err(|_| WorkspaceError)?;
            let kind = SFlag::from_bits_truncate(stat.st_mode);
            let mut entry = Entry {
                stat,
                kind: 0,
                target: None,
                content: None,
            };
            if path == ".git" {
                if kind != SFlag::S_IFREG || stat.st_nlink != 1 {
                    return Err(WorkspaceError);
                }
                entry.kind = GIT_POINTER;
            } else if kind == SFlag::S_IFDIR {
                entry.kind = DIRECTORY;
                pending.push_back(path.clone());
            } else if kind == SFlag::S_IFLNK {
                entry.kind = LINK;
                entry.target = Some(
                    readlinkat(&fd, name.as_str())
                        .map_err(|_| WorkspaceError)?
                        .into_string()
                        .map_err(|_| WorkspaceError)?,
                );
            } else if kind == SFlag::S_IFREG && stat.st_nlink == 1 {
                entry.kind = REGULAR;
                if hash_files {
                    let source = openat(
                        &fd,
                        name.as_str(),
                        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(|_| WorkspaceError)?;
                    if !same_stat(&stat, &fstat(&source).map_err(|_| WorkspaceError)?) {
                        return Err(WorkspaceError);
                    }
                    let mut source = File::from(source);
                    let mut hash = Sha256::new();
                    let mut buffer = [0; BUFFER_BYTES];
                    let mut count = 0_u64;
                    loop {
                        let read = source.read(&mut buffer).map_err(|_| WorkspaceError)?;
                        if read == 0 {
                            break;
                        }
                        count = count.checked_add(read as u64).ok_or(WorkspaceError)?;
                        if count > u64::try_from(stat.st_size).map_err(|_| WorkspaceError)? {
                            return Err(WorkspaceError);
                        }
                        hash.update(&buffer[..read]);
                    }
                    if count != u64::try_from(stat.st_size).map_err(|_| WorkspaceError)?
                        || !same_stat(&stat, &fstat(&source).map_err(|_| WorkspaceError)?)
                    {
                        return Err(WorkspaceError);
                    }
                    entry.content = Some(hash.finalize().to_vec());
                }
            } else {
                return Err(WorkspaceError);
            }
            result.insert(path, entry);
        }
        if !same_stat(&before, &fstat(&fd).map_err(|_| WorkspaceError)?) {
            return Err(WorkspaceError);
        }
    }
    Ok(result)
}
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}
fn link_path(root: &Path, parent: &str, target: &str) -> Result<String, WorkspaceError> {
    let target = Path::new(target);
    let mut parts: Vec<String> = if target.is_absolute() {
        vec![]
    } else {
        parent
            .split('/')
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let target = if target.is_absolute() {
        target.strip_prefix(root).map_err(|_| WorkspaceError)?
    } else {
        target
    };
    for part in target.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".into()),
            Component::Normal(value) => {
                let value = value.to_str().ok_or(WorkspaceError)?;
                if !crate::files::ordinary_path(value) {
                    return Err(WorkspaceError);
                }
                parts.push(value.into());
            }
            _ => return Err(WorkspaceError),
        }
    }
    Ok(parts.join("/"))
}
enum Segment {
    Name(String),
    End(String),
}
fn resolve(
    root: &Path,
    entries: &BTreeMap<String, Entry>,
    path: &str,
) -> Result<String, WorkspaceError> {
    let mut pending: VecDeque<_> = path
        .split('/')
        .map(|part| Segment::Name(part.into()))
        .collect();
    let mut current = String::new();
    let mut active = BTreeSet::new();
    while let Some(segment) = pending.pop_front() {
        let part = match segment {
            Segment::End(path) => {
                active.remove(&path);
                continue;
            }
            Segment::Name(part) => part,
        };
        if part == ".." {
            if current.is_empty() {
                return Err(WorkspaceError);
            }
            current = parent(&current).to_owned();
            continue;
        }
        let next = if current.is_empty() {
            part
        } else {
            format!("{current}/{part}")
        };
        let entry = entries.get(&next).ok_or(WorkspaceError)?;
        if entry.kind == LINK {
            if !active.insert(next.clone()) {
                return Err(WorkspaceError);
            }
            let target = link_path(
                root,
                parent(&next),
                entry.target.as_deref().ok_or(WorkspaceError)?,
            )?;
            let mut expanded: VecDeque<_> = target
                .split('/')
                .filter(|v| !v.is_empty())
                .map(|part| Segment::Name(part.into()))
                .collect();
            expanded.push_back(Segment::End(next));
            expanded.append(&mut pending);
            pending = expanded;
            current.clear();
        } else {
            if entry.kind != DIRECTORY
                && pending.iter().any(|part| matches!(part, Segment::Name(_)))
            {
                return Err(WorkspaceError);
            }
            current = next;
        }
    }
    Ok(current)
}

fn validate_links(root: &Path, entries: &BTreeMap<String, Entry>) -> Result<(), WorkspaceError> {
    let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (path, entry) in entries {
        if path.is_empty() {
            continue;
        }
        if entry.kind == DIRECTORY {
            edges
                .entry(parent(path).into())
                .or_default()
                .push(path.clone());
        }
        if entry.kind == LINK {
            let target = resolve(root, entries, path)?;
            if entries.get(&target).ok_or(WorkspaceError)?.kind == DIRECTORY {
                edges.entry(parent(path).into()).or_default().push(target);
            }
        }
    }
    let mut colors = BTreeMap::new();
    let mut pending = vec![(String::new(), false)];
    while let Some((path, exiting)) = pending.pop() {
        if exiting {
            colors.insert(path, 2);
            continue;
        }
        match colors.get(&path) {
            Some(1) => return Err(WorkspaceError),
            Some(2) => continue,
            _ => {}
        }
        colors.insert(path.clone(), 1);
        pending.push((path.clone(), true));
        for next in edges.get(&path).into_iter().flatten().rev() {
            pending.push((next.clone(), false));
        }
    }
    Ok(())
}
fn framed(hash: &mut Sha256, bytes: &[u8]) -> Result<(), WorkspaceError> {
    hash.update(
        u64::try_from(bytes.len())
            .map_err(|_| WorkspaceError)?
            .to_be_bytes(),
    );
    hash.update(bytes);
    Ok(())
}
pub(super) fn digest(root: &Path, after_read: impl FnOnce()) -> Result<ActorId, WorkspaceError> {
    let fd = open(root, DIRECTORY_FLAGS, Mode::empty()).map_err(|_| WorkspaceError)?;
    let first = snapshot(&fd, true)?;
    if first
        .get(".git")
        .is_none_or(|entry| entry.kind != GIT_POINTER)
    {
        return Err(WorkspaceError);
    }
    validate_links(root, &first)?;
    after_read();
    let last = snapshot(&fd, false)?;
    if first.len() != last.len()
        || first.iter().any(|(path, entry)| {
            last.get(path).is_none_or(|other| {
                !same_stat(&entry.stat, &other.stat)
                    || entry.kind != other.kind
                    || entry.target != other.target
            })
        })
    {
        return Err(WorkspaceError);
    }
    // A renamed/replaced root must not validate a disconnected pinned tree.
    if !same_stat(
        &fstat(&fd).map_err(|_| WorkspaceError)?,
        &fstat(&open(root, DIRECTORY_FLAGS, Mode::empty()).map_err(|_| WorkspaceError)?)
            .map_err(|_| WorkspaceError)?,
    ) {
        return Err(WorkspaceError);
    }
    let mut hash = Sha256::new();
    framed(&mut hash, FORMAT)?;
    for (path, entry) in first {
        if entry.kind == GIT_POINTER {
            continue;
        }
        framed(&mut hash, path.as_bytes())?;
        hash.update([entry.kind]);
        hash.update(u64::from(entry.stat.st_mode & 0o777).to_be_bytes());
        match entry.kind {
            REGULAR => {
                hash.update(
                    u64::try_from(entry.stat.st_size)
                        .map_err(|_| WorkspaceError)?
                        .to_be_bytes(),
                );
                framed(&mut hash, &entry.content.ok_or(WorkspaceError)?)?;
            }
            LINK => framed(
                &mut hash,
                entry.target.as_deref().ok_or(WorkspaceError)?.as_bytes(),
            )?,
            DIRECTORY => {}
            _ => return Err(WorkspaceError),
        }
    }
    ActorId::new(hex::encode(hash.finalize())).map_err(|_| WorkspaceError)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};
    fn tree() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".git"), "gitdir: fixture-pointer").unwrap();
        root
    }
    fn hash(root: &Path) -> ActorId {
        digest(root, || {}).unwrap()
    }
    #[test]
    fn dirty_ignored_untracked_binary_paths_modes_and_empty_directories_are_content() {
        let root = tree();
        std::fs::write(root.path().join("tracked"), b"old").unwrap();
        std::fs::write(root.path().join(".gitignore"), "ignored").unwrap();
        let original = hash(root.path());
        std::fs::write(root.path().join("tracked"), b"new").unwrap();
        let dirty = hash(root.path());
        assert_ne!(original, dirty);
        std::fs::write(root.path().join("ignored"), [0, 255, 128]).unwrap();
        let ignored = hash(root.path());
        assert_ne!(dirty, ignored);
        std::fs::rename(root.path().join("ignored"), root.path().join("untracked")).unwrap();
        let renamed = hash(root.path());
        assert_ne!(ignored, renamed);
        std::fs::set_permissions(
            root.path().join("untracked"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let executable = hash(root.path());
        assert_ne!(renamed, executable);
        std::fs::create_dir(root.path().join("empty")).unwrap();
        assert_ne!(executable, hash(root.path()));
        // Git bookkeeping is not inspected source content.
        let stable = hash(root.path());
        std::fs::write(
            root.path().join(".git"),
            "gitdir: changed-bookkeeping-pointer",
        )
        .unwrap();
        assert_eq!(stable, hash(root.path()));
    }
    #[test]
    fn enumeration_order_and_metadata_touch_do_not_change_identical_content() {
        let a = tree();
        let b = tree();
        for name in ["a", "b"] {
            std::fs::write(a.path().join(name), name).unwrap();
        }
        for name in ["b", "a"] {
            std::fs::write(b.path().join(name), name).unwrap();
        }
        assert_eq!(hash(a.path()), hash(b.path()));
        let first = hash(a.path());
        std::fs::write(a.path().join("a"), "a").unwrap();
        assert_eq!(first, hash(a.path()));
    }
    #[test]
    fn contained_relative_absolute_and_directory_links_bind_targets_and_link_text() {
        let root = tree();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("dir/file"), "inside").unwrap();
        symlink("dir/file", root.path().join("relative")).unwrap();
        symlink(root.path().join("dir/file"), root.path().join("absolute")).unwrap();
        symlink("dir", root.path().join("directory")).unwrap();
        symlink("relative", root.path().join("chain")).unwrap();
        symlink(
            "directory/../directory/file",
            root.path().join("repeated-link"),
        )
        .unwrap();
        let first = hash(root.path());
        std::fs::write(root.path().join("dir/file"), "new content").unwrap();
        assert_ne!(first, hash(root.path()));
        let before = hash(root.path());
        std::fs::remove_file(root.path().join("relative")).unwrap();
        symlink("dir/./file", root.path().join("relative")).unwrap();
        assert_ne!(before, hash(root.path()));
    }
    #[test]
    fn escaping_cyclic_dangling_and_private_metadata_links_fail_closed() {
        for target in [
            "../outside",
            "/etc/passwd",
            ".ironloom/private",
            ".git",
            "missing",
            "link",
        ] {
            let root = tree();
            symlink(target, root.path().join("link")).unwrap();
            assert!(digest(root.path(), || {}).is_err(), "target {target}");
        }
        let root = tree();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        symlink("..", root.path().join("dir/up")).unwrap();
        assert!(digest(root.path(), || {}).is_err());
        // Resolve parent traversal AFTER expanding intermediate symlinks, like the filesystem.
        let root = tree();
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        std::fs::write(root.path().join("target"), "inside").unwrap();
        symlink("a", root.path().join("shallow")).unwrap();
        symlink("shallow/../../target", root.path().join("escape")).unwrap();
        assert!(digest(root.path(), || {}).is_err());
    }
    #[test]
    fn hardlinks_private_directories_and_fifos_are_unavailable() {
        let root = tree();
        std::fs::write(root.path().join("file"), "source").unwrap();
        std::fs::hard_link(root.path().join("file"), root.path().join("alias")).unwrap();
        assert!(digest(root.path(), || {}).is_err());
        let root = tree();
        std::fs::create_dir(root.path().join(".ironloom")).unwrap();
        assert!(digest(root.path(), || {}).is_err());
        let root = tree();
        nix::unistd::mkfifo(&root.path().join("pipe"), Mode::S_IRUSR).unwrap();
        assert!(digest(root.path(), || {}).is_err());
    }
    // macOS file systems refuse to create a name that is not UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn names_that_are_not_utf8_are_unavailable() {
        let root = tree();
        std::fs::write(
            root.path().join(std::ffi::OsStr::from_bytes(b"bad\xff")),
            "source",
        )
        .unwrap();
        assert!(digest(root.path(), || {}).is_err());
    }
    #[test]
    fn mutation_addition_link_replacement_or_root_replacement_during_capture_denies() {
        for change in 0..4 {
            let root = tree();
            std::fs::write(root.path().join("file"), "original").unwrap();
            let result = digest(root.path(), || match change {
                0 => std::fs::write(root.path().join("file"), "changed length").unwrap(),
                1 => std::fs::write(root.path().join("added"), "new").unwrap(),
                2 => {
                    std::fs::remove_file(root.path().join("file")).unwrap();
                    symlink(".git", root.path().join("file")).unwrap();
                }
                _ => {
                    let moved = root.path().with_extension("moved");
                    std::fs::rename(root.path(), &moved).unwrap();
                    std::fs::create_dir(root.path()).unwrap();
                    std::fs::remove_dir_all(moved).unwrap();
                }
            });
            assert!(result.is_err(), "change {change}");
        }
    }
}
