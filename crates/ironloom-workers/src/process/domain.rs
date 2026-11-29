//! Linux `/proc` observation identity; this records a view, never process absence or authority.
use ironloom_core::{ActorId, Counter};
use std::{io::Read, os::unix::fs::MetadataExt};

const SELF_STAT: &str = "/proc/self/stat";
const INIT_STAT: &str = "/proc/1/stat";
const SELF_NAMESPACE: &str = "/proc/self/ns/pid";
const INIT_NAMESPACE: &str = "/proc/1/ns/pid";
const MAX_STAT_BYTES: u64 = 4096;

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
fn snapshot(
    boot: ActorId,
    actual_pid: u32,
    self_stat: &str,
    init_stat: &str,
    namespaces: [Namespace; 2],
) -> Option<Sample> {
    if namespaces[0] != namespaces[1] || namespaces[0].inode == 0 {
        return None;
    }
    Some(Sample {
        domain: ObservationDomain {
            boot,
            pid_namespace_device: namespaces[0].device,
            pid_namespace_inode: namespaces[0].inode,
            init_start: stat_start(init_stat, 1)?,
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
fn bounded_stat(path: &str) -> Option<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_STAT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_STAT_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}
fn sample() -> Option<Sample> {
    snapshot(
        super::boot_identity().ok()?,
        std::process::id(),
        &bounded_stat(SELF_STAT)?,
        &bounded_stat(INIT_STAT)?,
        [namespace(SELF_NAMESPACE)?, namespace(INIT_NAMESPACE)?],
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
/// Actual self PID/start, self/PID-1 namespace device/inode, PID-1 start and boot must agree
/// across repeated observations. A differently mounted or inaccessible `/proc` returns Unknown.
/// Callers retain these facts with original identities; this function never interprets a missing
/// PID, discovers devices, enters a namespace, or grants permission to reconcile another owner.
pub fn observe() -> Observation {
    consistent(sample(), sample(), super::boot_identity().ok())
}

#[cfg(test)]
mod tests;
