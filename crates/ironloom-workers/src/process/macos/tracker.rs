//! Event-driven best-effort tracking of descendants of the original command.
//! Child discovery is limited to known parents; this never proves complete membership.
use super::{Identity, identity};
use crate::sandbox::SandboxError;
use ironloom_core::Counter;
use ironloom_observability::telemetry::TARGET;
use libproc::processes::{ProcFilter, pids_by_type};
use libproc::{bsd_info::BSDInfo, proc_pid::pidinfo};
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
const REGISTER: &str = "register for process events";
const WAIT: &str = "wait for process events";
const CLOSE: &str = "end the wait for process events";
const IDENTIFY_PARENT: &str = "identify a parent process";
const IDENTIFY_CHILD: &str = "identify a child process";

/// One failed check with the kernel's answer. The saved record keeps only a general kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CheckFailed {
    check: &'static str,
    answer: Errno,
}
impl CheckFailed {
    fn new(check: &'static str, answer: Errno) -> Self {
        Self { check, answer }
    }
    /// Uses the answer to the system call that failed just before this.
    fn last(check: &'static str) -> Self {
        Self::new(check, Errno::last())
    }
    /// Writes the real reason to the log and returns the redacted failure.
    pub(crate) fn log(self) -> SandboxError {
        tracing::warn!(
            target: TARGET,
            check = self.check,
            errno = self.answer as i32,
            answer = self.answer.desc(),
            "command process check failed"
        );
        SandboxError
    }
}

pub(crate) struct Tracker {
    queue: Arc<Kqueue>,
    pending: Option<JoinHandle<Result<Vec<KEvent>, CheckFailed>>>,
    #[cfg(test)]
    fail_discovery: bool,
    live: BTreeMap<u32, Identity>,
    /// Birth times of children that have exited. Until their parent collects them, the kernel
    /// still lists them, and each may be reported only once.
    ended: BTreeMap<u32, Counter>,
}
impl Tracker {
    pub(crate) fn new(originals: &[Identity]) -> Result<Self, CheckFailed> {
        let queue =
            Kqueue::new().map_err(|answer| CheckFailed::new("create the event queue", answer))?;
        let mut tracker = Self {
            queue: Arc::new(queue),
            pending: None,
            #[cfg(test)]
            fail_discovery: false,
            live: BTreeMap::new(),
            ended: BTreeMap::new(),
        };
        for original in originals {
            tracker.observe(original.clone())?;
        }
        Ok(tracker)
    }
    pub(crate) fn observe(&mut self, original: Identity) -> Result<(), CheckFailed> {
        if self.register(original)? {
            Ok(())
        } else {
            Err(CheckFailed::new("match an original process", Errno::ESRCH))
        }
    }
    fn register(&mut self, original: Identity) -> Result<bool, CheckFailed> {
        if let Some(saved) = self.live.get(&original.pid) {
            return if saved == &original {
                Ok(true)
            } else {
                Ok(false)
            };
        }
        match checked_identity(original.pid, "identify a process to register") {
            Ok(actual) if actual == original => {}
            Ok(_) => return Ok(false),
            Err(_) if exited(original.pid) => return Ok(false),
            Err(error) => return Err(error),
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
            .map_err(|answer| CheckFailed::new(REGISTER, answer))?;
        if count != 1 || !receipt[0].flags().contains(EvFlags::EV_ERROR) || receipt[0].data() != 0 {
            return Err(CheckFailed::new(REGISTER, event_answer(&receipt[0])));
        }
        let checked = checked_identity(original.pid, "identify a registered process");
        if checked.as_ref() != Ok(&original) {
            let remove = KEvent::new(
                original.pid as _,
                EventFilter::EVFILT_PROC,
                EvFlags::EV_DELETE,
                FilterFlag::empty(),
                0,
                0,
            );
            match self.queue.kevent(
                &[remove],
                &mut [],
                Some(*TimeSpec::from_duration(std::time::Duration::ZERO).as_ref()),
            ) {
                Ok(_) | Err(Errno::ENOENT) => {}
                Err(answer) => return Err(CheckFailed::new("remove a registration", answer)),
            }
            return match checked {
                Ok(_) => Ok(false),
                Err(_) if exited(original.pid) => Ok(false),
                Err(error) => Err(error),
            };
        }
        self.live.insert(original.pid, original);
        Ok(true)
    }
    pub(crate) fn discover(&mut self, parent: u32) -> Result<(), CheckFailed> {
        let mut parents = VecDeque::from([parent]);
        while let Some(parent) = parents.pop_front() {
            let saved = self
                .live
                .get(&parent)
                .cloned()
                .ok_or(CheckFailed::new("find a tracked parent", Errno::ESRCH))?;
            match checked_identity(parent, IDENTIFY_PARENT) {
                Ok(actual) if actual == saved => {}
                Ok(_) => continue,
                Err(_) if exited(parent) => continue,
                Err(error) => return Err(error),
            }
            // libproc uses errno to distinguish an empty list from failure,
            // but does not reset stale errno itself. Keep genuine call errors intact.
            Errno::clear();
            let children = pids_by_type(ProcFilter::ByParentProcess { ppid: parent })
                .map_err(|_| CheckFailed::last("list child processes"))?;
            match checked_identity(parent, IDENTIFY_PARENT) {
                Ok(actual) if actual == saved => {}
                Ok(_) => continue,
                Err(_) if exited(parent) => continue,
                Err(error) => return Err(error),
            }
            for pid in children {
                if self.live.contains_key(&pid) {
                    continue;
                }
                let tracked = match attributed_child(pid, &saved) {
                    Ok(Some(observed)) => self.register(observed),
                    Ok(None) => Ok(false),
                    Err(error) => Err(error),
                };
                if self.settle_child(pid, tracked)? {
                    parents.push_back(pid);
                }
            }
        }
        Ok(())
    }
    /// A child may exit between any two checks. That is normal and never a failure to observe.
    fn settle_child(
        &mut self,
        pid: u32,
        tracked: Result<bool, CheckFailed>,
    ) -> Result<bool, CheckFailed> {
        if tracked != Ok(true) && exited(pid) {
            self.note_untracked(pid);
            return Ok(false);
        }
        tracked
    }
    /// The process group stop still reaches this child's own children, unless they left the group.
    fn note_untracked(&mut self, pid: u32) {
        let birth = identity(pid).ok().map(|child| child.start);
        if self
            .ended
            .get(&pid)
            .is_some_and(|ended| birth.is_none_or(|birth| birth == *ended))
        {
            return;
        }
        if let Some(birth) = birth {
            self.ended.insert(pid, birth);
        }
        tracing::warn!(
            target: TARGET,
            child_pid = pid,
            "command child exited before it could be tracked; a process it started may still run"
        );
    }
    pub(crate) fn has_escaped(&self, group: u32) -> Result<bool, CheckFailed> {
        for saved in self.live.values() {
            match checked_identity(saved.pid, "identify a tracked process") {
                Ok(actual) if actual == *saved => {
                    let pid = native_pid(saved.pid)?;
                    match nix::unistd::getpgid(Some(pid)) {
                        Ok(actual_group) if actual_group.as_raw() as u32 != group => {
                            return Ok(true);
                        }
                        Ok(_) | Err(Errno::ESRCH) => {}
                        Err(answer) => {
                            return Err(CheckFailed::new("read a process group", answer));
                        }
                    }
                }
                Ok(_) => {} // Original exit event may still be queued; never adopt replacement.
                Err(_) if exited(saved.pid) => {}
                Err(error) => return Err(error),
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
    #[cfg(test)]
    pub(crate) fn fail_next_discovery(&mut self) {
        self.fail_discovery = true;
    }
    pub(crate) async fn next(&mut self) -> Result<(), CheckFailed> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_discovery) {
            return Err(CheckFailed::new("injected test failure", Errno::EIO));
        }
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
                    .map_err(|answer| CheckFailed::new(WAIT, answer))?;
                Ok(events[..count].to_vec())
            }));
        }
        let result = self
            .pending
            .as_mut()
            .ok_or(CheckFailed::new(WAIT, Errno::ECHILD))?
            .await;
        // Keep the original live handle across cancelled select polls, but never
        // poll a completed JoinHandle again after either kind of failure.
        self.pending.take();
        let events = result.map_err(|_| CheckFailed::new(WAIT, Errno::ECANCELED))??;
        let mut failed = None;
        for event in events {
            if event.flags().contains(EvFlags::EV_ERROR) {
                failed.get_or_insert(CheckFailed::new(WAIT, event_answer(&event)));
                continue;
            }
            let pid =
                u32::try_from(event.ident()).map_err(|_| CheckFailed::new(WAIT, Errno::ERANGE))?;
            if !self.live.contains_key(&pid) {
                // A registration rejected by its postcheck can already have a
                // queued event. It grants no ownership of the current PID.
                continue;
            }
            // Consume fork/exec facts before a coalesced exit. Discovery is best effort.
            if event
                .fflags()
                .intersects(FilterFlag::NOTE_FORK | FilterFlag::NOTE_EXEC)
                && let Err(error) = self.discover(pid)
            {
                failed.get_or_insert(error);
            }
            if event.fflags().contains(FilterFlag::NOTE_EXIT)
                && let Some(original) = self.live.remove(&pid)
            {
                self.ended.insert(pid, original.start);
            }
        }
        failed.map_or(Ok(()), Err)
    }
    pub(crate) async fn close(&mut self) -> Result<(), CheckFailed> {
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
                .map_err(|answer| CheckFailed::new(CLOSE, answer))?;
            let _ = task
                .await
                .map_err(|_| CheckFailed::new(CLOSE, Errno::ECANCELED))??;
        }
        Ok(())
    }
}
fn attributed_child(pid: u32, parent: &Identity) -> Result<Option<Identity>, CheckFailed> {
    match checked_identity(parent.pid, IDENTIFY_PARENT) {
        Ok(actual) if actual == *parent => {}
        Ok(_) => return Ok(None),
        Err(_) if exited(parent.pid) => return Ok(None),
        Err(error) => return Err(error),
    }
    let observed = match checked_identity(pid, IDENTIFY_CHILD) {
        Ok(value) => value,
        Err(_) if exited(pid) => return Ok(None),
        Err(error) => return Err(error),
    };
    let info = match process_information(pid) {
        Ok(info) => info,
        Err(_) if exited(pid) => return Ok(None),
        Err(error) => return Err(error),
    };
    if info.pbi_ppid != parent.pid || observed.boot != parent.boot {
        return Ok(None);
    }
    match (
        checked_identity(parent.pid, IDENTIFY_PARENT),
        checked_identity(pid, IDENTIFY_CHILD),
    ) {
        (Ok(actual_parent), Ok(actual_child))
            if actual_parent == *parent && actual_child == observed =>
        {
            Ok(Some(observed))
        }
        (Ok(_), Ok(_)) => Ok(None),
        _ if exited(parent.pid) || exited(pid) => Ok(None),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}
fn checked_identity(pid: u32, check: &'static str) -> Result<Identity, CheckFailed> {
    Errno::clear();
    identity(pid).map_err(|_| CheckFailed::last(check))
}
fn process_information(pid: u32) -> Result<BSDInfo, CheckFailed> {
    let pid = native_pid(pid)?;
    Errno::clear();
    pidinfo::<BSDInfo>(pid.as_raw(), 0).map_err(|_| CheckFailed::last("read process information"))
}
fn native_pid(pid: u32) -> Result<Pid, CheckFailed> {
    i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .map(Pid::from_raw)
        .ok_or(CheckFailed::new("read a process ID", Errno::EINVAL))
}
/// The kernel puts its answer to one event request in that event's data.
fn event_answer(event: &KEvent) -> Errno {
    i32::try_from(event.data()).map_or(Errno::UnknownErrno, Errno::from_raw)
}
/// True only when the kernel says this process no longer runs. An exited child that its parent has
/// not collected still accepts `kill`, but the kernel has no process information for it.
fn exited(pid: u32) -> bool {
    native_pid(pid).is_ok_and(|native| kill(native, None) == Err(Errno::ESRCH))
        || process_information(pid).is_err_and(|error| error.answer == Errno::ESRCH)
}

#[cfg(test)]
pub(crate) mod tests {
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
    /// Sends each line the service would write to its log to the returned receiver.
    pub(crate) fn captured_log() -> (
        tracing::Dispatch,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        struct Lines(tokio::sync::mpsc::UnboundedSender<String>);
        impl Write for Lines {
            fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.send(String::from_utf8_lossy(line).into_owned());
                Ok(line.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (sender, lines) = tokio::sync::mpsc::unbounded_channel();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || Lines(sender.clone()))
            .finish();
        (tracing::Dispatch::new(subscriber), lines)
    }
    #[tokio::test]
    async fn an_exited_child_its_parent_has_not_collected_is_no_failure() {
        let script = "$|=1; alarm 20; read(STDIN,my $b,1)==1 or die; my $pid=fork(); \
            defined($pid) or die; if(!$pid){ read(STDIN,$b,1); exit 7; } \
            $SIG{USR1}=sub { waitpid($pid,0); print \"collected\\n\"; exit 0; }; print \"$pid\\n\"; \
            sleep 20 while 1;";
        let mut root = Owned(
            Command::new("/usr/bin/perl")
                .args(["-e", script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let original = identity(root.0.id()).unwrap();
        let mut tracker = Tracker::new(std::slice::from_ref(&original)).unwrap();
        let mut input = root.0.stdin.take().unwrap();
        input.write_all(b"s").unwrap();
        let mut output = std::io::BufReader::new(root.0.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let pid: u32 = line.trim().parse().unwrap();
        let child = identity(pid).unwrap();
        let exit = super::super::ExitObservation::new(&child).unwrap();
        input.write_all(b"x").unwrap();
        exit.wait_blocking(Some(LIMIT)).unwrap();
        assert_eq!(
            kill(native_pid(pid).unwrap(), None),
            Ok(()),
            "the parent still holds its exited child"
        );
        assert!(exited(pid));

        let (log, mut lines) = captured_log();
        let guard = tracing::dispatcher::set_default(&log);
        tokio::time::timeout(LIMIT, tracker.next())
            .await
            .unwrap()
            .unwrap();
        tracker.discover(original.pid).unwrap();
        let refused = tracker.register(child.clone());
        assert_eq!(
            refused,
            Err(CheckFailed::new(REGISTER, Errno::ESRCH)),
            "the kernel refuses events for an exited process"
        );
        assert_eq!(tracker.settle_child(pid, refused), Ok(false));
        drop(guard);
        let line = lines.try_recv().unwrap();
        assert!(line.contains("exited before it could be tracked"), "{line}");
        assert!(line.contains(&format!("child_pid={pid}")), "{line}");
        assert!(lines.try_recv().is_err(), "each child is reported once");
        assert_eq!(
            tracker.live,
            BTreeMap::from([(original.pid, original.clone())])
        );
        assert_eq!(tracker.ended, BTreeMap::from([(pid, child.start)]));

        let failure = CheckFailed::new(IDENTIFY_CHILD, Errno::EPERM);
        assert_eq!(
            tracker.settle_child(original.pid, Err(failure)),
            Err(failure),
            "a failed check on a running process is still a failure"
        );
        assert_eq!(
            Tracker::new(std::slice::from_ref(&child)).err(),
            Some(CheckFailed::new(REGISTER, Errno::ESRCH)),
            "an original process must be running"
        );
        kill(
            native_pid(original.pid).unwrap(),
            nix::sys::signal::Signal::SIGUSR1,
        )
        .unwrap();
        line_is(&mut output, "collected\n");
        root.0.wait().unwrap();
        tokio::time::timeout(LIMIT, tracker.next())
            .await
            .unwrap()
            .unwrap();
        assert!(tracker.is_empty());
        tracker.close().await.unwrap();
    }
    fn line_is(output: &mut impl BufRead, expected: &str) {
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, expected);
    }
    #[tokio::test]
    async fn completed_wait_error_and_cancelled_wait_preserve_the_next_known_exit() {
        let mut original = Owned(
            Command::new("/bin/sh")
                .args(["-c", "read release"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let root = identity(original.0.id()).unwrap();
        let mut tracker = Tracker::new(std::slice::from_ref(&root)).unwrap();
        tracker.pending = Some(tokio::spawn(async {
            Err(CheckFailed::new(WAIT, Errno::EIO))
        }));
        assert!(tracker.next().await.is_err());
        assert!(
            tracker.pending.is_none(),
            "a completed failed handle must never be polled twice"
        );
        tokio::select! {
            biased;
            result = tracker.next() => panic!("live original has no exit event: {result:?}"),
            () = std::future::ready(()) => {},
        }
        assert!(
            tracker.pending.is_some(),
            "cancelling a select poll retains the original live wait"
        );
        original
            .0
            .stdin
            .take()
            .unwrap()
            .write_all(b"done\n")
            .unwrap();
        original.0.wait().unwrap();
        tokio::time::timeout(LIMIT, async {
            while !tracker.is_empty() {
                tracker.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(tracker.is_empty());
        tracker.close().await.unwrap();
    }
    #[tokio::test]
    async fn childless_original_discovery_does_not_inherit_unrelated_stale_errno() {
        let mut original = Owned(
            Command::new("/bin/sh")
                .args(["-c", "read release"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let root = identity(original.0.id()).unwrap();
        let mut tracker = Tracker::new(std::slice::from_ref(&root)).unwrap();
        Errno::EAGAIN.set();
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
        tracker.close().await.unwrap();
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
        assert_eq!(
            attributed_child(unrelated.0.id(), &root).unwrap(),
            None,
            "a stale parent-filter PID must not adopt an unrelated current child"
        );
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
                    "read launch; /usr/bin/head -n 1 \"$1\" >/dev/null & printf '%s\\n' \"$!\"; wait",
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
            // The child waits for a line. macOS can lose the end-of-stream signal of a named pipe.
            std::fs::write(fifo, "\n").unwrap();
        });
        tokio::time::timeout(LIMIT, writer).await.unwrap().unwrap();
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
