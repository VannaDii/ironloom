//! Durable focused role dialogs. Request preparation precedes I/O and uncertain calls never retry.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_models::{factory::*, providers::Provider};
use ironloom_storage::postgres::{dispatch::DispatchLease, requests::InferenceState};
use tracing::{Instrument, instrument::WithSubscriber};

const ROLE_DIALOG: &str = "role_dialog";

/// Existing injected adapters or configured-service composition for one original role decision.
pub(super) struct RoleProviders {
    /// Already captured remote adapters; local service dispatch never falls back to these.
    pub(super) adapters: BTreeMap<ActorId, Arc<dyn Provider>>,
    /// Selects the existing configured entrypoint rather than the explicit fixture injection port.
    pub(super) configured: bool,
}

/// Original service request context for one actual response, never a later plan snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoleDecisionContext {
    pub(super) inference: InferenceId,
    pub(super) integration_sources: Vec<super::plan_sources::PlanSource>,
    pub(super) plan: Option<ironloom_process_graph::factory::PlanRevision>,
    pub(super) approval: Option<ironloom_process_graph::factory::PlanApproval>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) commit_round: Option<Box<AssignmentDecisionRound>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) repair: Option<Box<finalization::RepairContext>>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Current focused worker context and its prepared response, independent from viewer history.
pub(super) struct RoleDialog {
    pub(super) worker_id: WorkerId,
    pub(super) assignment_id: AssignmentId,
    pub(super) role_id: ActorId,
    pub(super) revision: Counter,
    pub(super) messages: Vec<InferenceMessage>,
    pub(super) request: Option<InferenceRequest>,
    pub(super) request_context: Option<Box<RoleDecisionContext>>,
    pub(super) call_contexts: BTreeMap<ToolCallId, RoleDecisionContext>,
    pub(super) last_item: Option<ItemId>,
}
impl validation::Validate for RoleDialog {
    fn validate(&self) -> Result<(), validation::ValidationErrors> {
        validation::positive("revision", self.revision)?;
        if self.messages.is_empty()
            || match (&self.request, &self.request_context) {
                (Some(request), Some(context)) => request.inference_id != context.inference,
                (None, None) => false,
                _ => true,
            }
            || self.call_contexts.keys().any(|id| {
                !self.messages.iter().any(|message| {
                    message
                        .tool_calls
                        .iter()
                        .any(|call| &call.tool_call_id == id)
                })
            })
            || self.request.as_ref().is_some_and(|request| {
                request.worker_id != self.worker_id || request.assignment_id != self.assignment_id
            })
        {
            return Err(validation::ValidationErrors::field(
                "dialog",
                "original_worker_binding_required",
            ));
        }
        Ok(())
    }
}
impl Wire for RoleDialog {
    fn decode(bytes: &[u8]) -> Result<Self, validation::ValidationErrors> {
        Ok((*decode::<validation::Validated<Self>>(bytes)?).clone())
    }
}

fn bind_call_contexts(
    dialog: &mut RoleDialog,
    inference: &InferenceId,
    calls: &[ToolInvocation],
) -> Result<(), ServiceError> {
    let context = dialog
        .request_context
        .as_deref()
        .filter(|context| &context.inference == inference)
        .ok_or(ServiceError::Unavailable)?;
    if calls.iter().any(|call| {
        dialog
            .call_contexts
            .get(&call.tool_call_id)
            .is_some_and(|original| original != context)
    }) {
        return Err(ServiceError::Conflict);
    }
    for call in calls {
        dialog
            .call_contexts
            .insert(call.tool_call_id.clone(), context.clone());
    }
    Ok(())
}

/// Actual unresolved calls in transcript order; completed correlated results never replay effects.
pub(super) fn pending_role_calls(dialog: &RoleDialog) -> Vec<ToolInvocation> {
    let mut pending = vec![];
    for message in &dialog.messages {
        pending.extend(message.tool_calls.clone());
        if let Some(result) = &message.tool_result {
            pending.retain(|call| call.tool_call_id != result.tool_call_id);
        }
    }
    pending
}

impl FactoryBackend {
    /// Executes one configured role response with a durable focused dialog independent of its caller.
    /// Pending tool results, uncertain requests and changed selection never trigger another response.
    pub fn start_role_response(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        role: ActorId,
        brief: String,
        providers: BTreeMap<ActorId, Arc<dyn Provider>>,
    ) -> tokio::task::JoinHandle<
        Result<ironloom_supervisor::response::CompletedResponse, ServiceError>,
    > {
        self.start_role_response_with(
            claim,
            worker,
            role,
            brief,
            RoleProviders {
                adapters: providers,
                configured: false,
            },
        )
    }

    /// Preserves explicit injection while composing local ownership only for configured dispatch.
    pub(super) fn start_role_response_with(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        role: ActorId,
        brief: String,
        dispatch: RoleProviders,
    ) -> tokio::task::JoinHandle<
        Result<ironloom_supervisor::response::CompletedResponse, ServiceError>,
    > {
        tokio::spawn(
            async move {
                let (run, mut dialog) = self.role_dialog(&claim, &worker, &role, &brief).await?;
                let providers = dispatch.adapters;
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let mut providers = providers;
                let needs_provider = match dialog.request.as_ref() {
                    Some(request) => self
                        .store
                        .inference_record(&request.inference_id)
                        .await
                        .map_err(database)?
                        .is_none(),
                    None => true,
                };
                // Only an actual prepared reviewer acquires this boundary. A completed original
                // response may still resolve its immutable historical Review call after drift.
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if needs_provider
                    && self
                        .store
                        .get(review::REVIEW_WORKER_KIND, &actor(worker.as_str())?)
                        .await
                        .map_err(database)?
                        .is_some()
                {
                    self.require_assignment_review_target(&claim, &worker)
                        .await?;
                }
                if needs_provider
                    && self
                        .store
                        .get(tasks::TASK_WORKER_KIND, &actor(worker.as_str())?)
                        .await
                        .map_err(database)?
                        .is_some()
                {
                    self.require_task_request(&claim, &run, &worker).await?;
                }
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if needs_provider {
                    let repair = match &dialog.request_context {
                        Some(context) => context.repair.clone(),
                        None => self.assignment_repair_context(&claim, &worker).await?,
                    };
                    if let Some(repair) = &repair {
                        let (mut batch, _) = self.finalization_batch(&claim, &worker).await?;
                        self.require_repair_context(&mut batch, &claim, repair)
                            .await?;
                    }
                    let original = match &dialog.request_context {
                        Some(context) => context.commit_round.as_deref().cloned(),
                        None => self.assignment_commit_round(&claim, &worker).await?,
                    };
                    if repair.is_none()
                        && let Some(round) = original
                    {
                        self.require_assignment_commit_round(&claim, &round).await?;
                    }
                }
                let (_, profile) =
                    ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, &role)
                        .map_err(ServiceError::Validation)?;
                // Saved completed/uncertain requests never acquire or launch another physical load.
                if dispatch.configured && needs_provider && profile.engine.is_some() {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    {
                        let owner = self
                            .local_engines
                            .upgrade()
                            .ok_or(ServiceError::Unavailable)?;
                        let preparation = owner
                            .prepare_role_state(
                                self.clone(),
                                claim.clone(),
                                worker.clone(),
                                role.clone(),
                                &brief,
                            )
                            .await?;
                        let provider = match preparation {
                            crate::local_engines::LocalPreparation::Ready(provider) => provider,
                            crate::local_engines::LocalPreparation::Waiting(reason, capacity) => {
                                self.wait_for_role_resources(
                                    &claim, &worker, &role, reason, &capacity,
                                )
                                .await?;
                                return Err(ServiceError::Unavailable);
                            }
                        };
                        providers.insert(profile.provider.clone(), provider);
                    }
                    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                    return Err(ServiceError::Unavailable);
                }
                let request = match dialog.request.clone() {
                    Some(request) => request,
                    None => {
                        let (request, context) = self.role_request(&claim, &run, &dialog).await?;
                        dialog.request = Some(request.clone());
                        dialog.request_context = Some(context);
                        self.save_role_dialog(&claim, &run, &mut dialog).await?;
                        request
                    }
                };
                let response = match self
                    .store
                    .inference_record(&request.inference_id)
                    .await
                    .map_err(database)?
                {
                    None => {
                        let result = self
                            .clone()
                            .start_response(claim.clone(), role, request.clone(), providers)
                            .await
                            .map_err(|_| ServiceError::Unavailable)?;
                        match result {
                            Ok(response) => response,
                            Err(error) => {
                                // An admission failure without a committed inference identity performed
                                // no provider I/O. Rebuild fresh instructions at the next boundary.
                                if self
                                    .store
                                    .inference_record(&request.inference_id)
                                    .await
                                    .map_err(database)?
                                    .is_none()
                                {
                                    dialog.request = None;
                                    dialog.request_context = None;
                                    self.save_role_dialog(&claim, &run, &mut dialog).await?;
                                }
                                return Err(error);
                            }
                        }
                    }
                    Some(record) => {
                        if record.assignment != run.assignment_id
                            || record.worker != worker
                            || record.request != value(&request)?
                            || record.state != InferenceState::Completed
                        {
                            return Err(ServiceError::Conflict);
                        }
                        let snapshot = self.role_snapshot(&run).await?;
                        let rows = self
                            .store
                            .history_items(
                                &run.conversation_id,
                                snapshot.cursor.sequence.get(),
                                &run.turn_id,
                                std::slice::from_ref(&request.item_id),
                            )
                            .await
                            .map_err(database)?;
                        let item: HistoryItem =
                            read(rows.into_iter().next().ok_or(ServiceError::Unavailable)?)?;
                        if item.message.role != MessageRole::Assistant {
                            return Err(ServiceError::Unavailable);
                        }
                        let usage = record
                            .outcome
                            .as_ref()
                            .and_then(|outcome| outcome.get("usage"))
                            .filter(|usage| !usage.is_null())
                            .map(|usage| read(usage.clone()))
                            .transpose()?;
                        ironloom_supervisor::response::CompletedResponse {
                            text: item.message.text.clone(),
                            calls: item.message.tool_calls.clone(),
                            usage,
                        }
                    }
                };
                bind_call_contexts(&mut dialog, &request.inference_id, &response.calls)?;
                dialog.messages.push(
                    InferenceMessage::new(InferenceMessageData {
                        role: MessageRole::Assistant,
                        text: response.text.clone(),
                        tool_calls: response.calls.clone(),
                        tool_result: None,
                    })
                    .map_err(ServiceError::Validation)?,
                );
                dialog.request = None;
                dialog.request_context = None;
                dialog.last_item = Some(request.item_id.clone());
                self.save_role_dialog(&claim, &run, &mut dialog).await?;
                Ok(response)
            }
            .in_current_span()
            .with_current_subscriber(),
        )
    }
    /// Reads the owning conversation snapshot for an already checked background assignment.
    pub(super) async fn role_snapshot(
        &self,
        run: &AssignmentRun,
    ) -> Result<ConversationSnapshot, ServiceError> {
        conversations::stored_snapshot(
            self.store
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )
    }
    /// Opens or creates exactly this worker and original focused brief under its claim.
    pub(super) async fn role_dialog(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        role: &ActorId,
        brief: &str,
    ) -> Result<(AssignmentRun, RoleDialog), ServiceError> {
        validation::required("brief", brief).map_err(ServiceError::Validation)?;
        let run = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        self.role_authority(claim, &run).await?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.prepare_repair_continuation(claim, worker).await?;
        if !run.next_roles.contains(role) {
            return Err(ServiceError::Conflict);
        }
        ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, role)
            .map_err(ServiceError::Validation)?;
        if let Some(record) = self
            .store
            .get(ROLE_DIALOG, &actor(worker.as_str())?)
            .await
            .map_err(database)?
        {
            let dialog: RoleDialog =
                serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
            if dialog.worker_id != *worker
                || dialog.assignment_id != run.assignment_id
                || dialog.role_id != *role
                || dialog.revision.get() != record.revision
                || record.project.as_ref() != Some(&run.project_id)
                || record.assignment.as_ref() != Some(&run.assignment_id)
                || dialog
                    .messages
                    .first()
                    .and_then(|message| message.text.as_deref())
                    != Some(brief)
            {
                return Err(ServiceError::Conflict);
            }
            return Ok((run, dialog));
        }
        let mut dialog = RoleDialog {
            worker_id: worker.clone(),
            assignment_id: run.assignment_id.clone(),
            role_id: role.clone(),
            revision: Counter::new(0),
            messages: vec![
                InferenceMessage::new(InferenceMessageData {
                    role: MessageRole::User,
                    text: Some(brief.into()),
                    tool_calls: vec![],
                    tool_result: None,
                })
                .map_err(ServiceError::Validation)?,
            ],
            request: None,
            request_context: None,
            call_contexts: BTreeMap::new(),
            last_item: None,
        };
        self.save_role_dialog(claim, &run, &mut dialog).await?;
        Ok((run, dialog))
    }
    /// Rechecks owning node/assignment and the original human's current operation grant.
    pub(super) async fn role_authority(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
    ) -> Result<(), ServiceError> {
        if run.assignment_id != claim.assignment_id
            || run.owner_node != self.infrastructure.node_id
            || run.owner_node != claim.node_id
            || run.project_id != claim.project_id
        {
            return Err(forbidden());
        }
        self.require(
            &run.operator_id,
            Resource::new(ResourceData {
                kind: ResourceKind::Assignment,
                id: actor(run.assignment_id.as_str())?,
                project_id: Some(run.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            Permission::Operate,
        )
        .await
    }
    /// Compare-and-swaps one worker context under the current live claim and assignment lock.
    pub(super) async fn save_role_dialog(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &mut RoleDialog,
    ) -> Result<(), ServiceError> {
        self.role_authority(claim, run).await?;
        let previous = dialog.revision;
        let mut next = dialog.clone();
        next.revision = Counter::new(
            previous
                .get()
                .checked_add(1)
                .ok_or(ServiceError::Conflict)?,
        );
        let body = serde_json::to_value(&next).map_err(|_| ServiceError::Unavailable)?;
        let command = CommandId::new(format!(
            "role-{}-{}",
            dialog.worker_id.as_str(),
            next.revision.get()
        ))
        .map_err(|_| ServiceError::Unavailable)?;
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
            Operation::Replay(_) => {
                *dialog = next;
                return Ok(());
            }
            Operation::Write(mut batch) => {
                batch.require_dispatch(claim).await.map_err(database)?;
                self.role_authority(claim, run).await?;
                let current = stored_run(
                    batch
                        .get("assignment", &actor(run.assignment_id.as_str())?)
                        .await
                        .map_err(database)?
                        .ok_or(ServiceError::Unavailable)?,
                    &run.assignment_id,
                )?;
                if current.pause_requested
                    || !matches!(
                        current.state,
                        ironloom_queue::factory::ExecutionState::Queued
                            | ironloom_queue::factory::ExecutionState::Running
                    )
                    || !current.next_roles.contains(&dialog.role_id)
                {
                    return Err(ServiceError::Conflict);
                }
                batch
                    .put(
                        ROLE_DIALOG,
                        &actor(dialog.worker_id.as_str())?,
                        Some(&run.project_id),
                        Some(&actor(run.assignment_id.as_str())?),
                        if previous.get() == 0 {
                            None
                        } else {
                            Some(previous.get())
                        },
                        &body,
                    )
                    .await
                    .map_err(database)?;
                (*batch).commit(&body).await.map_err(database)?;
            }
        }
        *dialog = next;
        Ok(())
    }
    async fn role_request(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &RoleDialog,
    ) -> Result<(InferenceRequest, Box<RoleDecisionContext>), ServiceError> {
        let (configured, profile) = ironloom_supervisor::workflow::configured_role(
            &run.roles,
            &run.models,
            &dialog.role_id,
        )
        .map_err(ServiceError::Validation)?;
        if let Some(scope) = self
            .store
            .get("role_scope", &actor(dialog.worker_id.as_str())?)
            .await
            .map_err(database)?
        {
            let paths: ironloom_worktrees::factory::WorkerPaths = read(
                scope
                    .body
                    .get("paths")
                    .cloned()
                    .ok_or(ServiceError::Unavailable)?,
            )?;
            if scope.project.as_ref() != Some(&run.project_id)
                || scope.assignment.as_ref() != Some(&run.assignment_id)
                || paths.assignment_id != run.assignment_id
                || paths.worker_id != dialog.worker_id
            {
                return Err(ServiceError::Unavailable);
            }
            if !paths.write_files.is_empty() || !paths.write_directories.is_empty() {
                let snapshot = self.role_snapshot(run).await?;
                let plan = snapshot
                    .plan
                    .as_ref()
                    .ok_or(ServiceError::ApprovalRequired)?;
                let approval = snapshot
                    .approval
                    .as_ref()
                    .ok_or(ServiceError::ApprovalRequired)?;
                ironloom_supervisor::workflow::approve(
                    plan,
                    approval,
                    &approval.approved_by,
                    &run.project_id,
                )
                .map_err(ServiceError::Validation)?;
                let binding = serde_json::json!({"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash});
                if scope.body.get("plan") != Some(&binding)
                    || !plan.model_assignments.contains(&profile.profile_id)
                {
                    return Err(ServiceError::ApprovalRequired);
                }
            }
        }
        let copy_record = self
            .store
            .get(
                "instruction_copy",
                &actor(&format!(
                    "{}:{}",
                    run.assignment_id.as_str(),
                    configured.instructions_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let copy: ironloom_process_graph::factory::InstructionCopy = read(copy_record.body)?;
        if copy.assignment_id != run.assignment_id
            || copy.instruction_id != configured.instructions_id
            || copy_record.project.as_ref() != Some(&run.project_id)
            || copy_record.assignment.as_ref() != Some(&run.assignment_id)
        {
            return Err(ServiceError::Unavailable);
        }
        let mut messages = vec![
            InferenceMessage::new(InferenceMessageData {
                role: MessageRole::Developer,
                text: Some(copy.content.clone()),
                tool_calls: vec![],
                tool_result: None,
            })
            .map_err(ServiceError::Validation)?,
        ];
        let mut lessons = vec![];
        let mut after = None;
        loop {
            let page = self
                .lessons_for(
                    &run.operator_id,
                    LessonQuery::new(LessonQueryData {
                        project_id: run.project_id.clone(),
                        assignment_id: Some(run.assignment_id.clone()),
                        scope: None,
                        after,
                        limit: Counter::new(MAX_SESSION_PAGE),
                    })
                    .map_err(ServiceError::Validation)?,
                )
                .await?;
            lessons.extend(page.lessons.clone());
            after = page.next_after.clone();
            if after.is_none() {
                break;
            }
        }
        let mut answers = vec![];
        let mut after = None;
        loop {
            let rows = self
                .store
                .assignment_records(
                    "remembered_answer",
                    &run.assignment_id,
                    after.as_ref(),
                    MAX_SESSION_PAGE as u32,
                )
                .await
                .map_err(database)?;
            let exhausted = rows.len() < MAX_SESSION_PAGE as usize;
            for (id, record) in rows {
                after = Some(id);
                let answer: ironloom_storage::factory::RememberedAnswer = read(record.body)?;
                if answer.project_id != run.project_id
                    || answer.assignment_id.as_ref() != Some(&run.assignment_id)
                    || record.project.as_ref() != Some(&run.project_id)
                    || record.assignment.as_ref() != Some(&run.assignment_id)
                {
                    return Err(ServiceError::Unavailable);
                }
                answers.push(answer);
            }
            if exhausted {
                break;
            }
        }
        let snapshot = self.role_snapshot(run).await?;
        let original_plan = snapshot.plan.clone();
        let original_approval = snapshot.approval.clone();
        let integration_sources = Box::pin(self.plan_sources(run, &dialog.worker_id)).await?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let repair = self
            .assignment_repair_context(claim, &dialog.worker_id)
            .await?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let commit_round = if repair.is_some() {
            None
        } else {
            self.assignment_commit_round(claim, &dialog.worker_id)
                .await?
                .map(Box::new)
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(round) = &commit_round {
            self.require_assignment_commit_round(claim, round).await?;
        }
        let context = serde_json::json!({"applicable_lessons":lessons,"assignment_answers":answers,"plan":original_plan,"approval":original_approval,"integration_sources":integration_sources});
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let context = {
            let mut context = context;
            if let Some(repair) = &repair {
                context["repair"] = value(repair)?;
            }
            if let Some(round) = &commit_round {
                context["commit_round"] = value(round)?;
            }
            context
        };
        messages.push(
            InferenceMessage::new(InferenceMessageData {
                role: MessageRole::System,
                text: Some(context.to_string()),
                tool_calls: vec![],
                tool_result: None,
            })
            .map_err(ServiceError::Validation)?,
        );
        messages.extend(dialog.messages.clone());
        let local = if profile.engine.is_some() {
            self.authorize_role_worker(claim, run, &dialog.role_id, &dialog.worker_id)
                .await?;
            Some(
                Box::pin(self.bind_engine_request(
                    run.origin_session.clone(),
                    claim.clone(),
                    dialog.worker_id.clone(),
                    dialog.role_id.clone(),
                ))
                .await?,
            )
        } else {
            None
        };
        let selection = if let Some(binding) = &local {
            binding.load.selection.clone()
        } else {
            ModelSelection::new(ModelSelectionData {
                profile_id: profile.profile_id.clone(),
                provider: profile.provider.clone(),
                billing: profile.billing.clone(),
                model_id: profile.model_id.clone(),
                revision: None,
                quantization: None,
                checkpoint_hash: None,
                engine: None,
                credential_id: profile.credential_id.clone(),
                reasoning_effort: configured.reasoning_effort.clone(),
                devices: vec![],
            })
            .map_err(ServiceError::Validation)?
        };
        let request = InferenceRequest::new(InferenceRequestData {
            inference_id: InferenceId::new(uuid::Uuid::new_v4().to_string())
                .map_err(|_| ServiceError::Unavailable)?,
            assignment_id: run.assignment_id.clone(),
            worker_id: dialog.worker_id.clone(),
            turn_id: run.turn_id.clone(),
            item_id: ItemId::new(uuid::Uuid::new_v4().to_string())
                .map_err(|_| ServiceError::Unavailable)?,
            selection,
            controls: profile.generation_controls.clone(),
            engine_options: local.map(|binding| binding.load.options.clone()),
            messages,
            tools: vec![
                ironloom_supervisor::tools::definition().map_err(ServiceError::Validation)?,
                ironloom_supervisor::workspace_tools::definition()
                    .map_err(ServiceError::Validation)?,
                ironloom_supervisor::commands::definition().map_err(ServiceError::Validation)?,
            ],
        })
        .map_err(ServiceError::Validation)?;
        let context = Box::new(RoleDecisionContext {
            integration_sources,
            inference: request.inference_id.clone(),
            plan: original_plan,
            approval: original_approval,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            commit_round,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            repair,
        });
        Ok((request, context))
    }
}

#[cfg(test)]
mod decision_context_tests {
    use super::*;
    fn dialog() -> RoleDialog {
        RoleDialog {
            worker_id: WorkerId::new("worker").unwrap(),
            assignment_id: AssignmentId::new("assignment").unwrap(),
            role_id: ActorId::new("role").unwrap(),
            revision: Counter::new(1),
            messages: vec![
                InferenceMessage::new(InferenceMessageData {
                    role: MessageRole::User,
                    text: Some("Original brief".into()),
                    tool_calls: vec![],
                    tool_result: None,
                })
                .unwrap(),
            ],
            request: None,
            request_context: None,
            call_contexts: BTreeMap::new(),
            last_item: None,
        }
    }
    fn context(inference: &str) -> RoleDecisionContext {
        RoleDecisionContext {
            integration_sources: vec![],
            inference: InferenceId::new(inference).unwrap(),
            plan: None,
            approval: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            commit_round: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            repair: None,
        }
    }
    fn call(id: &str) -> ToolInvocation {
        ToolInvocation::new(ToolInvocationData {
            tool_call_id: ToolCallId::new(id).unwrap(),
            name: ActorId::new("workflow").unwrap(),
            arguments: serde_json::json!({"action":"delegate_task","task_id":"task"}),
        })
        .unwrap()
    }
    #[test]
    fn missing_or_foreign_response_never_creates_a_task_context() {
        let mut dialog = dialog();
        let original = context("original");
        let call = call("call");
        assert!(matches!(
            bind_call_contexts(
                &mut dialog,
                &original.inference,
                std::slice::from_ref(&call)
            ),
            Err(ServiceError::Unavailable)
        ));
        dialog.request_context = Some(Box::new(context("foreign")));
        assert!(matches!(
            bind_call_contexts(&mut dialog, &original.inference, &[call]),
            Err(ServiceError::Unavailable)
        ));
        assert!(dialog.call_contexts.is_empty());
    }
    #[test]
    fn another_response_cannot_retarget_a_call_or_partially_bind_its_batch() {
        let mut dialog = dialog();
        let original = context("original");
        dialog.request_context = Some(Box::new(original.clone()));
        let call = call("call");
        bind_call_contexts(
            &mut dialog,
            &original.inference,
            std::slice::from_ref(&call),
        )
        .unwrap();
        let next = context("next");
        dialog.request_context = Some(Box::new(next.clone()));
        assert!(matches!(
            bind_call_contexts(
                &mut dialog,
                &next.inference,
                &[self::call("new"), call.clone()]
            ),
            Err(ServiceError::Conflict)
        ));
        assert_eq!(dialog.call_contexts.len(), 1);
        assert_eq!(
            dialog.call_contexts.get(&call.tool_call_id),
            Some(&original)
        );
    }
}
