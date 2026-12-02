//! Owned role scheduling within one fenced assignment; editable instructions choose role handoffs.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_models::{factory::MessageRole, providers::Provider};
use ironloom_storage::postgres::{HistoryWindow, dispatch::DispatchLease};
use tracing::{Instrument, instrument::WithSubscriber};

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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Finalization(Box<AssignmentFinalization>),
    /// Exact configured branch and PR were positively observed; no base merge or deployment.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Delivered(Box<AssignmentPublication>),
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
        let span = telemetry::assignment(&claim);
        tokio::spawn(
            async move {
                let measurement =
                    ironloom_observability::telemetry::Operation::start(telemetry::ASSIGNMENT);
                let _ = self.record_claim_context(&claim).await;
                let owner = match self.owner_leases.acquire(&self.store, &claim).await {
                    Ok(owner) => owner,
                    Err(error) => {
                        telemetry::finish::<()>(measurement, &Err(error.clone()));
                        return Err(error);
                    }
                };
                let result = async {
                    owner.require_active()?;
                    let (providers, run, root) = {
                        let opening = Box::pin(async {
                            let providers = providers.await?;
                            let (run, root) = self.assignment_root(&claim).await?;
                            Ok::<_, ServiceError>((providers, run, root))
                        });
                        let maintenance = async {
                            owner.lost().await;
                            Err::<(), ServiceError>(ServiceError::Conflict)
                        };
                        tokio::pin!(opening, maintenance);
                        tokio::select! {
                            biased;
                            result = &mut opening => result,
                            result = &mut maintenance => result.and(Err(ServiceError::Unavailable)),
                        }
                    }?;
                    self.record_project_name(&run).await;
                    telemetry::record_worker(&run, &root.role, &root.worker);
                    let dispatch = roles::RoleProviders {
                        adapters: providers,
                        configured,
                    };
                    match self
                        .run_role_frontier(&claim, &root.worker, &dispatch, &owner, &run)
                        .await?
                    {
                        role_frontier::FrontierResult::Boundary(progress) => Ok(progress),
                        role_frontier::FrontierResult::Completed(summary) => {
                            if finalize {
                                #[cfg(any(target_os = "linux", target_os = "macos"))]
                                return self
                                    .finalize_assignment_handoff(
                                        &claim,
                                        &root.worker,
                                        &summary,
                                        dispatch,
                                        &owner,
                                    )
                                    .await;
                                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                                return Err(ServiceError::Unavailable);
                            }
                            Ok(AssignmentProgress::RoleWorkFinished(summary))
                        }
                    }
                }
                .await;
                owner.finish().await;
                telemetry::finish(measurement, &result);
                result
            }
            .instrument(span)
            .with_current_subscriber(),
        )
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
