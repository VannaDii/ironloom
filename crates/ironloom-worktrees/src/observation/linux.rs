use super::{SourceFinish, WorkspaceError};
use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor},
};
use std::{
    ffi::OsString,
    fs::File,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    path::Path,
    time::Instant,
};

const MUTATIONS: AddWatchFlags = AddWatchFlags::IN_MODIFY
    .union(AddWatchFlags::IN_ATTRIB)
    .union(AddWatchFlags::IN_CREATE)
    .union(AddWatchFlags::IN_DELETE)
    .union(AddWatchFlags::IN_MOVED_FROM)
    .union(AddWatchFlags::IN_MOVED_TO)
    .union(AddWatchFlags::IN_DELETE_SELF)
    .union(AddWatchFlags::IN_MOVE_SELF);
const LOST: AddWatchFlags = AddWatchFlags::IN_Q_OVERFLOW
    .union(AddWatchFlags::IN_UNMOUNT)
    .union(AddWatchFlags::IN_IGNORED);

pub(super) struct Observation {
    source: Inotify,
    cancel: UnixStream,
    parent: Option<(WatchDescriptor, OsString)>,
    files: Vec<File>,
}

impl Observation {
    pub(super) fn new(cancel: UnixStream, deadline: Instant) -> Result<Self, WorkspaceError> {
        timeout(deadline)?;
        Ok(Self {
            source: Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)
                .map_err(|_| WorkspaceError)?,
            cancel,
            parent: None,
            files: Vec::new(),
        })
    }

    pub(super) fn anchor(&mut self, file: &File) -> Result<(), WorkspaceError> {
        // Ancestors supply only their own identity changes, never global subtree activity.
        self.source
            .add_watch(
                &format!("/proc/self/fd/{}", file.as_raw_fd())[..],
                AddWatchFlags::IN_MOVE_SELF | AddWatchFlags::IN_DELETE_SELF,
            )
            .map_err(|_| WorkspaceError)?;
        Ok(())
    }

    pub(super) fn watch(
        &mut self,
        _path: &Path,
        file: &File,
        parent: bool,
        root: &Path,
    ) -> Result<(), WorkspaceError> {
        let watch = self
            .source
            .add_watch(
                &format!("/proc/self/fd/{}", file.as_raw_fd())[..],
                MUTATIONS,
            )
            .map_err(|_| WorkspaceError)?;
        // The kernel fd alias names our retained original object, not a raceable source path.
        // Missing /proc support denies setup; there is no pathname fallback.
        if parent {
            self.parent = Some((
                watch,
                root.file_name().ok_or(WorkspaceError)?.to_os_string(),
            ));
        }
        Ok(())
    }

    pub(super) fn retain(&mut self, file: File) {
        self.files.push(file);
    }

    pub(super) fn wait(self, deadline: Instant) -> Result<SourceFinish, WorkspaceError> {
        let mut finishing = false;
        loop {
            let mut descriptors = [
                PollFd::new(self.source.as_fd(), PollFlags::POLLIN),
                PollFd::new(self.cancel.as_fd(), PollFlags::POLLIN),
            ];
            // Finish consumes queued native notifications before cancellation. Unrelated sibling
            // entries may require another native read; the original absolute deadline still bounds it.
            if poll(&mut descriptors, timeout(deadline)?).map_err(|_| WorkspaceError)? == 0 {
                return Err(WorkspaceError);
            }
            let source_flags = descriptors[0].revents().ok_or(WorkspaceError)?;
            let cancel_flags = descriptors[1].revents().ok_or(WorkspaceError)?;
            if source_flags
                .intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL)
                || cancel_flags.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL)
            {
                return Err(WorkspaceError);
            }
            finishing |= cancel_flags.intersects(PollFlags::POLLIN | PollFlags::POLLHUP);
            let events = match self.source.read_events() {
                Ok(events) => events,
                Err(nix::errno::Errno::EAGAIN) if finishing => return Ok(SourceFinish::Cancelled),
                Err(_) => return Err(WorkspaceError),
            };
            if events.is_empty() {
                return Err(WorkspaceError);
            }
            for event in events {
                if event.mask.intersects(LOST) {
                    return Err(WorkspaceError);
                }
                if let Some((parent, name)) = &self.parent
                    && event.wd == *parent
                    && event.name.as_ref().is_some_and(|entry| entry != name)
                {
                    continue;
                }
                return Ok(SourceFinish::Changed);
            }
        }
    }
}

fn timeout(deadline: Instant) -> Result<PollTimeout, WorkspaceError> {
    PollTimeout::try_from(
        deadline
            .checked_duration_since(Instant::now())
            .ok_or(WorkspaceError)?,
    )
    .map_err(|_| WorkspaceError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::fs::PermissionsExt, time::Duration};

    #[test]
    fn actual_native_queue_overflow_denies_even_when_only_unrelated_parent_entries_changed() {
        let temporary = tempfile::tempdir().unwrap();
        let (owner, cancel) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut observation = Observation::new(cancel, deadline).unwrap();
        let directory = super::super::open_directory(temporary.path()).unwrap();
        observation
            .watch(
                temporary.path(),
                &directory,
                true,
                &temporary.path().join("source"),
            )
            .unwrap();
        observation.retain(directory);
        let mut unrelated = File::create(temporary.path().join("unrelated")).unwrap();
        let queue_limit: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Alternate event kinds so kernel event coalescing cannot make the queue stay empty.
        for _ in 0..=queue_limit {
            unrelated.write_all(b"x").unwrap();
            unrelated
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        // A simultaneously queued finish request must not hide the overflow error.
        drop(owner);
        let started = Instant::now();
        assert!(observation.wait(deadline).is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "overflow must deny, not wait for the deadline"
        );
    }
}
