//! Event-driven best-effort tracking of descendants of the original command.
//! Child discovery is limited to known parents; this never proves complete membership.
use super::{Identity, identity};
use crate::sandbox::SandboxError;
use libproc::processes::{ProcFilter, pids_by_type};
use nix::{
    errno::Errno,
    sys::{
        event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue},
        signal::kill,
        time::TimeSpec,
    },
    unistd::Pid,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};
use tokio::task::JoinHandle;

const EVENT_BATCH: usize = 32;

pub(crate) struct Tracker {
    queue: Arc<Kqueue>,
    pending: Option<JoinHandle<Result<Vec<KEvent>, SandboxError>>>,
    live: BTreeMap<u32, Identity>,
}
impl Tracker {
    pub(crate) fn new(originals: &[Identity]) -> Result<Self, SandboxError> {
        let queue = Kqueue::new().map_err(|_| SandboxError)?;
        let mut tracker = Self {
            queue: Arc::new(queue),
            pending: None,
            live: BTreeMap::new(),
        };
        for original in originals {
            tracker.register(original.clone())?;
        }
        Ok(tracker)
    }
    pub(crate) fn observe(&mut self, original: Identity) -> Result<(), SandboxError> {
        self.register(original)
    }
    fn register(&mut self, original: Identity) -> Result<(), SandboxError> {
        if let Some(saved) = self.live.get(&original.pid) {
            return if saved == &original {
                Ok(())
            } else {
                Err(SandboxError)
            };
        }
        if identity(original.pid)? != original {
            return Err(SandboxError);
        }
        let event = KEvent::new(
            original.pid as _,
            EventFilter::EVFILT_PROC,
            EvFlags::EV_ADD | EvFlags::EV_RECEIPT,
            FilterFlag::NOTE_EXIT | FilterFlag::NOTE_FORK | FilterFlag::NOTE_EXEC,
            0,
            0,
        );
        let mut receipt = [event];
        let count = self
            .queue
            .kevent(
                &[event],
                &mut receipt,
                Some(*TimeSpec::from_duration(std::time::Duration::ZERO).as_ref()),
            )
            .map_err(|_| SandboxError)?;
        if count != 1 || !receipt[0].flags().contains(EvFlags::EV_ERROR) || receipt[0].data() != 0 {
            return Err(SandboxError);
        }
        self.live.insert(original.pid, original);
        Ok(())
    }
    pub(crate) fn discover(&mut self, parent: u32) -> Result<(), SandboxError> {
        let mut parents = VecDeque::from([parent]);
        while let Some(parent) = parents.pop_front() {
            let saved = self.live.get(&parent).cloned().ok_or(SandboxError)?;
            match identity(parent) {
                Ok(actual) if actual == saved => {}
                Err(_) if gone(parent) => continue,
                _ => return Err(SandboxError),
            }
            let children = pids_by_type(ProcFilter::ByParentProcess { ppid: parent })
                .map_err(|_| SandboxError)?;
            match identity(parent) {
                Ok(actual) if actual == saved => {}
                Err(_) if gone(parent) => continue,
                _ => return Err(SandboxError),
            }
            for pid in children {
                if self.live.contains_key(&pid) {
                    continue;
                }
                let observed = match identity(pid) {
                    Ok(observed) => observed,
                    Err(_) if gone(pid) => continue,
                    Err(error) => return Err(error),
                };
                match self.register(observed) {
                    Ok(()) => parents.push_back(pid),
                    Err(_) if gone(pid) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
    pub(crate) fn has_escaped(&self, group: u32) -> Result<bool, SandboxError> {
        for saved in self.live.values() {
            match identity(saved.pid) {
                Ok(actual) if actual == *saved => {
                    let pid = Pid::from_raw(i32::try_from(saved.pid).map_err(|_| SandboxError)?);
                    match nix::unistd::getpgid(Some(pid)) {
                        Ok(actual_group) if actual_group.as_raw() as u32 != group => {
                            return Ok(true);
                        }
                        Ok(_) | Err(Errno::ESRCH) => {}
                        Err(_) => return Err(SandboxError),
                    }
                }
                Ok(_) => {} // Original exit event may still be queued; never adopt replacement.
                Err(_) if gone(saved.pid) => {}
                Err(_) => return Err(SandboxError),
            }
        }
        Ok(false)
    }
    pub(crate) fn contains(&self, original: &Identity) -> bool {
        self.live.get(&original.pid) == Some(original)
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.live.is_empty()
    }
    pub(crate) async fn next(&mut self) -> Result<(), SandboxError> {
        if self.pending.is_none() {
            let queue = self.queue.clone();
            self.pending = Some(tokio::task::spawn_blocking(move || {
                let blank = KEvent::new(
                    0,
                    EventFilter::EVFILT_PROC,
                    EvFlags::empty(),
                    FilterFlag::empty(),
                    0,
                    0,
                );
                let mut events = [blank; EVENT_BATCH];
                let count = queue
                    .kevent(&[], &mut events, None)
                    .map_err(|_| SandboxError)?;
                Ok(events[..count].to_vec())
            }));
        }
        let events = self
            .pending
            .as_mut()
            .ok_or(SandboxError)?
            .await
            .map_err(|_| SandboxError)??;
        self.pending = None;
        for event in events {
            if event.flags().contains(EvFlags::EV_ERROR) {
                return Err(SandboxError);
            }
            let pid = u32::try_from(event.ident()).map_err(|_| SandboxError)?;
            if !self.live.contains_key(&pid) {
                return Err(SandboxError);
            }
            // Consume fork/exec facts before a coalesced exit. Discovery is best effort.
            if event
                .fflags()
                .intersects(FilterFlag::NOTE_FORK | FilterFlag::NOTE_EXEC)
            {
                self.discover(pid)?;
            }
            if event.fflags().contains(FilterFlag::NOTE_EXIT) {
                self.live.remove(&pid);
            }
        }
        Ok(())
    }
    pub(crate) async fn close(&mut self) -> Result<(), SandboxError> {
        if let Some(task) = self.pending.take() {
            let wake = KEvent::new(
                0,
                EventFilter::EVFILT_USER,
                EvFlags::EV_ADD | EvFlags::EV_CLEAR,
                FilterFlag::NOTE_TRIGGER,
                0,
                0,
            );
            self.queue
                .kevent(
                    &[wake],
                    &mut [],
                    Some(*TimeSpec::from_duration(std::time::Duration::ZERO).as_ref()),
                )
                .map_err(|_| SandboxError)?;
            let _ = task.await.map_err(|_| SandboxError)??;
        }
        Ok(())
    }
}
fn gone(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .is_some_and(|pid| kill(Pid::from_raw(pid), None) == Err(Errno::ESRCH))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, Write},
        process::{Command, Stdio},
        time::Duration,
    };
    const LIMIT: Duration = Duration::from_secs(5);
    struct Owned(std::process::Child);
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    #[tokio::test]
    async fn owned_exit_events_do_not_adopt_an_unrelated_live_child() {
        let mut original = Owned(
            Command::new("/bin/sh")
                .args(["-c", "read release"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let unrelated = Owned(
            Command::new("/bin/sh")
                .args(["-c", "read release"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let root = identity(original.0.id()).unwrap();
        let mut tracker = Tracker::new(std::slice::from_ref(&root)).unwrap();
        tracker.discover(root.pid).unwrap();
        assert_eq!(tracker.live.len(), 1);
        original
            .0
            .stdin
            .take()
            .unwrap()
            .write_all(b"done\n")
            .unwrap();
        original.0.wait().unwrap();
        tokio::time::timeout(LIMIT, tracker.next())
            .await
            .unwrap()
            .unwrap();
        assert!(tracker.is_empty());
        assert!(
            identity(unrelated.0.id()).is_ok(),
            "unrelated activity is not a completion condition"
        );
        tracker.close().await.unwrap();
    }
    #[tokio::test]
    async fn forked_child_registered_before_release_remains_tracked_until_its_exit() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("child-input");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let mut root = Owned(
            Command::new("/bin/sh")
                .args([
                    "-c",
                    "read launch; /bin/cat \"$1\" >/dev/null & printf '%s\\n' \"$!\"; wait",
                    "fixture",
                    fifo.to_str().unwrap(),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let original = identity(root.0.id()).unwrap();
        let mut tracker = Tracker::new(std::slice::from_ref(&original)).unwrap();
        root.0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"launch\n")
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(root.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let child: u32 = line.trim().parse().unwrap();
        tokio::time::timeout(LIMIT, tracker.next())
            .await
            .unwrap()
            .unwrap();
        tracker.discover(original.pid).unwrap();
        assert!(tracker.live.contains_key(&child));
        let writer = tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new().write(true).open(fifo).unwrap()
        });
        drop(tokio::time::timeout(LIMIT, writer).await.unwrap().unwrap());
        root.0.wait().unwrap();
        tokio::time::timeout(LIMIT, async {
            while !tracker.is_empty() {
                tracker.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        tracker.close().await.unwrap();
    }
    #[tokio::test]
    async fn observed_child_detach_is_not_cleanup_until_its_actual_exit() {
        let script = r#"use POSIX qw(setsid); $|=1; alarm 10; read(STDIN,my $start,1)==1 or die;
pipe(my $r,my $w) or die; my $pid=fork(); defined($pid) or die;
if (!$pid) { close $w; read($r,my $gate,1)==1 or die; setsid()==$$ or die; print "detached\n"; read($r,$gate,1)==1 or die; exit 0; }
close $r; my $old=select($w); $|=1; select($old); print "$pid\n"; read(STDIN,my $next,1)==1 or die; print $w "d"; read(STDIN,$next,1)==1 or die; print $w "x"; close $w; waitpid($pid,0);"#;
        let mut root = Owned(
            Command::new("/usr/bin/perl")
                .args(["-e", script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let original = identity(root.0.id()).unwrap();
        let group = nix::unistd::getpgid(Some(Pid::from_raw(i32::try_from(original.pid).unwrap())))
            .unwrap()
            .as_raw() as u32;
        let mut tracker = Tracker::new(std::slice::from_ref(&original)).unwrap();
        root.0.stdin.as_mut().unwrap().write_all(b"s").unwrap();
        let mut output = std::io::BufReader::new(root.0.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let child: u32 = line.trim().parse().unwrap();
        tokio::time::timeout(LIMIT, tracker.next())
            .await
            .unwrap()
            .unwrap();
        tracker.discover(original.pid).unwrap();
        assert!(tracker.live.contains_key(&child));
        root.0.stdin.as_mut().unwrap().write_all(b"d").unwrap();
        line.clear();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "detached\n");
        assert!(tracker.has_escaped(group).unwrap());
        assert!(
            !tracker.is_empty(),
            "observed detach is not a cleanup receipt"
        );
        root.0.stdin.as_mut().unwrap().write_all(b"x").unwrap();
        root.0.wait().unwrap();
        tokio::time::timeout(LIMIT, async {
            while !tracker.is_empty() {
                tracker.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        tracker.close().await.unwrap();
    }
}
