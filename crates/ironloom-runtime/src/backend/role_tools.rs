//! Workflow tool effects retain their original call identity across human waits and restart.
use super::*;
use assignments::AssignmentRun;
use ironloom_models::factory::{
    InferenceMessage, InferenceMessageData, MessageRole, ToolInvocation, ToolResult,
    ToolResultData, ToolResultStatus,
};
use ironloom_process_graph::factory::{PlanRevision, PlanRevisionData};
use ironloom_storage::postgres::dispatch::DispatchLease;
use ironloom_supervisor::tools::WorkflowActionData as WorkflowAction;
use ironloom_workers::factory::{PendingQuestion, PendingQuestionData};
use roles::RoleDialog;
use tracing::{Instrument, instrument::WithSubscriber};

const ROLE_CALL: &str = "role_call";
/// One role decision's scheduler result; human waits do not assert assignment completion.
pub enum RoleStep {
    /// A normalized response was persisted; the next decision may resolve its tools.
    Response(ironloom_supervisor::response::CompletedResponse),
    /// One correlated tool result was committed; the next decision is ready.
    Progress,
    /// The service awaits a durable human decision; the executor claim was released.
    Waiting,
    /// The assigning role waits for this focused child worker's actual outcome.
    Delegated(WorkerId),
    /// This role's task ended; assignment validation and delivery remain separate authorities.
    Completed(String),
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Effect {
    Question(PendingQuestion),
    Plan(PlanRevision),
    Delegate {
        worker: WorkerId,
        role: ActorId,
        brief: String,
        paths: ironloom_worktrees::factory::WorkerPaths,
    },
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Review {
        target: Box<AssignmentReview>,
        decision: ironloom_gates::factory::ReviewDecision,
        summary: String,
    },
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    CommitSource {
        round: Box<AssignmentDecisionRound>,
        paths: Vec<String>,
        message: String,
    },
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    IntegrateSource {
        round: Box<AssignmentDecisionRound>,
        message: String,
    },
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    FinalizeIntegration {
        round: Box<AssignmentDecisionRound>,
        paths: Vec<String>,
        message: String,
    },
    Task {
        task_id: WorkItemId,
        context: Option<Box<tasks::ApprovedTaskContext>>,
    },
    Denied(String),
    Complete(String),
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallIntent {
    worker: WorkerId,
    assignment: AssignmentId,
    invocation: ToolInvocation,
    effect: Effect,
}
impl validation::Validate for CallIntent {
    fn validate(&self) -> Result<(), validation::ValidationErrors> {
        let valid = match &self.effect {
            Effect::Plan(plan) => {
                ironloom_process_graph::plan::content_hash(plan)? == plan.content_hash
            }
            Effect::Question(question) => question.assignment_id == self.assignment,
            Effect::Delegate { worker, paths, .. } => {
                paths.worker_id == *worker && paths.assignment_id == self.assignment
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Effect::Review { target, decision, summary } => {
                target.worker() == &self.worker
                    && target.content().content.assignment_id == self.assignment
                    && ironloom_supervisor::tools::action(&self.invocation).is_ok_and(|action| {
                        matches!(&*action, WorkflowAction::Review {decision: original, summary: explanation} if original == decision && explanation == summary)
                    })
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Effect::CommitSource {round, paths, message} => {
                validation::Validate::validate(round.as_ref())?;
                round.is_source_commit() && round.worker() == &self.worker && round.review().target().content().content.assignment_id == self.assignment
                    && ironloom_supervisor::tools::action(&self.invocation).is_ok_and(|action| matches!(&*action,WorkflowAction::CommitSource {paths: original,message: text} if original == paths && text == message))
            }
            #[cfg(any(target_os="linux", target_os="macos"))]
            Effect::IntegrateSource {round,message} => {
                validation::Validate::validate(round.as_ref())?;
                round.worker()==&self.worker && round.integration_target().is_some()
                    && round.review().target().content().content.assignment_id==self.assignment
                    && ironloom_supervisor::tools::action(&self.invocation).is_ok_and(|action| matches!(&*action,WorkflowAction::IntegrateSource {message:text} if text==message))
            },
            #[cfg(any(target_os="linux", target_os="macos"))]
            Effect::FinalizeIntegration {round,paths,message} => {
                validation::Validate::validate(round.as_ref())?;
                round.worker()==&self.worker && round.integration_materialization().is_some()
                    && round.review().target().content().content.assignment_id==self.assignment
                    && ironloom_supervisor::tools::action(&self.invocation).is_ok_and(|action| matches!(&*action,WorkflowAction::FinalizeIntegration {paths:original,message:text} if original==paths && text==message))
            },
            Effect::Task {task_id, context} => {
                if let Some(context) = context { validation::Validate::validate(context.as_ref())?; }
                context.as_ref().is_none_or(|context| &context.task.task_id == task_id)
                    && ironloom_supervisor::tools::action(&self.invocation).is_ok_and(|action| matches!(&*action, WorkflowAction::DelegateTask {task_id: original} if original == task_id))
            }
            Effect::Denied(summary) | Effect::Complete(summary) => !summary.trim().is_empty(),
        };
        if !valid {
            return Err(validation::ValidationErrors::field(
                "intent",
                "original_effect_binding_required",
            ));
        }
        Ok(())
    }
}
impl Wire for CallIntent {
    fn decode(bytes: &[u8]) -> Result<Self, validation::ValidationErrors> {
        Ok((*decode::<validation::Validated<Self>>(bytes)?).clone())
    }
}
impl FactoryBackend {
    /// Proves a real successful original Complete and no unfinished request or tool call.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn require_completed_role_call(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        summary: &str,
    ) -> Result<ToolCallId, ServiceError> {
        if dialog.request.is_some() || dialog.assignment_id != run.assignment_id {
            return Err(ServiceError::Conflict);
        }
        let mut pending = BTreeMap::new();
        let mut completion = None;
        for message in &dialog.messages {
            for call in &message.tool_calls {
                pending.insert(call.tool_call_id.clone(), call);
            }
            if let Some(result) = &message.tool_result {
                let call = pending
                    .remove(&result.tool_call_id)
                    .ok_or(ServiceError::Conflict)?;
                if result.status == ToolResultStatus::Succeeded && ironloom_supervisor::tools::action(call).is_ok_and(|action|
                    matches!(&*action, WorkflowAction::Complete {summary: original} if original == summary)) {
                    completion = Some(call);
                }
            }
        }
        if !pending.is_empty() {
            return Err(ServiceError::Conflict);
        }
        let call = completion.ok_or(ServiceError::Conflict)?;
        if !dialog.call_contexts.contains_key(&call.tool_call_id) {
            return Err(ServiceError::Conflict);
        }
        let saved = batch
            .get(
                ROLE_CALL,
                &actor(&format!(
                    "{}:{}",
                    dialog.worker_id.as_str(),
                    call.tool_call_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let intent: CallIntent = read(saved.body)?;
        if saved.project.as_ref() != Some(&run.project_id)
            || saved.assignment.as_ref() != Some(&run.assignment_id)
            || intent.worker != dialog.worker_id
            || intent.assignment != run.assignment_id
            || intent.invocation != *call
            || !matches!(intent.effect,Effect::Complete(original) if original == summary)
        {
            return Err(ServiceError::Conflict);
        }
        Ok(call.tool_call_id.clone())
    }

    /// Validates the saved repair Question and its immutable focused decision before yield.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn repair_question_context(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        origin: &PlanRoleOrigin,
        question: &PendingQuestion,
    ) -> Result<finalization::RepairContext, ServiceError> {
        let dialog: RoleDialog = read(
            batch
                .get("role_dialog", &actor(origin.worker.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?
                .body,
        )?;
        let intent: CallIntent = read(
            batch
                .get(
                    ROLE_CALL,
                    &actor(&format!(
                        "{}:{}",
                        origin.worker.as_str(),
                        origin.tool_call.as_str()
                    ))?,
                )
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?
                .body,
        )?;
        if dialog.assignment_id != run.assignment_id
            || intent.worker != origin.worker
            || intent.assignment != run.assignment_id
            || intent.invocation.tool_call_id != origin.tool_call
            || !roles::pending_role_calls(&dialog).contains(&intent.invocation)
            || !matches!(&intent.effect, Effect::Question(original) if original == question)
        {
            return Err(ServiceError::Conflict);
        }
        dialog
            .call_contexts
            .get(&origin.tool_call)
            .and_then(|context| context.repair.as_deref())
            .cloned()
            .ok_or(ServiceError::Conflict)
    }
    /// A yielded repair may deliver its saved Questions/delegations, never reopen old native calls.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn require_repair_resume_dialog(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        worker: &WorkerId,
        questions: &BTreeSet<ToolCallId>,
        expected: &finalization::RepairContext,
    ) -> Result<(), ServiceError> {
        let dialog: RoleDialog = read(
            batch
                .get("role_dialog", &actor(worker.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?
                .body,
        )?;
        if dialog.worker_id != *worker
            || dialog.assignment_id != run.assignment_id
            || dialog.request.is_some()
        {
            return Err(ServiceError::Conflict);
        }
        for call in roles::pending_role_calls(&dialog) {
            if dialog
                .call_contexts
                .get(&call.tool_call_id)
                .and_then(|context| context.repair.as_deref())
                != Some(expected)
            {
                return Err(ServiceError::Conflict);
            }
            let saved = batch
                .get(
                    ROLE_CALL,
                    &actor(&format!(
                        "{}:{}",
                        worker.as_str(),
                        call.tool_call_id.as_str()
                    ))?,
                )
                .await
                .map_err(database)?;
            let Some(saved) = saved else {
                // A second Ask in the same OLD response was never admitted before the first
                // Question yielded. Its immutable old context must resolve Denied, not publish
                // a new Question. role_call_intent performs that exact binding check.
                if ironloom_supervisor::tools::action(&call)
                    .is_ok_and(|action| matches!(&*action, WorkflowAction::Ask { .. }))
                {
                    continue;
                }
                return Err(ServiceError::Conflict);
            };
            let intent: CallIntent = read(saved.body)?;
            if intent.worker != *worker
                || intent.assignment != run.assignment_id
                || intent.invocation != call
                || !match intent.effect {
                    Effect::Question(_) => questions.contains(&call.tool_call_id),
                    Effect::Task {
                        context: Some(task),
                        ..
                    } => task.delegator == *worker && task.plan.project_id == run.project_id,
                    _ => false,
                }
            {
                return Err(ServiceError::Conflict);
            }
        }
        Ok(())
    }
    /// Checks publication against the immutable service-bound intent and its actual producer.
    pub(super) async fn require_original_plan_intent(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        plan: &PlanRevision,
        origin: &PlanRoleOrigin,
    ) -> Result<(), ServiceError> {
        let key = actor(&format!(
            "{}:{}",
            origin.worker.as_str(),
            origin.tool_call.as_str()
        ))?;
        let record = batch
            .get(ROLE_CALL, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let intent: CallIntent = read(record.body)?;
        if record.project.as_ref() != Some(&run.project_id)
            || record.assignment.as_ref() != Some(&run.assignment_id)
            || intent.worker != origin.worker
            || intent.assignment != run.assignment_id
            || intent.invocation.tool_call_id != origin.tool_call
            || !matches!(&intent.effect, Effect::Plan(original) if original == plan)
        {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }

    /// Records correction for the actual plan-producing dialog/call, preserving its original intent.
    pub(super) async fn request_plan_replan(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        plan: &PlanRevision,
        text: &str,
    ) -> Result<(), ServiceError> {
        let record = batch
            .get("workflow_plan", &actor(plan.plan_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let origin: PlanOrigin = read(record.body)?;
        if record.project.as_ref() != Some(&run.project_id)
            || record.assignment.as_ref() != Some(&run.assignment_id)
            || origin.conversation_id != run.conversation_id
            || origin.revision != Some(plan.revision)
        {
            return Err(ServiceError::Conflict);
        }
        let origin = origin.role.ok_or(ServiceError::Conflict)?;
        let record = batch
            .get(
                ROLE_CALL,
                &actor(&format!(
                    "{}:{}",
                    origin.worker.as_str(),
                    origin.tool_call.as_str()
                ))?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let intent: CallIntent = read(record.body)?;
        if record.project.as_ref() != Some(&run.project_id)
            || record.assignment.as_ref() != Some(&run.assignment_id)
            || intent.worker != origin.worker
            || intent.assignment != run.assignment_id
            || intent.invocation.tool_call_id != origin.tool_call
            || !matches!(&intent.effect, Effect::Plan(original) if original == plan)
        {
            return Err(ServiceError::Conflict);
        }
        let record = batch
            .get("role_dialog", &actor(origin.worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let dialog: RoleDialog = read(record.body)?;
        if record.project.as_ref() != Some(&run.project_id)
            || record.assignment.as_ref() != Some(&run.assignment_id)
            || dialog.assignment_id != run.assignment_id
            || dialog.worker_id != origin.worker
        {
            return Err(ServiceError::Conflict);
        }
        let mut pending = Vec::new();
        for message in &dialog.messages {
            pending.extend(
                message
                    .tool_calls
                    .iter()
                    .map(|call| call.tool_call_id.clone()),
            );
            if let Some(result) = &message.tool_result {
                pending.retain(|call| call != &result.tool_call_id);
            }
        }
        if !pending.contains(&origin.tool_call) {
            return Err(ServiceError::Conflict);
        }
        let key = actor(&format!(
            "{}:{}",
            plan.plan_id.as_str(),
            plan.revision.get()
        ))?;
        let previous = batch.get("plan_replan", &key).await.map_err(database)?;
        batch
            .put(
                "plan_replan",
                &key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                previous.map(|record| record.revision),
                &value(&PlanReplan {
                    plan: plan.clone(),
                    origin,
                    text: text.to_owned(),
                })?,
            )
            .await
            .map_err(database)?;
        Ok(())
    }
    /// Advances one durable role decision. All tool calls come from its completed stored response.
    /// This method never infers assignment success from a provider completion or a role report.
    pub fn advance_role(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        providers: BTreeMap<ActorId, Arc<dyn ironloom_models::providers::Provider>>,
    ) -> BoxFuture<'static, OwnedTaskResult<RoleStep>> {
        self.advance_role_with(
            claim,
            worker,
            roles::RoleProviders {
                adapters: providers,
                configured: false,
            },
        )
    }

    /// Carries the original service adapter composition through a single persisted role step.
    pub(super) fn advance_role_with(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        providers: roles::RoleProviders,
    ) -> BoxFuture<'static, OwnedTaskResult<RoleStep>> {
        self.advance_selected_role_call(claim, worker, providers, None)
    }
    /// Selects only an actual saved delegation call behind no nondelegation barrier.
    /// Scheduler selection creates neither model proposals nor replacement call identities.
    pub(super) fn advance_selected_role_call(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        providers: roles::RoleProviders,
        selected: Option<ToolCallId>,
    ) -> BoxFuture<'static, OwnedTaskResult<RoleStep>> {
        Box::pin(async move {
            let record = self
                .store
                .get("role_dialog", &actor(worker.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            let existing: RoleDialog =
                serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
            let brief = existing
                .messages
                .first()
                .and_then(|message| message.text.as_deref())
                .ok_or(ServiceError::Unavailable)?;
            let (run, dialog) = self
                .role_dialog(&claim, &worker, &existing.role_id, brief)
                .await?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let mut dialog = dialog;
            if let Some(record) = self
                .store
                .get("role_outcome", &actor(worker.as_str())?)
                .await
                .map_err(database)?
            {
                if record.project.as_ref() != Some(&run.project_id)
                    || record.assignment.as_ref() != Some(&run.assignment_id)
                {
                    return Err(ServiceError::Unavailable.into());
                }
                let summary = record
                    .body
                    .get("summary")
                    .and_then(Value::as_str)
                    .ok_or(ServiceError::Unavailable)?
                    .to_owned();
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if roles::pending_role_calls(&dialog).iter().any(|call| {
                    dialog
                        .call_contexts
                        .get(&call.tool_call_id)
                        .is_some_and(|context| context.repair.is_some())
                }) || self
                    .assignment_repair_context(&claim, &worker)
                    .await?
                    .is_some()
                    || self
                        .commit_round_continues(&claim, &worker, record.revision)
                        .await?
                {
                    // The retained outcome remains history; only the explicit same-worker round continues.
                } else {
                    return Ok(RoleStep::Completed(summary));
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                return Ok(RoleStep::Completed(summary));
            }
            let pending = roles::pending_role_calls(&dialog);
            let remaining = pending.len();
            let selected_call = if let Some(selected) = selected {
                let position = pending
                    .iter()
                    .position(|call| call.tool_call_id == selected)
                    .ok_or(ServiceError::Conflict)?;
                if pending[..=position]
                    .iter()
                    .any(|call| !delegation_call(call))
                {
                    return Err(ServiceError::Conflict.into());
                }
                Some(pending[position].clone())
            } else {
                pending.into_iter().next()
            };
            let Some(call) = selected_call else {
                return self
                    .clone()
                    .start_role_response_with(
                        claim,
                        worker,
                        dialog.role_id,
                        brief.into(),
                        providers,
                    )
                    .await
                    .map_err(|_| ServiceError::Unavailable)?
                    .map(RoleStep::Response)
                    .map_err(Into::into);
            };
            self.require_worker(
                &run.operator_id,
                &worker,
                &run.assignment_id,
                &run.project_id,
            )
            .await?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if call.name.as_str() == ironloom_supervisor::workspace_tools::FILE_TOOL
                && dialog
                    .call_contexts
                    .get(&call.tool_call_id)
                    .is_some_and(|context| {
                        context
                            .commit_round
                            .as_ref()
                            .is_some_and(|round| !round.is_integration_repair())
                    })
                && decode::<ironloom_supervisor::workspace_tools::FileProposal>(
                    &serde_json::to_vec(&call.arguments).map_err(|_| ServiceError::Unavailable)?,
                )
                .map_err(ServiceError::Validation)?
                .writes()
            {
                self.role_tool_result_value(&claim,&run,&mut dialog,&call,ToolResult::new(ToolResultData {tool_call_id:call.tool_call_id.clone(),status:ToolResultStatus::Failed,
                    content:"Source changes require a separately prepared materialization-bound repair decision; this original Git decision permits inspection only.".into()}).map_err(ServiceError::Validation)?,None).await?;
                return Ok(RoleStep::Progress);
            }
            if call.name.as_str() == ironloom_supervisor::workspace_tools::FILE_TOOL {
                self.clone()
                    .start_role_file(claim, run, dialog, call)
                    .await
                    .map_err(|_| ServiceError::Unavailable)??;
                return Ok(RoleStep::Progress);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if call.name.as_str() == ironloom_supervisor::commands::COMMAND_TOOL
                && dialog
                    .call_contexts
                    .get(&call.tool_call_id)
                    .is_some_and(|context| {
                        context
                            .commit_round
                            .as_ref()
                            .is_some_and(|round| !round.is_integration_repair())
                    })
            {
                self.role_tool_result_value(
                    &claim,
                    &run,
                    &mut dialog,
                    &call,
                    ToolResult::new(ToolResultData {
                        tool_call_id: call.tool_call_id.clone(),
                        status: ToolResultStatus::Failed,
                        content: "Arbitrary commands are not part of this reviewed Git decision."
                            .into(),
                    })
                    .map_err(ServiceError::Validation)?,
                    None,
                )
                .await?;
                return Ok(RoleStep::Progress);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if call.name.as_str() == ironloom_supervisor::commands::COMMAND_TOOL {
                self.clone()
                    .start_role_command(claim, run, dialog, call)
                    .await
                    .map_err(|_| ServiceError::Unavailable)??;
                return Ok(RoleStep::Progress);
            }
            let intent = Box::pin(self.role_call_intent(&claim, &run, &dialog, &call)).await?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if matches!(
                &intent.effect,
                Effect::IntegrateSource { .. } | Effect::FinalizeIntegration { .. }
            ) {
                return self
                    .apply_integration_effect(claim, run, dialog, call, intent)
                    .await
                    .map_err(Into::into);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if matches!(&intent.effect, Effect::Review { .. }) {
                return self
                    .apply_review_effect(claim, run, dialog, call, intent)
                    .await
                    .map_err(Into::into);
            }
            self.apply_workflow_effect(claim, run, dialog, call, intent, remaining)
                .await
                .map_err(Into::into)
        })
    }
    // Prepared workflow effects do not inflate the preceding request/intent poll frame.
    fn apply_workflow_effect(
        self: Arc<Self>,
        claim: DispatchLease,
        run: AssignmentRun,
        mut dialog: RoleDialog,
        call: ToolInvocation,
        intent: CallIntent,
        remaining: usize,
    ) -> BoxFuture<'static, Result<RoleStep, ServiceError>> {
        let span = telemetry::worker_span(
            telemetry::WORKFLOW,
            &claim,
            &dialog.worker_id,
            &dialog.role_id,
        );
        Box::pin(async move {
            self.record_tool_context(&run, &dialog, &call).await;
            let timing = ironloom_observability::telemetry::Operation::start(telemetry::WORKFLOW);
            let result = async {
            match &intent.effect {
                Effect::Question(question) => {
                    let record = self
                        .store
                        .get("question", &actor(question.question_id.as_str())?)
                        .await
                        .map_err(database)?;
                    let Some(record) = record else {
                        self.publish_role_question(
                            &claim,
                            question.clone(),
                            &dialog.worker_id,
                            &call.tool_call_id,
                        )
                        .await?;
                        return Ok(RoleStep::Waiting);
                    };
                    let resolved: PendingQuestion = read(record.body)?;
                    if resolved.assignment_id != run.assignment_id
                        || resolved.question_id != question.question_id
                        || resolved.text != question.text
                        || record.project.as_ref() != Some(&run.project_id)
                        || record.assignment.as_ref() != Some(&run.assignment_id)
                    {
                        return Err(ServiceError::Unavailable);
                    }
                    let Some(answer) = resolved.resolved_by.as_ref() else {
                        return Ok(RoleStep::Waiting);
                    };
                    let record = self
                        .store
                        .get("remembered_answer", &actor(answer.as_str())?)
                        .await
                        .map_err(database)?
                        .ok_or(ServiceError::Unavailable)?;
                    let answer_id = answer.clone();
                    let answer: ironloom_storage::factory::RememberedAnswer = read(record.body)?;
                    if answer.answer_id != answer_id
                        || answer.assignment_id.as_ref() != Some(&run.assignment_id)
                        || answer.project_id != run.project_id
                        || answer.question != question.text
                        || record.project.as_ref() != Some(&run.project_id)
                        || record.assignment.as_ref() != Some(&run.assignment_id)
                    {
                        return Err(ServiceError::Unavailable);
                    }
                    self.role_tool_result(
                        &claim,
                        &run,
                        &mut dialog,
                        &call,
                        answer.answer.clone(),
                        None,
                    )
                    .await?;
                }
                Effect::Plan(plan) => {
                    let snapshot = self.role_snapshot(&run).await?;
                    let correction = self
                        .store
                        .get(
                            "plan_replan",
                            &actor(&format!(
                                "{}:{}",
                                plan.plan_id.as_str(),
                                plan.revision.get()
                            ))?,
                        )
                        .await
                        .map_err(database)?;
                    if let Some(record) = correction {
                        let correction: PlanReplan = read(record.body)?;
                        if record.project.as_ref() != Some(&run.project_id)
                            || record.assignment.as_ref() != Some(&run.assignment_id)
                            || correction.origin.worker != dialog.worker_id
                            || correction.origin.tool_call != call.tool_call_id
                            || correction.plan != *plan
                        {
                            return Err(ServiceError::Conflict);
                        }
                        self.role_tool_result_value(&claim, &run, &mut dialog, &call,
                            ToolResult::new(ToolResultData { tool_call_id: call.tool_call_id.clone(), status: ToolResultStatus::Failed,
                                content: format!("Human requested a revised plan. The old proposal is not approved: {}",correction.text),
                            }).map_err(ServiceError::Validation)?,None).await?;
                        return Ok(RoleStep::Progress);
                    }
                    let Some(published) = snapshot
                        .plan
                        .as_ref()
                        .filter(|published| *published == plan)
                    else {
                        self.publish_role_plan(
                            &claim,
                            plan.clone(),
                            &dialog.worker_id,
                            &call.tool_call_id,
                        )
                        .await?;
                        return Ok(RoleStep::Waiting);
                    };
                    let Some(approval) = snapshot.approval.as_ref() else {
                        return Ok(RoleStep::Waiting);
                    };
                    ironloom_supervisor::workflow::approve(
                        published,
                        approval,
                        &approval.approved_by,
                        &run.project_id,
                    )
                    .map_err(ServiceError::Validation)?;
                    self.role_tool_result(
                        &claim,
                        &run,
                        &mut dialog,
                        &call,
                        serde_json::to_string(approval).map_err(|_| ServiceError::Unavailable)?,
                        None,
                    )
                    .await?;
                }
                Effect::Denied(reason) => {
                    self.role_tool_result_value(
                        &claim,
                        &run,
                        &mut dialog,
                        &call,
                        ToolResult::new(ToolResultData {
                            tool_call_id: call.tool_call_id.clone(),
                            status: ToolResultStatus::Failed,
                            content: reason.clone(),
                        })
                        .map_err(ServiceError::Validation)?,
                        None,
                    )
                    .await?;
                }
                Effect::Task { context, .. } => {
                    self.require_worker(
                        &run.operator_id,
                        &dialog.worker_id,
                        &run.assignment_id,
                        &run.project_id,
                    )
                    .await?;
                    let Some(context) = context else {
                        self.role_tool_result_value(&claim, &run, &mut dialog, &call,
                            ToolResult::new(ToolResultData { tool_call_id: call.tool_call_id.clone(), status: ToolResultStatus::Failed, content: "Task prerequisites have not actually completed; dispatch an approved prerequisite first.".into() }).map_err(ServiceError::Validation)?,None).await?;
                        return Ok(RoleStep::Progress);
                    };
                    let paths = ironloom_worktrees::factory::WorkerPaths::new(
                        ironloom_worktrees::factory::WorkerPathsData {
                            assignment_id: run.assignment_id.clone(),
                            worker_id: context.worker.clone(),
                            write_files: context.task.write_files.clone(),
                            write_directories: context.task.write_directories.clone(),
                            artifact_area: format!("roles/{}", context.worker.as_str()),
                        },
                    )
                    .map_err(ServiceError::Validation)?;
                    match self
                        .register_task_child(&claim, &run, context, &paths)
                        .await
                    {
                        Ok(()) => {}
                        Err(ServiceError::ApprovalRequired | ServiceError::Conflict) => {
                            self.role_tool_result_value(&claim, &run, &mut dialog, &call,
                                ToolResult::new(ToolResultData {tool_call_id:call.tool_call_id.clone(),status:ToolResultStatus::Failed,content:"The original task target is no longer eligible; obtain a current approved plan and make a new decision.".into()}).map_err(ServiceError::Validation)?,None).await?;
                            return Ok(RoleStep::Progress);
                        }
                        Err(error) => return Err(error),
                    }
                    let (child_run, _) = self
                        .role_dialog(
                            &claim,
                            &context.worker,
                            &context.task.role_id,
                            &context.task.brief,
                        )
                        .await?;
                    // The mapped task and source scope are durable before its genuine grant
                    // registration. Later request admission requires this exact current worker;
                    // authorize_role_worker replays the original grant intent, never revocation.
                    self.authorize_role_worker(
                        &claim,
                        &child_run,
                        &context.task.role_id,
                        &context.worker,
                    )
                    .await?;
                    let Some(outcome) = self
                        .store
                        .get("role_outcome", &actor(context.worker.as_str())?)
                        .await
                        .map_err(database)?
                    else {
                        return Ok(RoleStep::Delegated(context.worker.clone()));
                    };
                    if outcome.project.as_ref() != Some(&run.project_id)
                        || outcome.assignment.as_ref() != Some(&run.assignment_id)
                    {
                        return Err(ServiceError::Conflict);
                    }
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if self
                        .assignment_repair_context(&claim, &context.worker)
                        .await?
                        .is_some()
                    {
                        return Ok(RoleStep::Delegated(context.worker.clone()));
                    }
                    self.role_tool_result(
                        &claim,
                        &run,
                        &mut dialog,
                        &call,
                        serde_json::to_string(&outcome.body)
                            .map_err(|_| ServiceError::Unavailable)?,
                        None,
                    )
                    .await?;
                }
                Effect::Delegate {
                    worker,
                    role,
                    brief,
                    paths,
                } => {
                    self.register_role_child(&claim, &run, role, paths).await?;
                    let _ = self.role_dialog(&claim, worker, role, brief).await?;
                    let Some(outcome) = self
                        .store
                        .get("role_outcome", &actor(worker.as_str())?)
                        .await
                        .map_err(database)?
                    else {
                        return Ok(RoleStep::Delegated(worker.clone()));
                    };
                    if outcome.project.as_ref() != Some(&run.project_id)
                        || outcome.assignment.as_ref() != Some(&run.assignment_id)
                    {
                        return Err(ServiceError::Unavailable);
                    }
                    self.role_tool_result(
                        &claim,
                        &run,
                        &mut dialog,
                        &call,
                        serde_json::to_string(&outcome.body)
                            .map_err(|_| ServiceError::Unavailable)?,
                        None,
                    )
                    .await?;
                }
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Effect::Review { .. } => return Err(ServiceError::Conflict),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Effect::CommitSource {
                    round,
                    paths,
                    message,
                } => {
                    if dialog
                        .call_contexts
                        .get(&call.tool_call_id)
                        .and_then(|context| context.commit_round.as_deref())
                        != Some(round.as_ref())
                    {
                        return Err(ServiceError::Conflict);
                    }
                    let result = match Box::pin(self.clone().commit_assignment_source_effect(
                        claim.clone(),
                        dialog.worker_id.clone(),
                        round.review().clone(),
                        (paths.clone(), message.clone()),
                        call.tool_call_id.clone(),
                    ))
                    .await?
                    {
                        integration_order::IntegrationEffect::Applied(result) => result,
                        integration_order::IntegrationEffect::Rejected => {
                            self.reject_original_integration(&claim, &run, &mut dialog, &call)
                                .await?;
                            return Ok(RoleStep::Progress);
                        }
                    };
                    self.require_assignment_source_commit(&claim, &dialog.worker_id, &result)
                        .await?;
                    self.role_tool_result(
                        &claim,
                        &run,
                        &mut dialog,
                        &call,
                        serde_json::to_string(&result).map_err(|_| ServiceError::Unavailable)?,
                        None,
                    )
                    .await?;
                }
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Effect::IntegrateSource { .. } | Effect::FinalizeIntegration { .. } => {
                    return Err(ServiceError::Conflict);
                }
                Effect::Complete(summary) => {
                    self.role_tool_result(
                        &claim,
                        &run,
                        &mut dialog,
                        &call,
                        format!("Task report: {summary}. Assignment gates and delivery are separate; all remaining tool calls must be resolved."),
                        (remaining == 1).then_some(summary),
                    )
                    .await?;
                    if remaining == 1
                        && dialog
                            .messages
                            .last()
                            .and_then(|message| message.tool_result.as_ref())
                            .is_some_and(|result| {
                                result.tool_call_id == call.tool_call_id
                                    && result.status == ToolResultStatus::Succeeded
                            })
                    {
                        return Ok(RoleStep::Completed(summary.clone()));
                    }
                }
            }
            Ok(RoleStep::Progress)

            }.await;
            telemetry::finish_workflow(timing, &result, &dialog, &call);
            result
        }.instrument(span).with_current_subscriber())
    }
    // Review observation has its own frame rather than the large sibling workflow match.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn apply_review_effect(
        self: Arc<Self>,
        claim: DispatchLease,
        run: AssignmentRun,
        mut dialog: RoleDialog,
        call: ToolInvocation,
        intent: CallIntent,
    ) -> BoxFuture<'static, Result<RoleStep, ServiceError>> {
        let span = telemetry::worker_span(
            telemetry::WORKFLOW,
            &claim,
            &dialog.worker_id,
            &dialog.role_id,
        );
        Box::pin(
            async move {
                self.record_tool_context(&run, &dialog, &call).await;
                let timing =
                    ironloom_observability::telemetry::Operation::start(telemetry::WORKFLOW);
                let result = async {
                    let Effect::Review {
                        target,
                        decision,
                        summary,
                    } = &intent.effect
                    else {
                        return Err(ServiceError::Conflict);
                    };
                    self.require_original_review_intent(
                        &run, &dialog, &call, target, *decision, summary,
                    )
                    .await?;
                    let original = self
                        .assignment_review_target(&claim, &dialog.worker_id)
                        .await?;
                    if original != **target {
                        return Err(ServiceError::Conflict);
                    }
                    let observed = self
                        .record_assignment_review(&claim, &dialog.worker_id, *decision, summary)
                        .await?;
                    if observed.result.target() != target.as_ref() {
                        return Err(ServiceError::Conflict);
                    }
                    let current = observed.eligibility == review::ReviewEligibility::Current;
                    self.role_tool_result_value(
                        &claim,
                        &run,
                        &mut dialog,
                        &call,
                        ToolResult::new(ToolResultData {
                            tool_call_id: call.tool_call_id.clone(),
                            status: if current {
                                ToolResultStatus::Succeeded
                            } else {
                                ToolResultStatus::Failed
                            },
                            content: serde_json::to_string(&observed)
                                .map_err(|_| ServiceError::Unavailable)?,
                        })
                        .map_err(ServiceError::Validation)?,
                        None,
                    )
                    .await?;
                    Ok(RoleStep::Progress)
                }
                .await;
                telemetry::finish_workflow(timing, &result, &dialog, &call);
                result
            }
            .instrument(span)
            .with_current_subscriber(),
        )
    }
    // Git execution has an owned poll frame separate from role request/intent preparation.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn apply_integration_effect(
        self: Arc<Self>,
        claim: DispatchLease,
        run: AssignmentRun,
        mut dialog: RoleDialog,
        call: ToolInvocation,
        intent: CallIntent,
    ) -> BoxFuture<'static, Result<RoleStep, ServiceError>> {
        let span = telemetry::worker_span(
            telemetry::WORKFLOW,
            &claim,
            &dialog.worker_id,
            &dialog.role_id,
        );
        Box::pin(
            async move {
                self.record_tool_context(&run, &dialog, &call).await;
                let timing =
                    ironloom_observability::telemetry::Operation::start(telemetry::WORKFLOW);
                let result = async {
                    let content = match intent.effect {
                        Effect::IntegrateSource { round, message } => {
                            if dialog
                                .call_contexts
                                .get(&call.tool_call_id)
                                .and_then(|context| context.commit_round.as_deref())
                                != Some(round.as_ref())
                            {
                                return Err(ServiceError::Conflict);
                            }
                            let target =
                                round.integration_target().ok_or(ServiceError::Conflict)?;
                            let result = match Box::pin(
                                self.clone().materialize_assignment_integration_effect(
                                    claim.clone(),
                                    dialog.worker_id.clone(),
                                    target.clone(),
                                    message,
                                    call.tool_call_id.clone(),
                                ),
                            )
                            .await?
                            {
                                integration_order::IntegrationEffect::Applied(result) => result,
                                integration_order::IntegrationEffect::Rejected => {
                                    self.reject_original_integration(
                                        &claim,
                                        &run,
                                        &mut dialog,
                                        &call,
                                    )
                                    .await?;
                                    return Ok(RoleStep::Progress);
                                }
                            };
                            Box::pin(self.require_assignment_integration_materialization(
                                &claim,
                                &dialog.worker_id,
                                &result,
                            ))
                            .await?;
                            serde_json::to_string(&result).map_err(|_| ServiceError::Unavailable)?
                        }
                        Effect::FinalizeIntegration {
                            round,
                            paths,
                            message,
                        } => {
                            if dialog
                                .call_contexts
                                .get(&call.tool_call_id)
                                .and_then(|context| context.commit_round.as_deref())
                                != Some(round.as_ref())
                            {
                                return Err(ServiceError::Conflict);
                            }
                            let materialized = round
                                .integration_materialization()
                                .ok_or(ServiceError::Conflict)?;
                            let result =
                                match Box::pin(self.clone().finalize_assignment_integration_effect(
                                    claim.clone(),
                                    dialog.worker_id.clone(),
                                    materialized.clone(),
                                    round.review().clone(),
                                    (paths, message),
                                    call.tool_call_id.clone(),
                                ))
                                .await?
                                {
                                    integration_order::IntegrationEffect::Applied(result) => result,
                                    integration_order::IntegrationEffect::Rejected => {
                                        self.reject_original_integration(
                                            &claim,
                                            &run,
                                            &mut dialog,
                                            &call,
                                        )
                                        .await?;
                                        return Ok(RoleStep::Progress);
                                    }
                                };
                            Box::pin(self.require_assignment_integration_result(
                                &claim,
                                &dialog.worker_id,
                                &result,
                            ))
                            .await?;
                            serde_json::to_string(&result).map_err(|_| ServiceError::Unavailable)?
                        }
                        _ => return Err(ServiceError::Conflict),
                    };
                    self.role_tool_result(&claim, &run, &mut dialog, &call, content, None)
                        .await?;
                    Ok(RoleStep::Progress)
                }
                .await;
                telemetry::finish_workflow(timing, &result, &dialog, &call);
                result
            }
            .instrument(span)
            .with_current_subscriber(),
        )
    }
    /// Requires the immutable actual integration call to remain unresolved under admission locks.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn require_unresolved_integration_call(
        &self,
        batch: &mut ironloom_storage::postgres::Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
        call: &ToolCallId,
    ) -> Result<(), ServiceError> {
        let row = batch
            .get(
                ROLE_CALL,
                &actor(&format!("{}:{}", worker.as_str(), call.as_str()))?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let intent: CallIntent = read(row.body)?;
        let saved = batch
            .get("role_dialog", &actor(worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let dialog: RoleDialog = read(saved.body)?;
        if intent.worker != *worker
            || intent.assignment != claim.assignment_id
            || intent.invocation.tool_call_id != *call
            || row.assignment.as_ref() != Some(&claim.assignment_id)
            || dialog.worker_id != *worker
            || dialog.assignment_id != claim.assignment_id
            || row.project != saved.project
            || row.assignment != saved.assignment
            || !matches!(
                intent.effect,
                Effect::CommitSource { .. }
                    | Effect::IntegrateSource { .. }
                    | Effect::FinalizeIntegration { .. }
            )
            || !roles::pending_role_calls(&dialog).contains(&intent.invocation)
        {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn require_integration_rejection(
        &self,
        batch: &mut ironloom_storage::postgres::Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        call: &ToolInvocation,
    ) -> Result<(), ServiceError> {
        self.require_unresolved_integration_call(
            batch,
            claim,
            &dialog.worker_id,
            &call.tool_call_id,
        )
        .await?;
        let row = batch
            .get(
                ROLE_CALL,
                &actor(&format!(
                    "{}:{}",
                    dialog.worker_id.as_str(),
                    call.tool_call_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let intent: CallIntent = read(row.body)?;
        if intent.invocation != *call || row.project.as_ref() != Some(&run.project_id) {
            return Err(ServiceError::Conflict);
        }
        let unadmitted = match intent.effect {
            Effect::CommitSource {
                round,
                paths,
                message,
            } => {
                self.source_commit_unadmitted_in_batch(
                    batch,
                    claim,
                    &dialog.worker_id,
                    round.review(),
                    (&paths, &message),
                )
                .await?
            }
            Effect::IntegrateSource { round, .. } => {
                self.integration_effect_unadmitted_in_batch(
                    batch,
                    claim,
                    &dialog.worker_id,
                    round.integration_target().ok_or(ServiceError::Conflict)?,
                    None,
                )
                .await?
            }
            Effect::FinalizeIntegration {
                round,
                paths,
                message,
            } => {
                let materialized = round
                    .integration_materialization()
                    .ok_or(ServiceError::Conflict)?;
                self.integration_effect_unadmitted_in_batch(
                    batch,
                    claim,
                    &dialog.worker_id,
                    materialized.target(),
                    Some((materialized, round.review(), &paths, &message)),
                )
                .await?
            }
            _ => return Err(ServiceError::Conflict),
        };
        if !unadmitted {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn reject_original_integration(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &mut RoleDialog,
        call: &ToolInvocation,
    ) -> Result<(), ServiceError> {
        self.role_tool_result_checked(claim,run,dialog,call,(ToolResult::new(ToolResultData {
            tool_call_id:call.tool_call_id.clone(),status:ToolResultStatus::Failed,
            content:"The original reviewed Git target became obsolete before admission; prepare a new explicitly reviewed decision.".into(),
        }).map_err(ServiceError::Validation)?,None),true).await
    }
    /// Requires the exact actual original Review call and its immutable service-bound target.
    /// Historical target capture never grants current review eligibility or retargets this call.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn require_original_review_intent(
        &self,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        call: &ToolInvocation,
        target: &AssignmentReview,
        decision: ironloom_gates::factory::ReviewDecision,
        summary: &str,
    ) -> Result<(), ServiceError> {
        let row = self
            .store
            .get(
                ROLE_CALL,
                &actor(&format!(
                    "{}:{}",
                    dialog.worker_id.as_str(),
                    call.tool_call_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let intent: CallIntent = read(row.body)?;
        if row.project.as_ref() != Some(&run.project_id)
            || row.assignment.as_ref() != Some(&run.assignment_id)
            || intent.assignment != run.assignment_id
            || intent.worker != dialog.worker_id
            || intent.invocation != *call
            || !matches!(intent.effect, Effect::Review {target: original, decision: recorded, summary: explanation} if original.as_ref() == target && recorded == decision && explanation == summary)
        {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }

    /// Reads a genuine saved human-wait intent; a generic conflict never establishes a wait.
    pub(super) async fn role_has_wait_intent(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        call: &ToolCallId,
    ) -> Result<bool, ServiceError> {
        let Some(row) = self
            .store
            .get(
                ROLE_CALL,
                &actor(&format!("{}:{}", worker.as_str(), call.as_str()))?,
            )
            .await
            .map_err(database)?
        else {
            return Ok(false);
        };
        let intent: CallIntent = read(row.body)?;
        if row.assignment.as_ref() != Some(&claim.assignment_id)
            || row.project.as_ref() != Some(&claim.project_id)
            || intent.assignment != claim.assignment_id
            || intent.worker != *worker
            || intent.invocation.tool_call_id != *call
        {
            return Err(ServiceError::Conflict);
        }
        Ok(matches!(
            intent.effect,
            Effect::Question(_) | Effect::Plan(_)
        ))
    }
    async fn role_call_intent(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        call: &ToolInvocation,
    ) -> Result<CallIntent, ServiceError> {
        let span = telemetry::worker_span(
            telemetry::TOOL_PREPARATION,
            claim,
            &dialog.worker_id,
            &dialog.role_id,
        );
        async {
            self.record_tool_context(run, dialog, call).await;
            let measurement = ironloom_observability::telemetry::Operation::start(telemetry::TOOL_PREPARATION);
            let result = Box::pin(async {
        let key = actor(&format!(
            "{}:{}",
            dialog.worker_id.as_str(),
            call.tool_call_id.as_str()
        ))?;
        if let Some(record) = self.store.get(ROLE_CALL, &key).await.map_err(database)? {
            let intent: CallIntent = read(record.body)?;
            if intent.worker != dialog.worker_id
                || intent.assignment != run.assignment_id
                || intent.invocation != *call
                || record.project.as_ref() != Some(&run.project_id)
                || record.assignment.as_ref() != Some(&run.assignment_id)
            {
                return Err(ServiceError::Unavailable);
            }
            return Ok(intent);
        }
        let snapshot = self.role_snapshot(run).await?;
        let effect = match (*ironloom_supervisor::tools::action(call)
            .map_err(ServiceError::Validation)?)
        .clone()
        {
            WorkflowAction::Ask {
                text,
                choices,
                allow_multiple,
                allow_text,
            } => Effect::Question(
                PendingQuestion::new(PendingQuestionData {
                    question_id: QuestionId::new(uuid::Uuid::new_v4().to_string())
                        .map_err(|_| ServiceError::Unavailable)?,
                    assignment_id: run.assignment_id.clone(),
                    conversation_id: run.conversation_id.clone(),
                    turn_id: run.turn_id.clone(),
                    item_id: dialog.last_item.clone().ok_or(ServiceError::Unavailable)?,
                    revision: Counter::new(1),
                    text,
                    choices,
                    allow_multiple,
                    allow_text,
                    resolved_by: None,
                })
                .map_err(ServiceError::Validation)?,
            ),
            WorkflowAction::Plan {
                scope,
                assumptions,
                acceptance_criteria,
                model_assignments,
                allowed_permissions,
                tasks,
                integration_order,
            } => {
                let original = dialog
                    .call_contexts
                    .get(&call.tool_call_id)
                    .ok_or(ServiceError::Conflict)?;
                let binding = self
                    .bind_plan_sources(
                        run,
                        &dialog.worker_id,
                        &original.integration_sources,
                        integration_order,
                    )
                    .await;
                match binding {
                    Ok(integration_order) => {
                let mut draft = PlanRevisionData {
            git_identity: None,
            git_identity_revision: None,
                    validation: None,
                    validation_revision: None,
                    tasks,
                    integration_order,
                    plan_id: match &snapshot.plan {
                        Some(plan) => plan.plan_id.clone(),
                        None => PlanId::new(uuid::Uuid::new_v4().to_string())
                            .map_err(|_| ServiceError::Unavailable)?,
                    },
                    revision: Counter::new(match &snapshot.plan {
                        Some(plan) => plan
                            .revision
                            .get()
                            .checked_add(1)
                            .ok_or(ServiceError::Conflict)?,
                        None => 1,
                    }),
                    project_id: run.project_id.clone(),
                    scope,
                    assumptions,
                    acceptance_criteria,
                    model_assignments,
                    allowed_permissions,
                    content_hash: actor("pending-service-hash")?,
                };
                draft.content_hash = ironloom_process_graph::plan::content_hash(
                    &PlanRevision::new(draft.clone()).map_err(ServiceError::Validation)?,
                )
                .map_err(ServiceError::Validation)?;
                Effect::Plan(PlanRevision::new(draft).map_err(ServiceError::Validation)?)
                    },
                    Err(ServiceError::Conflict | ServiceError::ApprovalRequired) => Effect::Denied("The selected integration source is no longer the exact source visible to this original response; request a new planning decision.".into()),
                    Err(error) => return Err(error),
                }
            }
            WorkflowAction::Delegate {
                role_id,
                brief,
                write_files,
                write_directories,
            } => {
                if !write_files.is_empty() || !write_directories.is_empty() {
                    Effect::Denied(
                        "Source-write delegation requires an exact approved task ID.".into(),
                    )
                } else {
                    let worker = WorkerId::new(uuid::Uuid::new_v4().to_string())
                        .map_err(|_| ServiceError::Unavailable)?;
                    Effect::Delegate {
                        paths: ironloom_worktrees::factory::WorkerPaths::new(
                            ironloom_worktrees::factory::WorkerPathsData {
                                assignment_id: run.assignment_id.clone(),
                                worker_id: worker.clone(),
                                write_files,
                                write_directories,
                                artifact_area: format!("roles/{}", worker.as_str()),
                            },
                        )
                        .map_err(ServiceError::Validation)?,
                        worker,
                        role: role_id,
                        brief,
                    }
                }
            }
            WorkflowAction::DelegateTask { task_id } => Effect::Task {
                task_id,
                context: None,
            },
            WorkflowAction::Review { decision, summary } => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    Effect::Review {
                        target: Box::new(
                            self.assignment_review_target(claim, &dialog.worker_id)
                                .await?,
                        ),
                        decision,
                        summary,
                    }
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = (decision, summary);
                    return Err(ServiceError::Unavailable);
                }
            }
            WorkflowAction::CommitSource { paths, message } => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    match dialog.call_contexts.get(&call.tool_call_id).and_then(|context|context.commit_round.clone()) {
                    Some(round) if round.is_source_commit() => Effect::CommitSource { round, paths, message },
                    _ => Effect::Denied("A controlled source commit requires an explicit original reviewed decision round.".into()),
                }
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = (paths, message);
                    return Err(ServiceError::Unavailable);
                }
            }
            WorkflowAction::IntegrateSource { message } => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    match dialog.call_contexts.get(&call.tool_call_id).and_then(|context|context.commit_round.clone()) {
                    Some(round) if round.integration_target().is_some()=>Effect::IntegrateSource {round,message},
                    _=>Effect::Denied("Ordered source integration requires its exact original prepared integration round.".into()),
                }
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = message;
                    return Err(ServiceError::Unavailable);
                }
            }
            WorkflowAction::FinalizeIntegration { paths, message } => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    match dialog.call_contexts.get(&call.tool_call_id).and_then(|context|context.commit_round.clone()) {
                    Some(round) if round.integration_materialization().is_some()=>Effect::FinalizeIntegration {round,paths,message},
                    _=>Effect::Denied("Integration finalization requires its exact original materialization and fresh reviewed round.".into()),
                }
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = (paths, message);
                    return Err(ServiceError::Unavailable);
                }
            }
            WorkflowAction::Complete { summary } => Effect::Complete(summary),
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let effect = if dialog
            .call_contexts
            .get(&call.tool_call_id)
            .is_some_and(|context| context.commit_round.is_some())
            && !matches!(
                &effect,
                Effect::Question(_)
                    | Effect::Complete(_)
                    | Effect::CommitSource { .. }
                    | Effect::IntegrateSource { .. }
                    | Effect::FinalizeIntegration { .. }
                    | Effect::Denied(_)
            ) {
            Effect::Denied("This reviewed Git round permits source inspection, an operator question, its prepared Git operation or completion; source changes and delegation require their own approved decision.".into())
        } else {
            effect
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let effect = if let Effect::CommitSource { round, .. }
        | Effect::IntegrateSource { round, .. }
        | Effect::FinalizeIntegration { round, .. } = &effect
        {
            match self.require_assignment_commit_round(claim, round).await {
                Ok(()) => effect,
                Err(ServiceError::ApprovalRequired | ServiceError::Conflict) => Effect::Denied("The original commit decision target is obsolete; prepare a new explicitly reviewed decision.".into()),
                Err(error) => return Err(error),
            }
        } else {
            effect
        };
        let mut intent = CallIntent {
            worker: dialog.worker_id.clone(),
            assignment: run.assignment_id.clone(),
            invocation: call.clone(),
            effect,
        };
        let command = CommandId::new(format!(
            "role-call-{}-{}",
            dialog.worker_id.as_str(),
            call.tool_call_id.as_str()
        ))
        .map_err(|_| ServiceError::Unavailable)?;
        let operation = self
            .store
            .begin(
                &run.operator_id,
                &command,
                &value(call)?,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
            )
            .await
            .map_err(database)?;
        match operation {
            Operation::Replay(value) => read(value),
            Operation::Write(mut batch) => {
                batch.lock_configuration().await.map_err(database)?;
                batch.require_dispatch(claim).await.map_err(database)?;
                self.role_authority(claim, run).await?;
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if let Some(repair) = dialog
                    .call_contexts
                    .get(&call.tool_call_id)
                    .and_then(|context| context.repair.as_deref())
                {
                    match self.require_repair_context(&mut batch, claim, repair).await {
                        Ok(()) => {}
                        Err(ServiceError::ApprovalRequired | ServiceError::Conflict) => {
                            intent.effect=Effect::Denied("The original repair feedback is obsolete; a new current decision is required.".into());
                        }
                        Err(error) => return Err(error),
                    }
                    if matches!(intent.effect, Effect::Task { .. }) && !repair.is_root() {
                        intent.effect = Effect::Denied(
                            "The original coordinating role selects approved repair tasks.".into(),
                        );
                    }
                    if !matches!(
                        intent.effect,
                        Effect::Task { .. }
                            | Effect::Question(_)
                            | Effect::Complete(_)
                            | Effect::Denied(_)
                    ) {
                        intent.effect=Effect::Denied("This repair decision uses the existing approved tasks; changing the plan requires an operator decision.".into());
                    }
                }
                if let Effect::Task { task_id, context } = &mut intent.effect {
                    let original = dialog
                        .call_contexts
                        .get(&call.tool_call_id)
                        .ok_or(ServiceError::Unavailable)?;
                    match self.bind_assignment_task(&mut batch, claim, run, &dialog.worker_id, task_id, original).await {
                        Ok(bound) => *context = bound.map(Box::new),
                        Err(ServiceError::ApprovalRequired) => intent.effect = Effect::Denied("This task decision belongs to an obsolete or unapproved plan; make a new decision against the current approved plan.".into()),
                        Err(error) => return Err(error),
                    }
                }
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if let Effect::CommitSource { round, .. }
                | Effect::IntegrateSource { round, .. }
                | Effect::FinalizeIntegration { round, .. } = &intent.effect
                {
                    self.require_commit_round_record(&mut batch, claim, round)
                        .await?;
                    self.require_validation_record(
                        &mut batch,
                        claim,
                        &round.review().target().content(),
                    )
                    .await?;
                }
                if let Effect::Plan(plan) = &mut intent.effect {
                    *plan = self.bind_plan_validation(&mut batch, plan).await?;
                }
                let body = serde_json::to_value(&intent).map_err(|_| ServiceError::Unavailable)?;
                batch
                    .put(
                        ROLE_CALL,
                        &key,
                        Some(&run.project_id),
                        Some(&actor(run.assignment_id.as_str())?),
                        None,
                        &body,
                    )
                    .await
                    .map_err(database)?;
                (*batch).commit(&body).await.map_err(database)?;
                Ok(intent)
            }
        }
            }).await;
            telemetry::finish(measurement, &result);
            result
        }.instrument(span).await
    }
}

impl FactoryBackend {
    pub(super) async fn register_role_child(
        &self,
        claim: &DispatchLease,
        original: &AssignmentRun,
        role: &ActorId,
        paths: &ironloom_worktrees::factory::WorkerPaths,
    ) -> Result<(), ServiceError> {
        self.register_role_child_inner(claim, original, role, paths, None)
            .await
    }
    async fn register_task_child(
        &self,
        claim: &DispatchLease,
        original: &AssignmentRun,
        context: &tasks::ApprovedTaskContext,
        paths: &ironloom_worktrees::factory::WorkerPaths,
    ) -> Result<(), ServiceError> {
        self.register_role_child_inner(claim, original, &context.task.role_id, paths, Some(context))
            .await
    }
    async fn register_role_child_inner(
        &self,
        claim: &DispatchLease,
        original: &AssignmentRun,
        role: &ActorId,
        paths: &ironloom_worktrees::factory::WorkerPaths,
        task: Option<&tasks::ApprovedTaskContext>,
    ) -> Result<(), ServiceError> {
        let body = serde_json::json!({"role_id":role,"paths":paths,"task":task});
        let command = CommandId::new(format!("role-scope-{}", paths.worker_id.as_str()))
            .map_err(|_| ServiceError::Unavailable)?;
        let operation = self
            .store
            .begin(
                &original.operator_id,
                &command,
                &body,
                &actor(&format!(
                    "conversation:{}",
                    original.conversation_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?;
        let Operation::Write(mut batch) = operation else {
            if let Some(expected) = task {
                self.require_task_registration_retry(claim, original, expected)
                    .await?;
            }
            return Ok(());
        };
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        self.role_authority(claim, original).await?;
        if let Some(expected) = task {
            if self
                .require_assignment_task_registration(&mut batch, claim, &paths.worker_id)
                .await?
                != *expected
            {
                return Err(ServiceError::Conflict);
            }
        } else if !paths.write_files.is_empty() || !paths.write_directories.is_empty() {
            return Err(ServiceError::ApprovalRequired);
        }
        let mut run = assignments::stored_run(
            batch
                .get("assignment", &actor(original.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &original.assignment_id,
        )?;
        if run.pause_requested
            || !matches!(
                run.state,
                ironloom_queue::factory::ExecutionState::Queued
                    | ironloom_queue::factory::ExecutionState::Running
            )
        {
            return Err(ServiceError::Conflict);
        }
        let (_, profile) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, role)
                .map_err(ServiceError::Validation)?;
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        let write = !paths.write_files.is_empty() || !paths.write_directories.is_empty();
        if write {
            let plan = snapshot
                .plan
                .as_ref()
                .ok_or(ServiceError::ApprovalRequired)?;
            let approval = snapshot
                .approval
                .as_ref()
                .ok_or(ServiceError::ApprovalRequired)?;
            self.require_current_plan_validation(&mut batch, plan)
                .await?;
            ironloom_supervisor::workflow::approve(
                plan,
                approval,
                &approval.approved_by,
                &run.project_id,
            )
            .map_err(ServiceError::Validation)?;
            if !plan.model_assignments.contains(&profile.profile_id)
                || !plan.allowed_permissions.iter().any(|permission| {
                    permission.as_str() == ironloom_supervisor::tools::WORKSPACE_WRITE_PERMISSION
                })
            {
                return Err(ServiceError::ApprovalRequired);
            }
        }
        let mut after = None;
        loop {
            let rows = batch
                .assigned_records(
                    "role_scope",
                    &run.assignment_id,
                    after.as_ref(),
                    MAX_SESSION_PAGE as i64,
                )
                .await
                .map_err(database)?;
            let exhausted = rows.len() < MAX_SESSION_PAGE as usize;
            for (id, record) in rows {
                after = Some(id.clone());
                if batch
                    .get("role_outcome", &id)
                    .await
                    .map_err(database)?
                    .is_some()
                {
                    continue;
                }
                let other: ironloom_worktrees::factory::WorkerPaths = read(
                    record
                        .body
                        .get("paths")
                        .cloned()
                        .ok_or(ServiceError::Unavailable)?,
                )?;
                if other.assignment_id != run.assignment_id
                    || record.project.as_ref() != Some(&run.project_id)
                {
                    return Err(ServiceError::Unavailable);
                }
                if ironloom_worktrees::files::overlapping_ownership(paths, &other) {
                    return Err(ServiceError::Conflict);
                }
            }
            if exhausted {
                break;
            }
        }
        for path in paths.write_files.iter().chain(&paths.write_directories) {
            let resource = self.workspace_file_resource(&run, path).await?;
            self.require(&run.operator_id, resource, Permission::Operate)
                .await?;
        }
        let body = serde_json::json!({"role_id":role,"paths":paths,"plan":snapshot.plan.as_ref().map(|plan|serde_json::json!({"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash}))});
        batch
            .put(
                "role_scope",
                &actor(paths.worker_id.as_str())?,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                None,
                &body,
            )
            .await
            .map_err(database)?;
        if !run.next_roles.contains(role) {
            run.next_roles.push(role.clone());
            let previous = run.revision;
            run.revision = Counter::new(
                previous
                    .get()
                    .checked_add(1)
                    .ok_or(ServiceError::Conflict)?,
            );
            batch
                .put(
                    "assignment",
                    &actor(run.assignment_id.as_str())?,
                    Some(&run.project_id),
                    Some(&actor(run.assignment_id.as_str())?),
                    Some(previous.get()),
                    &value(&run)?,
                )
                .await
                .map_err(database)?;
        }
        (*batch).commit(&body).await.map_err(database)?;
        Ok(())
    }
    async fn role_tool_result(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &mut RoleDialog,
        call: &ToolInvocation,
        content: String,
        summary: Option<&String>,
    ) -> Result<(), ServiceError> {
        let result = ToolResult::new(ToolResultData {
            tool_call_id: call.tool_call_id.clone(),
            status: ToolResultStatus::Succeeded,
            content,
        })
        .map_err(ServiceError::Validation)?;
        self.role_tool_result_value(claim, run, dialog, call, result, summary)
            .await
    }
    /// Persists the exact correlated success or failure without inventing a replacement call identity.
    pub(super) async fn role_tool_result_value(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &mut RoleDialog,
        call: &ToolInvocation,
        result: ToolResult,
        summary: Option<&String>,
    ) -> Result<(), ServiceError> {
        self.role_tool_result_checked(claim, run, dialog, call, (result, summary), false)
            .await
    }

    async fn role_tool_result_checked(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &mut RoleDialog,
        call: &ToolInvocation,
        outcome: (ToolResult, Option<&String>),
        integration_rejection: bool,
    ) -> Result<(), ServiceError> {
        let (result, summary) = outcome;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let mut summary = summary;
        if result.tool_call_id != call.tool_call_id {
            return Err(ServiceError::Conflict);
        }
        let message = InferenceMessage::new(InferenceMessageData {
            role: MessageRole::Tool,
            text: None,
            tool_calls: vec![],
            tool_result: Some(result),
        })
        .map_err(ServiceError::Validation)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let mut message = message;
        let command = CommandId::new(format!(
            "role-result-{}-{}",
            dialog.worker_id.as_str(),
            call.tool_call_id.as_str()
        ))
        .map_err(|_| ServiceError::Unavailable)?;
        let body = serde_json::json!({"worker":dialog.worker_id,"call":call,"message":message,"summary":summary});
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
        let Operation::Write(mut batch) = operation else {
            return Ok(());
        };
        if integration_rejection {
            batch
                .lock_source_commit_scope(&workspaces::workspace_scope(&run.project_id)?)
                .await
                .map_err(database)?;
        }
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        self.role_authority(claim, run).await?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if dialog
            .call_contexts
            .get(&call.tool_call_id)
            .is_some_and(|context| context.repair.is_some())
            && message
                .tool_result
                .as_ref()
                .is_some_and(|result| result.status == ToolResultStatus::Succeeded)
            && ironloom_supervisor::tools::action(call)
                .is_ok_and(|action| matches!(&*action, WorkflowAction::Ask { .. }))
        {
            let intent: CallIntent = read(
                batch
                    .get(
                        ROLE_CALL,
                        &actor(&format!(
                            "{}:{}",
                            dialog.worker_id.as_str(),
                            call.tool_call_id.as_str()
                        ))?,
                    )
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?
                    .body,
            )?;
            let Effect::Question(question) = intent.effect else {
                return Err(ServiceError::Conflict);
            };
            let resolved: PendingQuestion = read(
                batch
                    .get("question", &actor(question.question_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?
                    .body,
            )?;
            self.require_repair_question_answer(
                &mut batch,
                claim,
                &dialog.worker_id,
                &call.tool_call_id,
                &resolved,
            )
            .await?;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(explanation) = summary
            && let Some(repair) = dialog
                .call_contexts
                .get(&call.tool_call_id)
                .and_then(|context| context.repair.as_deref())
        {
            // Complete has no native phase. Only the exact unresolved original metadata intent
            // may become Failed here, under the same conversation/configuration/dispatch locks.
            let saved = batch
                .get(
                    ROLE_CALL,
                    &actor(&format!(
                        "{}:{}",
                        dialog.worker_id.as_str(),
                        call.tool_call_id.as_str()
                    ))?,
                )
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?;
            let intent: CallIntent = read(saved.body)?;
            let current: RoleDialog = read(
                batch
                    .get("role_dialog", &actor(dialog.worker_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?
                    .body,
            )?;
            if intent.worker != dialog.worker_id
                || intent.assignment != run.assignment_id
                || intent.invocation != *call
                || !matches!(&intent.effect,Effect::Complete(original) if original==explanation)
                || current.revision != dialog.revision
                || !roles::pending_role_calls(&current)
                    .iter()
                    .any(|pending| pending == call)
            {
                return Err(ServiceError::Conflict);
            }
            match self.require_repair_context(&mut batch, claim, repair).await {
                Ok(()) => {}
                Err(ServiceError::ApprovalRequired) => {
                    summary = None;
                    message=InferenceMessage::new(InferenceMessageData {role:MessageRole::Tool,text:None,tool_calls:vec![],tool_result:Some(ToolResult::new(ToolResultData {tool_call_id:call.tool_call_id.clone(),status:ToolResultStatus::Failed,content:"The original repair completion belongs to an obsolete policy; no new outcome was recorded.".into()}).map_err(ServiceError::Validation)?)}).map_err(ServiceError::Validation)?;
                }
                Err(error) => return Err(error),
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if integration_rejection {
            self.require_integration_rejection(&mut batch, claim, run, dialog, call)
                .await?;
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        if integration_rejection {
            return Err(ServiceError::Unavailable);
        }
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        if message
            .tool_result
            .as_ref()
            .is_some_and(|result| result.status == ToolResultStatus::Succeeded)
            && ironloom_supervisor::tools::action(call)
                .ok()
                .is_some_and(|action| matches!(*action, WorkflowAction::Plan { .. }))
        {
            self.require_current_plan_validation(
                &mut batch,
                snapshot
                    .plan
                    .as_ref()
                    .ok_or(ServiceError::ApprovalRequired)?,
            )
            .await?;
        }
        let current = assignments::stored_run(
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
        {
            return Err(ServiceError::Conflict);
        }
        let mut next = dialog.clone();
        next.messages.push(message.clone());
        next.revision = Counter::new(
            dialog
                .revision
                .get()
                .checked_add(1)
                .ok_or(ServiceError::Conflict)?,
        );
        batch
            .put(
                "role_dialog",
                &actor(dialog.worker_id.as_str())?,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                Some(dialog.revision.get()),
                &serde_json::to_value(&next).map_err(|_| ServiceError::Unavailable)?,
            )
            .await
            .map_err(database)?;
        if let Some(summary) = summary {
            let outcome_key = actor(dialog.worker_id.as_str())?;
            let previous = batch
                .get("role_outcome", &outcome_key)
                .await
                .map_err(database)?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(previous) = &previous {
                let context = dialog
                    .call_contexts
                    .get(&call.tool_call_id)
                    .ok_or(ServiceError::Conflict)?;
                if let Some(repair) = &context.repair {
                    self.require_repair_completion(&mut batch, claim, repair)
                        .await?;
                } else {
                    let round = context
                        .commit_round
                        .as_deref()
                        .ok_or(ServiceError::Conflict)?;
                    self.require_decision_round_identity(&mut batch, claim, round)
                        .await?;
                }
                if previous.project.as_ref() != Some(&run.project_id)
                    || previous.assignment.as_ref() != Some(&run.assignment_id)
                {
                    return Err(ServiceError::Conflict);
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            if previous.is_some() {
                return Err(ServiceError::Conflict);
            }
            batch.put("role_outcome",&outcome_key,Some(&run.project_id),Some(&actor(run.assignment_id.as_str())?),previous.map(|row|row.revision),&serde_json::json!({"worker_id":dialog.worker_id,"role_id":dialog.role_id,"summary":summary})).await.map_err(database)?;
        }
        self.commit_conversation_change(
            batch,
            commands::ConversationChange {
                dispatch: None,
                command_id: command,
                project_id: run.project_id.clone(),
                human_interaction: false,
                worker_event: None,
            },
            &snapshot,
            (*snapshot).clone(),
            Some(
                HistoryItem::new(HistoryItemData {
                    conversation_id: run.conversation_id.clone(),
                    turn_id: run.turn_id.clone(),
                    item_id: ItemId::new(uuid::Uuid::new_v4().to_string())
                        .map_err(|_| ServiceError::Unavailable)?,
                    message,
                })
                .map_err(ServiceError::Validation)?,
            ),
        )
        .await?;
        *dialog = next;
        Ok(())
    }
}

/// Only independently authorized delegation calls can cross an unresolved delegation sibling.
pub(super) fn delegation_call(call: &ToolInvocation) -> bool {
    call.name.as_str() == ironloom_supervisor::tools::WORKFLOW_TOOL
        && ironloom_supervisor::tools::action(call).is_ok_and(|action| {
            matches!(
                &*action,
                WorkflowAction::Delegate { .. } | WorkflowAction::DelegateTask { .. }
            )
        })
}
