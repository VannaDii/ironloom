//! Shared bounded physical launch phases; callers retain admission, durable ownership and results.
use super::ServiceError;
use ironloom_core::{ActorId, CommandCleanupReceipt, CommandProcessIdentity};
use ironloom_workers::{process, sandbox::PendingLaunch};
use std::time::Duration;

const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
const NAMESPACE_TIMEOUT: Duration = Duration::from_secs(5);

/// Captures only the actual newly prepared child on the previously recorded kernel boot.
pub(super) fn original_identity(
    pending: &mut PendingLaunch,
    boot: &ActorId,
) -> Result<process::Identity, ServiceError> {
    pending
        .child()
        .id()
        .and_then(|pid| process::identity(pid).ok())
        .filter(|identity| identity.boot == *boot)
        .ok_or(ServiceError::Unavailable)
}

/// Observes the blocked namespace within the existing bound, before payload release.
/// Failure cannot prove that namespace setup never started; the caller retains uncertainty.
pub(super) async fn stage_namespace(
    pending: &mut PendingLaunch,
    original: &process::Identity,
) -> Result<process::Identity, ServiceError> {
    tokio::time::timeout(NAMESPACE_TIMEOUT, pending.stage(original))
        .await
        .map_err(|_| ServiceError::Unavailable)?
        .map_err(|_| ServiceError::Unavailable)
}

/// Releases the one-shot payload only after its caller persisted both original identities
/// and rechecked current admission under its owning serialization boundary.
pub(super) async fn release_payload(pending: &mut PendingLaunch) -> Result<(), ServiceError> {
    tokio::time::timeout(RELEASE_TIMEOUT, pending.release())
        .await
        .map_err(|_| ServiceError::Unavailable)?
        .map_err(|_| ServiceError::Unavailable)
}

/// Confirms both original outer-process stop and namespace disappearance; neither a stop request
/// nor outer reap alone releases durable ownership. A replacement identity remains uncertain.
pub(super) async fn stop_namespace(
    pending: &mut PendingLaunch,
    original: &process::Identity,
    namespace: &process::Identity,
) -> Option<CommandCleanupReceipt> {
    let Ok(observation) = pending.take_namespace_exit(namespace) else {
        return None;
    };
    (process::stop(pending.child(), original).await.is_ok()
        && observation.wait_gone(NAMESPACE_TIMEOUT).await.is_ok())
    .then_some(CommandCleanupReceipt::LinuxNamespaceGone)
}

/// Converts only an actually captured worker identity into its explicit durable platform tag.
pub(super) fn durable_identity(identity: &process::Identity) -> CommandProcessIdentity {
    #[cfg(target_os = "linux")]
    {
        CommandProcessIdentity::Linux {
            boot: identity.boot.clone(),
            pid: identity.pid,
            start: identity.start,
        }
    }
    #[cfg(target_os = "macos")]
    {
        CommandProcessIdentity::Mac {
            boot: identity.boot.clone(),
            pid: identity.pid,
            birth_absolute: identity.start,
        }
    }
}
