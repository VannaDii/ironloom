//! Shared bounded physical launch phases; callers retain admission, durable ownership and results.
#[cfg(target_os = "linux")]
use super::{FactoryBackend, ServiceError, actor, assignments::AssignmentRun, database};
#[cfg(target_os = "linux")]
use ironloom_core::CommandId;
#[cfg(any(target_os = "linux", test))]
use ironloom_core::{ActorId, CommandCleanupReceipt, CommandProcessIdentity};
use ironloom_core::{
    CommandExecutionFacts, CommandPayloadExit, CommandStopCause, CommandStreamState,
};
#[cfg(target_os = "linux")]
use ironloom_storage::postgres::{Operation, dispatch::DispatchLease, paths::PathOperation};
#[cfg(target_os = "linux")]
use ironloom_workers::{process, sandbox::PendingLaunch};
#[cfg(target_os = "linux")]
use std::time::Duration;

/// Grace before forcing the same owned command scope; never a closure or ownership deadline.
#[cfg(target_os = "linux")]
pub(super) const COMMAND_STOP_GRACE: Duration = Duration::from_secs(5);

#[cfg(target_os = "linux")]
const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(target_os = "linux")]
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Captures only the actual newly prepared child on the previously recorded kernel boot.
#[cfg(target_os = "linux")]
pub(super) fn original_identity(
    pending: &mut PendingLaunch,
    boot: &ActorId,
) -> Result<process::Identity, ServiceError> {
    pending
        .original_identity()
        .cloned()
        .filter(|identity| identity.boot == *boot)
        .ok_or(ServiceError::Unavailable)
}

/// Observes the original blocked payload or namespace within the existing bound, before release.
/// A setup failure cannot prove that no process exists; the caller retains uncertainty.
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
pub(super) async fn release_payload(pending: &mut PendingLaunch) -> Result<(), ServiceError> {
    tokio::time::timeout(RELEASE_TIMEOUT, pending.release())
        .await
        .map_err(|_| ServiceError::Unavailable)?
        .map_err(|_| ServiceError::Unavailable)
}

/// Original platform observation captured while the exact payload remains blocked.
#[cfg(target_os = "linux")]
pub(super) type Observation = process::ExitObservation;
/// Takes the already registered original observation, without reconstructing another owner.
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
impl FactoryBackend {
    /// Records only authenticated original observations, independent of current effect authority.
    /// Callers retain the original report across failure and wait on their registered feed wake.
    pub(super) async fn record_original_command_facts(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        key: &ActorId,
        root: &CommandProcessIdentity,
        stage: Option<&CommandProcessIdentity>,
        facts: &CommandExecutionFacts,
    ) -> Result<(), ServiceError> {
        let command = CommandId::new(format!("command-observation-{}", uuid::Uuid::new_v4()))
            .map_err(|_| ServiceError::Unavailable)?;
        let body = serde_json::json!({"process":key,"facts":facts});
        let Operation::Write(mut batch) = self
            .store
            .begin(
                &run.operator_id,
                &command,
                &body,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
            )
            .await
            .map_err(database)?
        else {
            return Err(ServiceError::Unavailable);
        };
        // Root/stage and cumulative facts settle together even when an earlier write failed.
        batch
            .process_started(claim, key, root)
            .await
            .map_err(database)?;
        if let Some(stage) = stage {
            batch
                .process_stage(claim, key, stage)
                .await
                .map_err(database)?;
        }
        batch
            .process_facts(claim, key, facts)
            .await
            .map_err(database)?;
        if facts.closure.is_some() {
            batch
                .release_paths(claim, &PathOperation::Process(key.clone()))
                .await
                .map_err(database)?;
        }
        (*batch).commit(&body).await.map_err(database)?;
        Ok(())
    }
}

/// Workflow success requires complete usable facts, not merely physical path-release eligibility.
pub(super) fn command_succeeded(
    facts: &CommandExecutionFacts,
    accepted_stops: &[CommandStopCause],
) -> bool {
    facts.closure.is_some()
        && facts.payload == Some(CommandPayloadExit::Code { code: 0 })
        && facts.stdout.state == CommandStreamState::Complete
        && facts.stderr.state == CommandStreamState::Complete
        && facts.physical_stop.is_none()
        && facts.scope_errors.is_empty()
        && accepted_stops.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::{CommandStreamError, Counter};

    #[test]
    fn closed_scope_without_usable_result_never_passes_workflow() {
        let mut facts = CommandExecutionFacts::empty();
        facts.closure = Some(CommandCleanupReceipt::LinuxNamespaceGone {
            namespace: CommandProcessIdentity::Linux {
                boot: ActorId::new("original-boot").unwrap(),
                pid: 21,
                start: Counter::new(9),
            },
        });
        assert!(!command_succeeded(&facts, &[]));
        facts.payload = Some(CommandPayloadExit::Code { code: 0 });
        facts.stdout.state = CommandStreamState::Complete;
        facts.stderr.state = CommandStreamState::Complete;
        assert!(command_succeeded(&facts, &[]));
        assert!(!command_succeeded(
            &facts,
            &[CommandStopCause::Cancellation]
        ));
        facts.stderr.state = CommandStreamState::Failed {
            error: CommandStreamError::Read,
        };
        assert!(!command_succeeded(&facts, &[]));
        assert_eq!(facts.payload, Some(CommandPayloadExit::Code { code: 0 }));
        assert!(facts.closure.is_some());
    }
}
