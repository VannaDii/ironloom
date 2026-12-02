//! Shared bounded physical launch phases; callers retain admission, durable ownership and results.
use super::ServiceError;
use ironloom_core::{ActorId, CommandCleanupReceipt, CommandProcessIdentity};
use ironloom_workers::{process, sandbox::PendingLaunch};
use std::time::Duration;

const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Observes the original blocked payload or namespace within the existing bound, before release.
/// A setup failure cannot prove that no process exists; the caller retains uncertainty.
pub(super) async fn stage_command(
    pending: &mut PendingLaunch,
    original: &process::Identity,
) -> Result<process::Identity, ServiceError> {
    tokio::time::timeout(OBSERVATION_TIMEOUT, pending.stage(original))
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

/// Original platform observation captured while the exact payload remains blocked.
#[cfg(target_os = "linux")]
pub(super) type Observation = process::ExitObservation;
/// Original Mac anchor/control observation, distinct from Linux namespace disappearance.
#[cfg(target_os = "macos")]
pub(super) type Observation = ironloom_workers::sandbox::MacObservation;

/// Takes the already registered original observation, without reconstructing another owner.
pub(super) fn take_observation(
    pending: &mut PendingLaunch,
    stage: &process::Identity,
) -> Result<Observation, ServiceError> {
    #[cfg(target_os = "linux")]
    let observation = pending.take_namespace_exit(stage);
    #[cfg(target_os = "macos")]
    let observation = pending.take_observation(stage);
    observation.map_err(|_| ServiceError::Unavailable)
}

/// Cleans up the original staged launch after denial through its platform's actual observation.
/// Failure retains uncertainty; Linux physical facts and Mac owner-policy facts remain distinct.
pub(super) async fn stop_staged(
    mut pending: PendingLaunch,
    original: &process::Identity,
    stage: &process::Identity,
) -> Option<CommandCleanupReceipt> {
    let observation = take_observation(&mut pending, stage).ok()?;
    #[cfg(target_os = "linux")]
    {
        (process::stop(pending.child(), original).await.is_ok()
            && observation.wait_gone(OBSERVATION_TIMEOUT).await.is_ok())
        .then_some(CommandCleanupReceipt::LinuxNamespaceGone)
    }
    #[cfg(target_os = "macos")]
    {
        let (cancel, cancelled) = tokio::sync::watch::channel(true);
        let (sink, chunks) = ironloom_workers::output::channel();
        drop(chunks);
        let result = ironloom_workers::output::monitor(
            pending.into_child(),
            original.clone(),
            observation,
            OBSERVATION_TIMEOUT,
            cancelled,
            sink,
        )
        .await;
        drop(cancel);
        result.ok().map(|outcome| outcome.cleanup)
    }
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
