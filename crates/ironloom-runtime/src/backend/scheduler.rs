//! Owned role scheduling within one fenced assignment; editable instructions choose role handoffs.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_models::{factory::MessageRole, providers::Provider};
use ironloom_storage::postgres::{HistoryWindow, dispatch::DispatchLease};
use std::time::Duration;

const ASSIGNMENT_LEASE: Duration = Duration::from_secs(30);
const ASSIGNMENT_HEARTBEAT: Duration = Duration::from_secs(10);
type ProviderPreparation =
    BoxFuture<'static, Result<BTreeMap<ActorId, Arc<dyn Provider>>, ServiceError>>;

/// A durable scheduler boundary, distinct from final assignment validation and delivery.
pub enum AssignmentProgress {
    /// A scoped question/approval was published and the quiescent claim released.
    WaitingForHuman,
    /// A requested pause/cancellation reached its actual quiescent boundary.
    Controlled,
    /// Exact unadmitted work is suspended at a confirmed quiescent resource boundary.
    WaitingForResources,
    /// The root role reported its result. Final gates and delivery still require their own authority.
    RoleWorkFinished(String),
    /// Bounded current-claim validation handoff; renewal stops here and delivery remains separate.
    #[cfg(target_os = "linux")]
    Finalization(Box<AssignmentFinalization>),
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AssignmentRoot {
    worker: WorkerId,
    role: ActorId,
    brief: String,
}
impl FactoryBackend {
    /// Runs configured roles and matched workflow results in a Tokio-owned task, independent of viewers.
    /// Questions/approval release the claim; resuming starts at the persisted role graph and dialogs.
    /// A root role report never marks the assignment completed or grants publication/merge authority.
    pub fn start_assignment(
        self: Arc<Self>,
        claim: DispatchLease,
        providers: BTreeMap<ActorId, Arc<dyn Provider>>,
    ) -> tokio::task::JoinHandle<Result<AssignmentProgress, ServiceError>> {
        self.start_assignment_with(claim, Box::pin(async move { Ok(providers) }), false, false)
    }

    /// Runs the configured role scheduler using explicit remote adapters and the original session.
    /// Adapter preparation and assignment initialization remain polled with live claim renewal.
    /// RoleWorkFinished remains a handoff requiring the same owned claim for validation/delivery.
    pub fn start_configured_assignment(
        self: Arc<Self>,
        claim: DispatchLease,
    ) -> tokio::task::JoinHandle<Result<AssignmentProgress, ServiceError>> {
        let backend = self.clone();
        let captured = claim.clone();
        self.start_assignment_with(
            claim,
            Box::pin(async move { backend.assignment_remote_providers(&captured).await }),
            true,
            false,
        )
    }

    /// Runs actual configured work through a bounded same-owner frozen validation/review handoff.
    /// Background launch remains separate; this does not complete or deliver the assignment.
    #[cfg(target_os = "linux")]
    pub fn start_configured_assignment_finalization(
        self: Arc<Self>,
        claim: DispatchLease,
    ) -> tokio::task::JoinHandle<Result<AssignmentProgress, ServiceError>> {
        let backend = self.clone();
        let captured = claim.clone();
        self.start_assignment_with(
            claim,
            Box::pin(async move { backend.assignment_remote_providers(&captured).await }),
            true,
            true,
        )
    }
    /// Runs the same bounded continuation with explicitly injected adapters for deterministic hosts.
    /// Actual requests, ownership, configured gates and reviewer authority are still required.
    #[cfg(target_os = "linux")]
    pub fn start_assignment_finalization(
        self: Arc<Self>,
        claim: DispatchLease,
        providers: BTreeMap<ActorId, Arc<dyn Provider>>,
    ) -> tokio::task::JoinHandle<Result<AssignmentProgress, ServiceError>> {
        self.start_assignment_with(claim, Box::pin(async move { Ok(providers) }), false, true)
    }

    fn start_assignment_with(
        self: Arc<Self>,
        claim: DispatchLease,
        providers: ProviderPreparation,
        configured: bool,
        finalize: bool,
    ) -> tokio::task::JoinHandle<Result<AssignmentProgress, ServiceError>> {
        tokio::spawn(async move {
            let mut lease = claim.clone();
            let mut heartbeat = tokio::time::interval(ASSIGNMENT_HEARTBEAT);
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            heartbeat.tick().await;
            let (providers, root) = {
                let opening = Box::pin(async {
                    let providers = providers.await?;
                    let (_, root) = self.assignment_root(&claim).await?;
                    Ok::<_, ServiceError>((providers, root))
                });
                let maintenance = self.maintain_assignment(&mut lease, &mut heartbeat);
                tokio::pin!(opening, maintenance);
                tokio::select! {
                    biased;
                    result = &mut opening => result,
                    result = &mut maintenance => result.and(Err(ServiceError::Unavailable)),
                }
            }?;
            let mut stack = vec![root.worker];
            loop {
                if self.reconcile_control_boundary(&claim).await?.is_some() {
                    return Ok(AssignmentProgress::Controlled);
                }
                let worker = stack.last().cloned().ok_or(ServiceError::Unavailable)?;
                let decision = self.clone().advance_role_with(
                    claim.clone(),
                    worker,
                    roles::RoleProviders {
                        adapters: providers.clone(),
                        configured,
                    },
                );
                // Renewal can wait for a dispatch row held by this inline decision.
                // Keep both futures polled, and drop the pending renewal before handling
                // a decision that may have released its claim for a human wait.
                let step = {
                    let maintenance = self.maintain_assignment(&mut lease, &mut heartbeat);
                    tokio::pin!(decision, maintenance);
                    tokio::select! {
                        biased;
                        result = &mut decision => result,
                        result = &mut maintenance => {
                            result.and(Err(ServiceError::Unavailable))
                        }
                    }
                };
                let step = match step {
                    Ok(step) => step,
                    Err(error) => {
                        #[cfg(target_os = "linux")]
                        if self.assignment_waited_for_resources(&claim).await? {
                            return Ok(AssignmentProgress::WaitingForResources);
                        }
                        // An owned tool may confirm stop but withhold its result after
                        // pause/cancel. Reconcile only actual quiescence, never an error as stop proof.
                        if self.reconcile_control_boundary(&claim).await?.is_some() {
                            return Ok(AssignmentProgress::Controlled);
                        }
                        return Err(error);
                    }
                };
                match step {
                    RoleStep::Response(response) => {
                        if response.calls.is_empty() {
                            return Err(ServiceError::Validation(
                                validation::ValidationErrors::field(
                                    "workflow",
                                    "explicit_workflow_action_required",
                                ),
                            ));
                        }
                    }
                    RoleStep::Progress => {}
                    RoleStep::Waiting => return Ok(AssignmentProgress::WaitingForHuman),
                    RoleStep::Delegated(worker) => {
                        if stack.contains(&worker) {
                            return Err(ServiceError::Conflict);
                        }
                        stack.push(worker);
                    }
                    RoleStep::Completed(summary) => {
                        let finished = stack.pop().ok_or(ServiceError::Unavailable)?;
                        if stack.is_empty() {
                            if finalize {
                                #[cfg(target_os = "linux")]
                                return self
                                    .finalize_assignment_handoff(
                                        &claim,
                                        &finished,
                                        &summary,
                                        roles::RoleProviders {
                                            adapters: providers.clone(),
                                            configured,
                                        },
                                        &mut lease,
                                        &mut heartbeat,
                                    )
                                    .await;
                                #[cfg(not(target_os = "linux"))]
                                return Err(ServiceError::Unavailable);
                            }
                            return Ok(AssignmentProgress::RoleWorkFinished(summary));
                        }
                    }
                }
            }
        })
    }

    /// Renews only this existing original owner; callers retain this cadence across stage handoffs.
    pub(super) async fn maintain_assignment(
        &self,
        lease: &mut DispatchLease,
        heartbeat: &mut tokio::time::Interval,
    ) -> Result<(), ServiceError> {
        loop {
            heartbeat.tick().await;
            *lease = self
                .store
                .renew_claim(lease, ASSIGNMENT_LEASE)
                .await
                .map_err(database)?;
        }
    }
    async fn assignment_root(
        &self,
        claim: &DispatchLease,
    ) -> Result<(AssignmentRun, AssignmentRoot), ServiceError> {
        let run = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        self.role_authority(claim, &run).await?;
        let key = actor(run.assignment_id.as_str())?;
        if let Some(record) = self
            .store
            .get("assignment_root", &key)
            .await
            .map_err(database)?
        {
            let root: AssignmentRoot =
                serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
            if record.project.as_ref() != Some(&run.project_id)
                || record.assignment.as_ref() != Some(&run.assignment_id)
            {
                return Err(ServiceError::Unavailable);
            }
            self.role_dialog(claim, &root.worker, &root.role, &root.brief)
                .await?;
            return Ok((run, root));
        }
        let role = ironloom_supervisor::routing::concept_role(&run.roles)
            .ok_or_else(|| {
                ServiceError::Validation(validation::ValidationErrors::field(
                    "roles",
                    "concept_role_unavailable",
                ))
            })?
            .role_id
            .clone();
        let snapshot = self.role_snapshot(&run).await?;
        let items = self
            .store
            .history(HistoryWindow {
                conversation: &run.conversation_id,
                as_of: snapshot.cursor.sequence.get(),
                turn: Some(&run.turn_id),
                anchor: None,
                forward: true,
                limit: MAX_SESSION_PAGE as u32,
            })
            .await
            .map_err(database)?;
        let mut brief = None;
        for item in items {
            let item: HistoryItem = read(item)?;
            if item.message.role == MessageRole::User {
                brief = item.message.text.clone();
                break;
            }
        }
        let root = AssignmentRoot {
            worker: WorkerId::new(format!("{}-root", run.assignment_id.as_str()))
                .map_err(|_| ServiceError::Unavailable)?,
            role,
            brief: brief.ok_or(ServiceError::Unavailable)?,
        };
        let command = CommandId::new(format!("assignment-{}-root", run.assignment_id.as_str()))
            .map_err(|_| ServiceError::Unavailable)?;
        let body = serde_json::to_value(&root).map_err(|_| ServiceError::Unavailable)?;
        let operation = self
            .store
            .begin(
                &run.operator_id,
                &command,
                &body,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
            )
            .await
            .map_err(database)?;
        match operation {
            Operation::Replay(_) => {}
            Operation::Write(mut batch) => {
                batch.require_dispatch(claim).await.map_err(database)?;
                self.role_authority(claim, &run).await?;
                batch
                    .put(
                        "assignment_root",
                        &key,
                        Some(&run.project_id),
                        Some(&key),
                        None,
                        &body,
                    )
                    .await
                    .map_err(database)?;
                (*batch).commit(&body).await.map_err(database)?;
            }
        }
        self.role_dialog(claim, &root.worker, &root.role, &root.brief)
            .await?;
        Ok((run, root))
    }
}
