//! One-shot original service-process observations for in-process SDK allocations only.
use super::*;
use nix::{errno::Errno, unistd::Pid};

/// Requires an actual non-nil boot-session UUID, with a stable canonical representation.
fn boot_identity(text: &str) -> Result<ActorId, ServiceError> {
    let id = uuid::Uuid::parse_str(text).map_err(|_| ServiceError::Unavailable)?;
    if id.is_nil() {
        return Err(ServiceError::Unavailable);
    }
    ActorId::new(id.to_string()).map_err(|_| ServiceError::Unavailable)
}

#[cfg(target_os = "macos")]
fn boot() -> Result<ActorId, ServiceError> {
    use sysctl::Sysctl;
    const BOOT_SESSION: &str = "kern.bootsessionuuid";
    let value = sysctl::Ctl::new(BOOT_SESSION)
        .and_then(|ctl| ctl.value())
        .map_err(|_| ServiceError::Unavailable)?;
    let sysctl::CtlValue::String(value) = value else {
        return Err(ServiceError::Unavailable);
    };
    boot_identity(&value)
}

#[cfg(target_os = "macos")]
fn birth(pid: i32) -> Result<u64, ServiceError> {
    use libproc::pid_rusage::{RUsageInfoV0, pidrusage};
    pidrusage::<RUsageInfoV0>(pid)
        .map(|value| value.ri_proc_start_abstime)
        .map_err(|_| ServiceError::Unavailable)
}

fn capture_with(
    pid: u32,
    mut read_boot: impl FnMut() -> Result<ActorId, ServiceError>,
    read_birth: impl FnOnce(i32) -> Result<u64, ServiceError>,
) -> Result<ProcessOwner, ServiceError> {
    let pid = i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or(ServiceError::Unavailable)?;
    let before = boot_identity(read_boot()?.as_str())?;
    let birth_absolute = read_birth(pid)?;
    if birth_absolute == 0 || boot_identity(read_boot()?.as_str())? != before {
        return Err(ServiceError::Unavailable);
    }
    Ok(ProcessOwner::MacSdk {
        boot_session: before,
        pid: Counter::new(pid as u64),
        birth_absolute: Counter::new(birth_absolute),
    })
}

#[cfg(target_os = "macos")]
pub(super) fn capture() -> Result<ProcessOwner, ServiceError> {
    capture_with(std::process::id(), boot, birth)
}

#[cfg(target_os = "macos")]
pub(super) fn same_boot(original: &ActorId) -> bool {
    boot().is_ok_and(|current| &current == original)
}

/// A metadata error is never an absence result. Only a separate typed ESRCH can establish
/// absence; PID reuse, zombies, denial and boot changes retain the original protection.
fn disappeared_with(
    original: &ActorId,
    pid: Counter,
    original_birth: Counter,
    mut read_boot: impl FnMut() -> Result<ActorId, ServiceError>,
    read_birth: impl FnOnce(i32) -> Result<u64, ServiceError>,
    exists: impl FnOnce(Pid) -> Result<(), Errno>,
) -> bool {
    let Ok(pid) = i32::try_from(pid.get()) else {
        return false;
    };
    if pid <= 0
        || original_birth.get() == 0
        || !read_boot().is_ok_and(|current| &current == original)
    {
        return false;
    }
    // Even a different birth remains Unknown: no process identity is adopted or signalled.
    if read_birth(pid).is_ok() {
        return false;
    }
    exists(Pid::from_raw(pid)) == Err(Errno::ESRCH)
        && read_boot().is_ok_and(|current| &current == original)
}

#[cfg(target_os = "macos")]
pub(super) fn disappeared(original: &ActorId, pid: Counter, original_birth: Counter) -> bool {
    disappeared_with(original, pid, original_birth, boot, birth, |pid| {
        nix::sys::signal::kill(pid, None)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const BOOT: &str = "48a05e28-ef18-4b59-aa12-631c7703a720";
    const OTHER_BOOT: &str = "04862417-398d-4829-8aab-2c2d0fa2e612";
    const PID: u32 = 123;
    const BIRTH: u64 = 456;

    fn boot_value() -> Result<ActorId, ServiceError> {
        boot_identity(BOOT)
    }

    #[test]
    fn capture_requires_valid_pid_birth_and_equal_boot_reads() {
        let owner = capture_with(PID, boot_value, |_| Ok(BIRTH)).unwrap();
        assert_eq!(
            owner,
            ProcessOwner::MacSdk {
                boot_session: boot_value().unwrap(),
                pid: Counter::new(u64::from(PID)),
                birth_absolute: Counter::new(BIRTH),
            }
        );
        for pid in [0, u32::MAX] {
            assert!(capture_with(pid, boot_value, |_| Ok(BIRTH)).is_err());
        }
        assert!(capture_with(PID, boot_value, |_| Ok(0)).is_err());
        assert!(capture_with(PID, boot_value, |_| Err(ServiceError::Unavailable)).is_err());
        assert!(capture_with(PID, || Err(ServiceError::Unavailable), |_| Ok(BIRTH)).is_err());
        for text in ["not-a-uuid", "", "00000000-0000-0000-0000-000000000000"] {
            assert!(boot_identity(text).is_err());
        }
        let mut reads = 0;
        assert!(
            capture_with(
                PID,
                || {
                    reads += 1;
                    boot_identity(if reads == 1 { BOOT } else { OTHER_BOOT })
                },
                |_| Ok(BIRTH)
            )
            .is_err()
        );
        assert_eq!(reads, 2);
    }

    #[test]
    fn absence_requires_typed_esrch_between_matching_boot_reads() {
        let original = boot_value().unwrap();
        for result in [
            Ok(()),
            Err(Errno::EPERM),
            Err(Errno::EACCES),
            Err(Errno::EIO),
            Err(Errno::ESRCH),
        ] {
            assert_eq!(
                disappeared_with(
                    &original,
                    Counter::new(u64::from(PID)),
                    Counter::new(BIRTH),
                    boot_value,
                    |_| Err(ServiceError::Unavailable),
                    |_| result
                ),
                result == Err(Errno::ESRCH)
            );
        }
        for observed in [BIRTH, BIRTH + 1, 0] {
            assert!(!disappeared_with(
                &original,
                Counter::new(u64::from(PID)),
                Counter::new(BIRTH),
                boot_value,
                |_| Ok(observed),
                |_| panic!("metadata success cannot establish absence")
            ));
        }
        for changed_read in [1, 2] {
            let mut reads = 0;
            assert!(!disappeared_with(
                &original,
                Counter::new(u64::from(PID)),
                Counter::new(BIRTH),
                || {
                    reads += 1;
                    boot_identity(if reads == changed_read {
                        OTHER_BOOT
                    } else {
                        BOOT
                    })
                },
                |_| Err(ServiceError::Unavailable),
                |_| Err(Errno::ESRCH)
            ));
        }
        assert!(!disappeared_with(
            &original,
            Counter::new(0),
            Counter::new(BIRTH),
            boot_value,
            |_| panic!("invalid PID"),
            |_| panic!("invalid PID")
        ));
        assert!(!disappeared_with(
            &original,
            Counter::new(u64::from(PID)),
            Counter::new(BIRTH),
            || Err(ServiceError::Unavailable),
            |_| panic!("unknown boot"),
            |_| panic!("unknown boot")
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn real_service_identity_is_stable_and_cannot_be_borrowed() {
        let original = capture().unwrap();
        super::super::require_current(&original).unwrap();
        let ProcessOwner::MacSdk {
            boot_session,
            pid,
            birth_absolute,
        } = original
        else {
            unreachable!()
        };
        assert!(!disappeared(&boot_session, pid, birth_absolute));
        for owner in [
            ProcessOwner::MacSdk {
                boot_session: boot_session.clone(),
                pid: Counter::new(pid.get() + 1),
                birth_absolute,
            },
            ProcessOwner::MacSdk {
                boot_session: boot_session.clone(),
                pid,
                birth_absolute: Counter::new(birth_absolute.get() + 1),
            },
            ProcessOwner::MacSdk {
                boot_session: boot_identity(OTHER_BOOT).unwrap(),
                pid,
                birth_absolute,
            },
        ] {
            assert!(super::super::require_current(&owner).is_err());
        }
    }
}
