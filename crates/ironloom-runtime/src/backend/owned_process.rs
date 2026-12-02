//! Shared bounded physical launch phases; callers retain admission, durable ownership and results.
#[cfg(target_os = "linux")]
use super::{FactoryBackend, ServiceError, actor, assignments::AssignmentRun, database};
#[cfg(any(target_os = "linux", test))]
use ironloom_core::CommandCleanupReceipt;
#[cfg(target_os = "linux")]
use ironloom_core::CommandId;
#[cfg(any(target_os = "linux", test))]
use ironloom_core::{ActorId, CommandProcessIdentity};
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

/// Requests the existing owner's once-only release and preserves its actual acknowledgement.
/// An error never permits a resend or replacement launch.
#[cfg(target_os = "linux")]
pub(super) async fn release_payload(
    release: &mut ironloom_workers::output::ReleaseHandle,
) -> Result<bool, ServiceError> {
    release
        .release()
        .await
        .map_err(|_| ServiceError::Unavailable)
}

/// Original namespace and private control captured while the same payload is blocked.
#[cfg(target_os = "linux")]
pub(super) type Observation = ironloom_workers::sandbox::CommandObservation;

/// Transfers only the already registered original namespace/control observation.
#[cfg(target_os = "linux")]
pub(super) fn take_observation(
    pending: &mut PendingLaunch,
    stage: &process::Identity,
) -> Result<Observation, ServiceError> {
    pending
        .take_namespace_exit(stage)
        .map_err(|_| ServiceError::Unavailable)
}

/// Sends the first physical stop request without awaiting a database lock or transaction.
/// The original owner independently latches its actual physical trigger and order.
#[cfg(target_os = "linux")]
pub(super) fn request_stop(
    stop: &tokio::sync::watch::Sender<Option<CommandStopCause>>,
    cause: CommandStopCause,
) {
    stop.send_if_modified(|current| {
        if current.is_some() {
            false
        } else {
            *current = Some(cause);
            true
        }
    });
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
    /// Persists cumulative facts from the same retained physical owner, independently of effects.
    /// Only actual subscription wakes retry a failed read/write. Permanent feed failure joins
    /// original physical cleanup before transferring its final uncommitted report upward.
    pub(super) async fn retain_command_observations(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        key: &ActorId,
        identities: (Option<&process::Identity>, Option<&process::Identity>, bool),
        mut execution: ironloom_workers::output::Execution,
        mut events: ironloom_storage::postgres::changes::ChangeSubscription,
    ) -> super::OwnedTaskResult<CommandExecutionFacts> {
        let mut root = identities.0.map(durable_identity);
        let mut stage = identities.1.map(durable_identity);
        let mut final_facts: Option<CommandExecutionFacts> = None;
        let mut dirty = true;
        let mut can_write = true;
        let mut watching = true;
        let mut irrecoverable = None;
        loop {
            if dirty && can_write {
                let facts = match &final_facts {
                    Some(facts) => facts.clone(),
                    None => execution.facts.borrow().clone(),
                };
                // Only the authenticated same-owner closure may complete metadata captured
                // during abort. Missing stage/identity by itself never creates a receipt.
                match &facts.closure {
                    Some(CommandCleanupReceipt::ScopeNotCreated { helper }) if root.is_none() => {
                        root = helper.clone()
                    }
                    Some(CommandCleanupReceipt::LinuxNamespaceGone { namespace })
                        if stage.is_none() =>
                    {
                        stage = Some(namespace.clone())
                    }
                    _ => {}
                }
                match self
                    .record_original_command_facts(
                        claim,
                        run,
                        key,
                        (root.as_ref(), stage.as_ref(), identities.2),
                        &facts,
                    )
                    .await
                {
                    Ok(()) => dirty = false,
                    Err(error) => {
                        request_stop(&execution.stop, CommandStopCause::PersistenceFailure);
                        can_write = false;
                        if !matches!(error, ServiceError::Unavailable) {
                            irrecoverable = Some(error);
                        }
                    }
                }
            }
            if let Some(error) = irrecoverable.take() {
                let facts = match final_facts {
                    Some(facts) => facts,
                    None => execution
                        .finished
                        .await
                        .map_err(|_| ServiceError::Unavailable)?,
                };
                return Err(super::OwnedTaskFailure::pending(
                    error,
                    super::PendingCommandReport {
                        operation: key.clone(),
                        claim: claim.clone(),
                        root,
                        stage,
                        release_acknowledged: identities.2,
                        facts,
                    },
                ));
            }
            if !dirty && let Some(facts) = final_facts {
                return Ok(facts);
            }
            tokio::select! {
                joined = &mut execution.finished, if final_facts.is_none() => {
                    // A JoinError never fabricates closure or releases paths; durable ownership
                    // remains unresolved rather than being turned into a successful observation.
                    final_facts = Some(joined.map_err(|_| ServiceError::Unavailable)?);
                    dirty = true;
                },
                changed = execution.facts.changed(), if watching && final_facts.is_none() => {
                    watching = changed.is_ok();
                    if watching { dirty = true; }
                },
                wake = events.wait_for_wake(), if !can_write => {
                    match wake {
                        Ok(()) => can_write = true,
                        Err(_) => {
                            request_stop(&execution.stop, CommandStopCause::PersistenceFailure);
                            let facts = match final_facts {
                                Some(facts) => facts,
                                None => execution.finished.await.map_err(|_| ServiceError::Unavailable)?,
                            };
                            return Err(super::OwnedTaskFailure::pending(ServiceError::Unavailable, super::PendingCommandReport {
                                operation: key.clone(), claim: claim.clone(), root, stage, release_acknowledged: identities.2, facts,
                            }));
                        }
                    }
                }
            }
        }
    }

    /// Records only authenticated original observations, independent of current effect authority.
    /// Callers retain the original report across failure and wait on their registered feed wake.
    pub(super) async fn record_original_command_facts(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        key: &ActorId,
        identities: (
            Option<&CommandProcessIdentity>,
            Option<&CommandProcessIdentity>,
            bool,
        ),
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
        if let Some(root) = identities.0 {
            batch
                .process_started(claim, key, root)
                .await
                .map_err(database)?;
        }
        if let Some(stage) = identities.1 {
            batch
                .process_stage(claim, key, stage)
                .await
                .map_err(database)?;
        }
        if identities.2 {
            batch
                .acknowledge_process_release(claim, key)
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
