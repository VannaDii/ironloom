//! Owned role scheduling within one fenced assignment; editable instructions choose role handoffs.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_models::{factory::MessageRole, providers::Provider};
use ironloom_storage::postgres::{HistoryWindow, dispatch::DispatchLease};
use std::time::Duration;

const ASSIGNMENT_LEASE: Duration = Duration::from_secs(30);
const ASSIGNMENT_HEARTBEAT: Duration = Duration::from_secs(10);

/// A durable scheduler boundary, distinct from final assignment validation and delivery.
pub enum AssignmentProgress {
    /// A scoped question/approval was published and the quiescent claim released.
    WaitingForHuman,
    /// A requested pause/cancellation reached its actual quiescent boundary.
    Controlled,
    /// The root role reported its result. Final gates and delivery still require their own authority.
    RoleWorkFinished(String),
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
        tokio::spawn(async move {
            let (_, root) = self.assignment_root(&claim).await?;
            let mut stack = vec![root.worker];
            let mut lease = claim.clone();
            let mut heartbeat = tokio::time::interval(ASSIGNMENT_HEARTBEAT);
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            heartbeat.tick().await;
            loop {
                if self.reconcile_control_boundary(&claim).await?.is_some() {
                    return Ok(AssignmentProgress::Controlled);
                }
                let worker = stack.last().cloned().ok_or(ServiceError::Unavailable)?;
                let decision = self
                    .clone()
                    .advance_role(claim.clone(), worker, providers.clone());
                // Renewal can wait for a dispatch row held by this inline decision.
                // Keep both futures polled, and drop the pending renewal before handling
                // a decision that may have released its claim for a human wait.
                let step = {
                    let maintenance = Box::pin(async {
                        loop {
                            heartbeat.tick().await;
                            match self.store.renew_claim(&lease, ASSIGNMENT_LEASE).await {
                                Ok(renewed) => lease = renewed,
                                Err(error) => break Err::<(), ServiceError>(database(error)),
                            }
                        }
                    });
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
                        stack.pop();
                        if stack.is_empty() {
                            return Ok(AssignmentProgress::RoleWorkFinished(summary));
                        }
                    }
                }
            }
        })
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
