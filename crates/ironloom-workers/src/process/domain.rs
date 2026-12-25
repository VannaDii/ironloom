//! Linux `/proc` observation identity; this records a view, never process absence or authority.
use ironloom_core::{ActorId, Counter};
use std::{io::Read, os::unix::fs::MetadataExt};

const SELF_STAT: &str = "/proc/self/stat";
const INIT_STAT: &str = "/proc/1/stat";
const SELF_NAMESPACE: &str = "/proc/self/ns/pid";
const SELF_STATUS: &str = "/proc/self/status";
const VIEW_PIDS: &str = "NSpid:";
const INIT_PID: u32 = 1;
const MAX_STAT_BYTES: u64 = 4096;
/// The status file also lists every supplementary group, so it needs more room than a stat line.
const MAX_STATUS_BYTES: u64 = 65_536;

/// Original kernel and PID-view facts needed before comparing observations across service runs.
/// Equality identifies the observed view only. It does not prove that any process is absent,
/// authorize signals, or establish that another process can be observed through this view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservationDomain {
    /// Kernel boot identity shared with original process boot/start identities.
    pub boot: ActorId,
    /// Filesystem device of this observed PID namespace handle.
    pub pid_namespace_device: u64,
    /// Namespace inode, compared together with its device and original kernel boot.
    pub pid_namespace_inode: u64,
    /// Start ticks of PID 1 in this exact view, preventing namespace-init replacement assumptions.
    /// Zero is a real value: outside a container, PID 1 starts with the kernel itself.
    pub init_start: Counter,
}
/// A consistent original process view, or an explicitly unavailable/unsupported observation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Observation {
    /// Repeated observations agree and `/proc` represents the observer's actual PID namespace.
    Known(ObservationDomain),
    /// Missing, malformed, mismounted, changing or unsupported facts cannot identify this view.
    Unknown,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Namespace {
    device: u64,
    inode: u64,
}
#[derive(Clone, Debug, Eq, PartialEq)]
struct Sample {
    domain: ObservationDomain,
    self_pid: u32,
    self_start: Counter,
}
fn stat_start(stat: &str, expected_pid: u32) -> Option<Counter> {
    let (pid, _) = stat.split_once(" (")?;
    if expected_pid == 0 || pid.parse::<u32>().ok()? != expected_pid {
        return None;
    }
    super::start_ticks(stat).ok()
}
/// PID 1 of a whole machine starts at tick zero, so only its start may be zero.
fn init_start(stat: &str) -> Option<Counter> {
    let (pid, _) = stat.split_once(" (")?;
    if pid.parse::<u32>().ok()? != INIT_PID {
        return None;
    }
    super::raw_start_ticks(stat).ok().map(Counter::new)
}
/// The kernel lists this process's PID in every namespace from the one `/proc` shows down to its
/// own. Exactly one number, equal to the actual PID, means `/proc` shows this process's own view.
/// Unlike PID 1's namespace handle, a normal user may read this when PID 1 belongs to root.
fn shows_own_view(status: &str, actual_pid: u32) -> bool {
    let mut lines = status
        .lines()
        .filter_map(|line| line.strip_prefix(VIEW_PIDS));
    let (Some(pids), None) = (lines.next(), lines.next()) else {
        return false;
    };
    let mut pids = pids.split_whitespace().map(str::parse::<u32>);
    matches!((pids.next(), pids.next()), (Some(Ok(pid)), None) if pid == actual_pid)
}
fn snapshot(
    boot: ActorId,
    actual_pid: u32,
    self_stat: &str,
    init_stat: &str,
    self_status: &str,
    namespace: Namespace,
) -> Option<Sample> {
    if !shows_own_view(self_status, actual_pid) || namespace.inode == 0 {
        return None;
    }
    Some(Sample {
        domain: ObservationDomain {
            boot,
            pid_namespace_device: namespace.device,
            pid_namespace_inode: namespace.inode,
            init_start: init_start(init_stat)?,
        },
        self_pid: actual_pid,
        self_start: stat_start(self_stat, actual_pid)?,
    })
}
fn namespace(path: &str) -> Option<Namespace> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(Namespace {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}
fn bounded_text(path: &str, limit: u64) -> Option<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    String::from_utf8(bytes).ok()
}
fn sample() -> Option<Sample> {
    snapshot(
        super::boot_identity().ok()?,
        std::process::id(),
        &bounded_text(SELF_STAT, MAX_STAT_BYTES)?,
        &bounded_text(INIT_STAT, MAX_STAT_BYTES)?,
        &bounded_text(SELF_STATUS, MAX_STATUS_BYTES)?,
        namespace(SELF_NAMESPACE)?,
    )
}
fn consistent(
    first: Option<Sample>,
    second: Option<Sample>,
    final_boot: Option<ActorId>,
) -> Observation {
    match (first, second, final_boot) {
        (Some(first), Some(second), Some(boot))
            if first == second && second.domain.boot == boot =>
        {
            Observation::Known(second.domain)
        }
        _ => Observation::Unknown,
    }
}
/// Captures only this observer's current Linux process view, with bounded `/proc` reads.
/// `/proc` must show exactly this process's own PID namespace, and actual self PID/start, namespace
/// device/inode, PID-1 start and boot must agree across repeated observations. A differently mounted or inaccessible `/proc` returns Unknown.
/// Callers retain these facts with original identities; this function never interprets a missing
/// PID, discovers devices, enters a namespace, or grants permission to reconcile another owner.
pub fn observe() -> Observation {
    consistent(sample(), sample(), super::boot_identity().ok())
}

#[cfg(test)]
mod tests;
