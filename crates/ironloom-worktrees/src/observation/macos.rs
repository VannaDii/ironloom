use super::{SourceFinish, WorkspaceError};
use nix::{
    fcntl::{FcntlArg, FdFlag, fcntl},
    sys::{
        event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue},
        time::TimeSpec,
    },
};
use std::{
    fs::File,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::Path,
    time::Instant,
};

const MUTATIONS: FilterFlag = FilterFlag::NOTE_WRITE
    .union(FilterFlag::NOTE_EXTEND)
    .union(FilterFlag::NOTE_ATTRIB)
    .union(FilterFlag::NOTE_LINK)
    .union(FilterFlag::NOTE_RENAME)
    .union(FilterFlag::NOTE_DELETE)
    .union(FilterFlag::NOTE_REVOKE);
const CANCEL: isize = 1;

pub(super) struct Observation {
    queue: Kqueue,
    cancel: UnixStream,
    files: Vec<File>,
}

impl Observation {
    pub(super) fn new(cancel: UnixStream, deadline: Instant) -> Result<Self, WorkspaceError> {
        if Instant::now() >= deadline {
            return Err(WorkspaceError);
        }
        let queue = Kqueue::new().map_err(|_| WorkspaceError)?;
        fcntl(&queue, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(|_| WorkspaceError)?;
        let result = Self {
            queue,
            cancel,
            files: Vec::new(),
        };
        result.add(KEvent::new(
            result.cancel.as_raw_fd() as _,
            EventFilter::EVFILT_READ,
            EvFlags::EV_ADD | EvFlags::EV_RECEIPT,
            FilterFlag::empty(),
            0,
            CANCEL,
        ))?;
        Ok(result)
    }

    fn add(&self, event: KEvent) -> Result<(), WorkspaceError> {
        let mut receipt = [event];
        let count = self
            .queue
            .kevent(
                &[event],
                &mut receipt,
                Some(*TimeSpec::from_duration(std::time::Duration::ZERO).as_ref()),
            )
            .map_err(|_| WorkspaceError)?;
        if count != 1 || !receipt[0].flags().contains(EvFlags::EV_ERROR) || receipt[0].data() != 0 {
            return Err(WorkspaceError);
        }
        Ok(())
    }

    pub(super) fn anchor(&mut self, file: &File) -> Result<(), WorkspaceError> {
        self.add(KEvent::new(
            file.as_raw_fd() as _,
            EventFilter::EVFILT_VNODE,
            EvFlags::EV_ADD | EvFlags::EV_RECEIPT,
            FilterFlag::NOTE_RENAME | FilterFlag::NOTE_DELETE | FilterFlag::NOTE_REVOKE,
            0,
            0,
        ))
    }

    pub(super) fn watch(
        &mut self,
        _path: &Path,
        file: &File,
        _parent: bool,
        _root: &Path,
    ) -> Result<(), WorkspaceError> {
        self.add(KEvent::new(
            file.as_raw_fd() as _,
            EventFilter::EVFILT_VNODE,
            EvFlags::EV_ADD | EvFlags::EV_RECEIPT,
            MUTATIONS,
            0,
            0,
        ))?;
        Ok(())
    }

    pub(super) fn retain(&mut self, file: File) {
        self.files.push(file);
    }

    pub(super) fn wait(self, deadline: Instant) -> Result<SourceFinish, WorkspaceError> {
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .ok_or(WorkspaceError)?;
        // One cancel registration plus at least one queued vnode/error event can be returned
        // together, so cancellation cannot hide an already queued source notification.
        let mut events = [KEvent::new(
            0,
            EventFilter::EVFILT_USER,
            EvFlags::empty(),
            FilterFlag::empty(),
            0,
            0,
        ); 2];
        let count = self
            .queue
            .kevent(
                &[],
                &mut events,
                Some(*TimeSpec::from_duration(timeout).as_ref()),
            )
            .map_err(|_| WorkspaceError)?;
        if count == 0
            || events[..count]
                .iter()
                .any(|event| event.flags().contains(EvFlags::EV_ERROR))
        {
            return Err(WorkspaceError);
        }
        // Parent vnode writes conservatively invalidate: kqueue supplies no child filename.
        if events[..count].iter().any(|event| event.udata() != CANCEL) {
            Ok(SourceFinish::Changed)
        } else {
            Ok(SourceFinish::Cancelled)
        }
    }
}
