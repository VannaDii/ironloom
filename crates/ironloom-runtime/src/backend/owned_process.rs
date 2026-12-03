//! Shared bounded physical launch phases; callers retain admission, durable ownership and results.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use super::ServiceError;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{FactoryBackend, actor, assignments::AssignmentRun, database};
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use ironloom_core::CommandCleanupReceipt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ironloom_core::CommandId;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use ironloom_core::{ActorId, CommandProcessIdentity, LinuxCommandScope};
use ironloom_core::{
    CommandExecutionFacts, CommandPayloadExit, CommandStopCause, CommandStreamState,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ironloom_storage::postgres::{Operation, dispatch::DispatchLease, paths::PathOperation};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ironloom_workers::{process, sandbox::PendingLaunch};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Duration;

/// Grace before forcing the same owned command scope; never a closure or ownership deadline.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) const COMMAND_STOP_GRACE: Duration = Duration::from_secs(5);

#[cfg(any(target_os = "linux", target_os = "macos"))]
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Saves the selected original Linux delegation locator in the immutable launch intent.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn delegated_command_root(
    runner: &ironloom_workers::sandbox::Runner,
) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        Some(runner.delegated_root().to_path_buf())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = runner;
        None
    }
}

/// Retains the original local container view, independently of current lease authority.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn original_container_owner()
-> Result<Option<crate::command_supervision::ContainerOwner>, ServiceError> {
    #[cfg(target_os = "linux")]
    {
        crate::command_supervision::original_owner()
            .map(Some)
            .ok_or(ServiceError::Unavailable)
    }
    #[cfg(target_os = "macos")]
    {
        Ok(None)
    }
}

/// Captures this actual service process before allocating or starting any command scope.
/// Its later absence is distinct from lease expiry and from another service instance UUID.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn original_service_identity() -> Result<CommandProcessIdentity, ServiceError> {
    process::identity(std::process::id())
        .map(|identity| durable_identity(&identity))
        .map_err(|_| ServiceError::Unavailable)
}

/// Captures only the actual newly prepared child on the previously recorded kernel boot.
#[cfg(any(target_os = "linux", target_os = "macos"))]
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
#[cfg(any(target_os = "linux", target_os = "macos"))]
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
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) async fn release_payload(
    release: &mut ironloom_workers::output::ReleaseHandle,
) -> Result<bool, ServiceError> {
    release
        .release()
        .await
        .map_err(|_| ServiceError::Unavailable)
}

/// Original namespace and private control captured while the same payload is blocked.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) type Observation = ironloom_workers::sandbox::CommandObservation;

/// Transfers only the already registered original namespace/control observation.
#[cfg(any(target_os = "linux", target_os = "macos"))]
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
#[cfg(any(target_os = "linux", target_os = "macos"))]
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
#[cfg(any(target_os = "linux", target_os = "macos"))]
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

/// Completes only exact metadata observed by the same original owner, without rewriting identity.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn complete_original_observation(
    root: &mut Option<CommandProcessIdentity>,
    stage: &mut Option<CommandProcessIdentity>,
    scope: &mut Option<LinuxCommandScope>,
    acknowledged: bool,
    not_started: bool,
    facts: &CommandExecutionFacts,
    final_report: bool,
) -> Result<(), ServiceError> {
    if !facts.is_valid() {
        return Err(ServiceError::Conflict);
    }
    let mut observed_root = root.clone();
    let mut observed_stage = stage.clone();
    if not_started {
        if scope.is_some()
            || observed_root.is_some()
            || observed_stage.is_some()
            || acknowledged
            || facts.closure.is_some()
            || facts.payload.is_some()
            || facts.physical_stop.is_some()
            || !facts.scope_errors.is_empty()
            || facts.stdout.total_bytes.get() != 0
            || facts.stderr.total_bytes.get() != 0
            || facts.stdout.state != CommandStreamState::Complete
            || facts.stderr.state != CommandStreamState::Complete
        {
            return Err(ServiceError::Conflict);
        }
    } else {
        match &facts.closure {
            Some(CommandCleanupReceipt::ScopeNotCreated { helper }) => {
                if scope.is_some() || observed_stage.is_some() || acknowledged {
                    return Err(ServiceError::Conflict);
                }
                if observed_root.is_none() {
                    observed_root = helper.clone();
                }
                if observed_root.as_ref() != helper.as_ref() {
                    return Err(ServiceError::Conflict);
                }
            }
            Some(CommandCleanupReceipt::LinuxCgroupEmpty { scope: observed }) => {
                if scope.as_ref().is_some_and(|scope| scope != observed)
                    || observed_root.as_ref().is_some_and(|root| !matches!(root, CommandProcessIdentity::Linux { boot, .. } if boot == &observed.boot))
                    || observed_stage.as_ref().is_some_and(|stage| !matches!(stage, CommandProcessIdentity::Linux { boot, .. } if boot == &observed.boot))
                { return Err(ServiceError::Conflict); }
                *scope = Some(observed.clone());
            }
            Some(CommandCleanupReceipt::MacBestEffortObserved { helper, payload }) => {
                if scope.is_some()
                    || observed_root.as_ref().is_some_and(|root| root != helper)
                    || observed_stage
                        .as_ref()
                        .is_some_and(|stage| Some(stage) != payload.as_ref())
                {
                    return Err(ServiceError::Conflict);
                }
                observed_root = Some(helper.clone());
                observed_stage = payload.clone();
            }
            None if final_report => return Err(ServiceError::Conflict),
            None => {}
        }
        if acknowledged && (observed_root.is_none() || observed_stage.is_none()) {
            return Err(ServiceError::Conflict);
        }
        if final_report
            && (facts.stdout.state == CommandStreamState::Pending
                || facts.stderr.state == CommandStreamState::Pending)
        {
            return Err(ServiceError::Conflict);
        }
    }
    *root = observed_root;
    *stage = observed_stage;
    Ok(())
}

// Exact handles destructured from the same retained Execution, never a replacement owner.
#[cfg(any(target_os = "linux", target_os = "macos"))]
type OriginalCommandObservationParts = (
    tokio::sync::watch::Receiver<CommandExecutionFacts>,
    tokio::task::JoinHandle<CommandExecutionFacts>,
    tokio::sync::watch::Sender<Option<CommandStopCause>>,
);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl FactoryBackend {
    /// Persists cumulative facts from the same retained physical owner, independently of effects.
    /// Only actual subscription wakes retry a failed read/write. Permanent feed failure joins
    /// original physical cleanup before transferring its final uncommitted report upward.
    pub(super) async fn retain_command_observations(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        key: &ActorId,
        identities: (
            Option<&process::Identity>,
            Option<&process::Identity>,
            bool,
            Option<&LinuxCommandScope>,
        ),
        execution: Option<ironloom_workers::output::Execution>,
        events: ironloom_storage::postgres::changes::ChangeSubscription,
    ) -> super::OwnedTaskResult<CommandExecutionFacts> {
        self.retain_command_observation_parts(
            claim,
            run,
            key,
            identities,
            execution.map(|execution| (execution.facts, execution.finished, execution.stop)),
            events,
        )
        .await
    }

    /// Runs the same original persistence loop over the exact handles owned by Execution.
    /// This private split does not replace the physical owner or expose a new worker constructor.
    pub(super) async fn retain_command_observation_parts(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        key: &ActorId,
        identities: (
            Option<&process::Identity>,
            Option<&process::Identity>,
            bool,
            Option<&LinuxCommandScope>,
        ),
        execution: Option<OriginalCommandObservationParts>,
        mut events: ironloom_storage::postgres::changes::ChangeSubscription,
    ) -> super::OwnedTaskResult<CommandExecutionFacts> {
        let mut root = identities.0.map(durable_identity);
        let mut stage = identities.1.map(durable_identity);
        let mut scope = identities.3.cloned();
        let not_started = execution.is_none();
        if not_started && (scope.is_some() || root.is_some() || stage.is_some() || identities.2) {
            return Err(ServiceError::Conflict.into());
        }
        let (mut latest, mut finished, stop) = match execution {
            Some((facts, finished, stop)) => (Some(facts), Some(finished), Some(stop)),
            None => (None, None, None),
        };
        let mut final_facts = not_started.then(|| {
            let mut facts = CommandExecutionFacts::empty();
            facts.stdout.state = CommandStreamState::Complete;
            facts.stderr.state = CommandStreamState::Complete;
            facts
        });
        let mut dirty = true;
        let mut can_write = true;
        let mut watching = true;
        let mut irrecoverable = scope
            .as_ref()
            .is_some_and(|scope| !scope.is_valid() || scope.operation != *key)
            .then_some(ServiceError::Conflict);
        if irrecoverable.is_some()
            && let Some(stop) = &stop
        {
            request_stop(stop, CommandStopCause::PersistenceFailure);
        }
        loop {
            if dirty && can_write {
                let facts = match &final_facts {
                    Some(facts) => facts.clone(),
                    None => latest
                        .as_ref()
                        .ok_or(ServiceError::Unavailable)?
                        .borrow()
                        .clone(),
                };
                let validation = complete_original_observation(
                    &mut root,
                    &mut stage,
                    &mut scope,
                    identities.2,
                    not_started,
                    &facts,
                    false,
                );
                let recorded = match validation {
                    Err(error) => Err(error),
                    Ok(()) => {
                        self.record_original_command_facts(
                            claim,
                            run,
                            key,
                            (root.as_ref(), stage.as_ref(), identities.2, scope.as_ref()),
                            &facts,
                            not_started,
                        )
                        .await
                    }
                };
                match recorded {
                    Ok(()) => dirty = false,
                    Err(error) => {
                        if let Some(stop) = &stop {
                            request_stop(stop, CommandStopCause::PersistenceFailure);
                        }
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
                    None => finished
                        .take()
                        .ok_or(ServiceError::Unavailable)?
                        .await
                        .map_err(|_| ServiceError::Unavailable)?,
                };
                complete_original_observation(
                    &mut root,
                    &mut stage,
                    &mut scope,
                    identities.2,
                    not_started,
                    &facts,
                    true,
                )?;
                return Err(super::OwnedTaskFailure::pending(
                    error,
                    super::PendingCommandReport {
                        #[cfg(target_os = "linux")]
                        allocation: None,
                        operation: key.clone(),
                        not_started,
                        claim: claim.clone(),
                        root,
                        stage,
                        scope,
                        release_acknowledged: identities.2,
                        facts,
                    },
                ));
            }
            if !dirty && let Some(facts) = final_facts {
                return Ok(facts);
            }
            tokio::select! {
                joined = async { match &mut finished { Some(task) => task.await, None => std::future::pending().await } }, if final_facts.is_none() => {
                    // A JoinError never fabricates closure or releases paths; durable ownership
                    // remains unresolved rather than being turned into a successful observation.
                    final_facts = Some(joined.map_err(|_| ServiceError::Unavailable)?);
                    dirty = true;
                },
                changed = async {match &mut latest {Some(latest) => latest.changed().await, None => std::future::pending().await}}, if watching && final_facts.is_none() => {
                    watching = changed.is_ok();
                    if watching { dirty = true; }
                },
                wake = events.wait_for_wake(), if !can_write => {
                    match wake {
                        Ok(()) => can_write = true,
                        Err(_) => {
                            if let Some(stop) = &stop { request_stop(stop, CommandStopCause::PersistenceFailure); }
                            let facts = match final_facts {
                                Some(facts) => facts,
                                None => finished.take().ok_or(ServiceError::Unavailable)?.await.map_err(|_| ServiceError::Unavailable)?,
                            };
                            complete_original_observation(&mut root, &mut stage, &mut scope, identities.2, not_started, &facts, true)?;
                            return Err(super::OwnedTaskFailure::pending(ServiceError::Unavailable, super::PendingCommandReport {
                        #[cfg(target_os = "linux")]
                        allocation: None,
                                operation: key.clone(), not_started, claim: claim.clone(), root, stage, scope, release_acknowledged: identities.2, facts,
                            }));
                        }
                    }
                }
            }
        }
    }

    /// Allocates and durably binds the exact empty Linux scope before any helper is created.
    /// Ambiguous persistence or lost authority transfers that same scope into retained cleanup.
    #[cfg(target_os = "linux")]
    pub(super) async fn allocate_command_scope(
        &self,
        original: (&DispatchLease, &AssignmentRun, &ActorId),
        runner: &ironloom_workers::sandbox::Runner,
        owner: &super::owner_lease::LeaseWatch,
        events: ironloom_storage::postgres::changes::ChangeSubscription,
    ) -> super::OwnedTaskResult<(
        ironloom_workers::sandbox::CommandScope,
        ironloom_storage::postgres::changes::ChangeSubscription,
    )> {
        let (claim, run, key) = original;
        let scope = match runner.create_scope(key) {
            Ok(scope) => scope,
            Err(failure) => {
                // None means no surviving NEW allocation from this call, never absence of
                // a pre-existing same-name scope. The immutable intent prevents redispatch.
                if let Some(mut allocation) = failure.into_allocation()
                    && allocation.try_remove().is_err()
                {
                    return Err(super::OwnedTaskFailure::allocation(
                        key.clone(),
                        claim.clone(),
                        allocation,
                    ));
                }
                self.retain_command_observations(
                    claim,
                    run,
                    key,
                    (None, None, false, None),
                    None,
                    events,
                )
                .await?;
                return Err(ServiceError::Unavailable.into());
            }
        };
        let identity = scope.identity().clone();
        let persisted = self
            .record_original_command_facts(
                claim,
                run,
                key,
                (None, None, false, Some(&identity)),
                &CommandExecutionFacts::empty(),
                false,
            )
            .await;
        let admitted = persisted.and_then(|()| owner.require_active());
        if let Err(error) = admitted {
            let cause = if error == ServiceError::Unavailable {
                CommandStopCause::PersistenceFailure
            } else {
                CommandStopCause::AuthorityLoss
            };
            self.retain_command_observations(
                claim,
                run,
                key,
                (None, None, false, Some(&identity)),
                Some(scope.abort(cause)),
                events,
            )
            .await?;
            return Err(error.into());
        }
        Ok((scope, events))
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
            Option<&LinuxCommandScope>,
        ),
        facts: &CommandExecutionFacts,
        not_started: bool,
    ) -> Result<(), ServiceError> {
        if not_started
            && (identities.3.is_some()
                || identities.0.is_some()
                || identities.1.is_some()
                || identities.2
                || facts.closure.is_some()
                || facts.payload.is_some()
                || facts.stdout.state != CommandStreamState::Complete
                || facts.stderr.state != CommandStreamState::Complete
                || facts.stdout.total_bytes.get() != 0
                || facts.stderr.total_bytes.get() != 0)
        {
            return Err(ServiceError::Conflict);
        }
        let command = CommandId::new(format!("command-observation-{}", uuid::Uuid::new_v4()))
            .map_err(|_| ServiceError::Unavailable)?;
        let body = serde_json::json!({"process":key,"facts":facts,"not_started":not_started,"release_acknowledged":identities.2});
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
        if not_started {
            match batch
                .observe_process(
                    claim,
                    key,
                    ironloom_storage::postgres::processes::ProcessState::NotStarted,
                )
                .await
            {
                Ok(_) => {}
                // The same conversation lock serializes this with the original intent commit.
                // An absent original means rollback: no record or paths are manufactured/released.
                Err(ironloom_storage::postgres::DatabaseError::NotFound) => return Ok(()),
                Err(error) => return Err(database(error)),
            }
        }
        if let Some(scope) = identities.3 {
            batch
                .process_scope(claim, key, scope)
                .await
                .map_err(database)?;
        }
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
        if not_started || facts.closure.is_some() {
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

/// Result of the original pre-spawn intent commit, retaining the registered observation feed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) enum ProcessIntentCommit {
    /// The original intent committed; no child has been created yet.
    Ready(ironloom_storage::postgres::changes::ChangeSubscription),
    /// Commit failed or its reply was lost, and the same no-child observation has settled.
    NotStarted {
        /// Independent final empty-stream facts; no created-scope receipt is manufactured.
        facts: CommandExecutionFacts,
        /// Original commit failure, retained independently from no-child settlement.
        error: ServiceError,
    },
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl FactoryBackend {
    /// Retains the original no-child fact on an intent-commit failure before any prepare call.
    /// The same conversation serialization resolves committed-row versus rollback absence.
    pub(super) async fn retain_process_intent_commit(
        &self,
        original: (&DispatchLease, &AssignmentRun, &ActorId),
        committed: Result<(), ServiceError>,
        events: ironloom_storage::postgres::changes::ChangeSubscription,
    ) -> super::OwnedTaskResult<ProcessIntentCommit> {
        match committed {
            Ok(()) => Ok(ProcessIntentCommit::Ready(events)),
            Err(error) => {
                let facts = self
                    .retain_command_observations(
                        original.0,
                        original.1,
                        original.2,
                        (None, None, false, None),
                        None,
                        events,
                    )
                    .await?;
                Ok(ProcessIntentCommit::NotStarted { facts, error })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn original_service_binding_captures_the_same_actual_process() {
        let first = super::original_service_identity().unwrap();
        let second = super::original_service_identity().unwrap();
        assert!(first.is_valid());
        assert_eq!(first.pid(), std::process::id());
        assert_eq!(first, second);
    }

    use super::*;
    use ironloom_core::{CommandStreamError, Counter};

    #[test]
    fn final_report_retains_prechild_scope_and_rejects_conflicting_kernel_identity() {
        let original = LinuxCommandScope {
            boot: ActorId::new("boot").unwrap(),
            operation: ActorId::new("operation").unwrap(),
            kernel_id: Counter::new(9),
        };
        let mut scope = Some(original.clone());
        let mut root = None;
        let mut stage = None;
        let mut facts = CommandExecutionFacts::empty();
        facts.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty {
            scope: original.clone(),
        });
        facts.stdout.state = CommandStreamState::Failed {
            error: CommandStreamError::Read,
        };
        facts.stderr.state = CommandStreamState::Complete;
        complete_original_observation(
            &mut root, &mut stage, &mut scope, false, false, &facts, true,
        )
        .unwrap();
        assert_eq!(scope, Some(original.clone()));
        assert!(root.is_none() && stage.is_none());
        facts.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty {
            scope: LinuxCommandScope {
                kernel_id: Counter::new(10),
                ..original.clone()
            },
        });
        assert!(
            complete_original_observation(
                &mut root, &mut stage, &mut scope, false, false, &facts, true
            )
            .is_err()
        );
        assert_eq!(scope, Some(original));
    }
    #[test]
    fn final_mac_report_completes_exact_originals_without_linux_scope() {
        let helper = CommandProcessIdentity::Mac {
            boot: ActorId::new("boot").unwrap(),
            pid: 7,
            birth_absolute: Counter::new(3),
        };
        let payload = CommandProcessIdentity::Mac {
            boot: ActorId::new("boot").unwrap(),
            pid: 8,
            birth_absolute: Counter::new(4),
        };
        let mut root = Some(helper.clone());
        let mut stage = None;
        let mut scope = None;
        let mut facts = CommandExecutionFacts::empty();
        facts.stdout.state = CommandStreamState::Complete;
        facts.stderr.state = CommandStreamState::Complete;
        facts.closure = Some(CommandCleanupReceipt::MacBestEffortObserved {
            helper: helper.clone(),
            payload: Some(payload.clone()),
        });
        complete_original_observation(
            &mut root, &mut stage, &mut scope, false, false, &facts, true,
        )
        .unwrap();
        assert_eq!(stage, Some(payload));
        assert_eq!(root, Some(helper));
        assert!(scope.is_none());
        facts.closure = Some(CommandCleanupReceipt::MacBestEffortObserved {
            helper: root.clone().unwrap(),
            payload: None,
        });
        assert!(
            complete_original_observation(
                &mut root, &mut stage, &mut scope, false, false, &facts, true
            )
            .is_err()
        );
    }
    #[test]
    fn no_spawn_and_identityless_reap_remain_distinct_original_observations() {
        let mut root = None;
        let mut stage = None;
        let mut scope = None;
        let mut facts = CommandExecutionFacts::empty();
        facts.stdout.state = CommandStreamState::Complete;
        facts.stderr.state = CommandStreamState::Complete;
        complete_original_observation(&mut root, &mut stage, &mut scope, false, true, &facts, true)
            .unwrap();
        assert!(
            complete_original_observation(
                &mut root, &mut stage, &mut scope, false, false, &facts, true
            )
            .is_err()
        );
        facts.closure = Some(CommandCleanupReceipt::ScopeNotCreated { helper: None });
        assert!(
            complete_original_observation(
                &mut root, &mut stage, &mut scope, false, true, &facts, true
            )
            .is_err()
        );
        complete_original_observation(
            &mut root, &mut stage, &mut scope, false, false, &facts, true,
        )
        .unwrap();
        assert!(
            complete_original_observation(
                &mut root, &mut stage, &mut scope, true, false, &facts, true
            )
            .is_err()
        );
    }

    #[test]
    fn closed_scope_without_usable_result_never_passes_workflow() {
        let mut facts = CommandExecutionFacts::empty();
        facts.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty {
            scope: LinuxCommandScope {
                boot: ActorId::new("original-boot").unwrap(),
                operation: ActorId::new("operation").unwrap(),
                kernel_id: Counter::new(9),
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
