//! Human decisions resume only their original durable workflow under current resource authority.
use super::*;
use assignments::{stored_run, stored_turn};
use conversations::stored_snapshot;
use ironloom_queue::factory::ExecutionState;
use ironloom_storage::factory::{RecordScope, RememberedAnswer, RememberedAnswerData};

#[derive(Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
enum HumanWait {
    Question(ironloom_workers::factory::PendingQuestion),
    Plan(ironloom_process_graph::factory::PlanRevision),
}
impl FactoryBackend {
    /// Publishes a scoped question and releases the quiescent executor in the same transaction.
    pub async fn publish_question(
        &self,
        claim: &ironloom_storage::postgres::dispatch::DispatchLease,
        question: ironloom_workers::factory::PendingQuestion,
    ) -> Result<CommandReceipt, ServiceError> {
        self.publish_human_wait(claim, HumanWait::Question(question), None)
            .await
    }
    /// Publishes the original role Question with its exact producer for repair continuation.
    pub(super) async fn publish_role_question(
        &self,
        claim: &ironloom_storage::postgres::dispatch::DispatchLease,
        question: ironloom_workers::factory::PendingQuestion,
        worker: &WorkerId,
        call: &ToolCallId,
    ) -> Result<CommandReceipt, ServiceError> {
        self.publish_human_wait(
            claim,
            HumanWait::Question(question),
            Some(PlanRoleOrigin {
                worker: worker.clone(),
                tool_call: call.clone(),
            }),
        )
        .await
    }
    /// Publishes an exact plan revision with a service-computed hash, invalidating prior approval.
    /// Scope/model/permission judgment stays with configured role instructions and the approving human.
    pub async fn publish_plan(
        &self,
        claim: &ironloom_storage::postgres::dispatch::DispatchLease,
        plan: ironloom_process_graph::factory::PlanRevision,
    ) -> Result<CommandReceipt, ServiceError> {
        let run = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        self.role_authority(claim, &run).await?;
        self.require_plan_sources(&run, &plan).await?;
        let mut plan_data = (*plan).clone();
        plan_data.content_hash =
            ironloom_process_graph::plan::content_hash(&plan).map_err(ServiceError::Validation)?;
        self.publish_human_wait(
            claim,
            HumanWait::Plan(
                ironloom_process_graph::factory::PlanRevision::new(plan_data)
                    .map_err(ServiceError::Validation)?,
            ),
            None,
        )
        .await
    }
    /// Retains the actual proposing dialog/call so steering resumes that role, including a child.
    pub(super) async fn publish_role_plan(
        &self,
        claim: &ironloom_storage::postgres::dispatch::DispatchLease,
        plan: ironloom_process_graph::factory::PlanRevision,
        worker: &WorkerId,
        call: &ToolCallId,
    ) -> Result<CommandReceipt, ServiceError> {
        self.publish_human_wait(
            claim,
            HumanWait::Plan(plan),
            Some(PlanRoleOrigin {
                worker: worker.clone(),
                tool_call: call.clone(),
            }),
        )
        .await
    }
    async fn publish_human_wait(
        &self,
        claim: &ironloom_storage::postgres::dispatch::DispatchLease,
        wait: HumanWait,
        origin: Option<PlanRoleOrigin>,
    ) -> Result<CommandReceipt, ServiceError> {
        let original = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        if claim.node_id != self.infrastructure.node_id
            || original.owner_node != claim.node_id
            || original.project_id != claim.project_id
        {
            return Err(ServiceError::Conflict);
        }
        let command = match &wait {
            HumanWait::Question(question) => {
                if question.assignment_id != claim.assignment_id
                    || question.conversation_id != original.conversation_id
                    || question.turn_id != original.turn_id
                    || question.resolved_by.is_some()
                    || question.revision.get() != 1
                {
                    return Err(ServiceError::Conflict);
                }
                format!("question-{}", question.question_id.as_str())
            }
            HumanWait::Plan(plan) => {
                if plan.project_id != original.project_id {
                    return Err(ServiceError::Conflict);
                }
                format!("plan-{}-{}", plan.plan_id.as_str(), plan.revision.get())
            }
        };
        let command_id = CommandId::new(command).map_err(|_| ServiceError::Unavailable)?;
        self.require(
            &original.operator_id,
            Resource::new(ResourceData {
                kind: ResourceKind::Assignment,
                id: actor(claim.assignment_id.as_str())?,
                project_id: Some(claim.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            Permission::Operate,
        )
        .await?;
        let operation = self
            .store
            .begin(
                &original.operator_id,
                &command_id,
                &serde_json::json!({"wait":wait,"origin":origin}),
                &actor(&format!(
                    "conversation:{}",
                    original.conversation_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?;
        let mut batch = match operation {
            Operation::Replay(outcome) => return read(outcome),
            Operation::Write(batch) => batch,
        };
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        self.require(
            &original.operator_id,
            Resource::new(ResourceData {
                kind: ResourceKind::Assignment,
                id: actor(claim.assignment_id.as_str())?,
                project_id: Some(claim.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            Permission::Operate,
        )
        .await?;
        let snapshot = stored_snapshot(
            batch
                .get("conversation", &actor(original.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &original.conversation_id,
        )?;
        let mut run = stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        if snapshot.active_assignment_id.as_ref() != Some(&claim.assignment_id)
            || snapshot.session.active_turn_id.as_ref() != Some(&run.turn_id)
            || run.pause_requested
            || !matches!(run.state, ExecutionState::Queued | ExecutionState::Running)
        {
            return Err(ServiceError::Conflict);
        }
        let mut next = (*snapshot).clone();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let repair_question = match &wait {
            HumanWait::Question(question) => Some(question.clone()),
            _ => None,
        };
        match wait {
            HumanWait::Question(question) => {
                batch
                    .put(
                        "question",
                        &actor(question.question_id.as_str())?,
                        Some(&run.project_id),
                        Some(&actor(run.assignment_id.as_str())?),
                        None,
                        &value(&question)?,
                    )
                    .await
                    .map_err(database)?;
                next.pending_questions.push(question);
            }
            HumanWait::Plan(plan) => {
                // A role intent already captured its immutable policy before commit. Publishing
                // that historical proposal grants no execution authority: current approval still
                // checks the policy epoch. Even a now-stale proposal must reach its original human
                // wait so Steer can ask that actual dialog for a new decision, without rebinding.
                let plan = if let Some(origin) = origin.as_ref() {
                    self.require_original_plan_intent(&mut batch, &run, &plan, origin)
                        .await?;
                    plan
                } else {
                    self.bind_plan_validation(&mut batch, &plan).await?
                };
                let expected = snapshot
                    .plan
                    .as_ref()
                    .map(|previous| {
                        if previous.plan_id != plan.plan_id {
                            return None;
                        }
                        previous.revision.get().checked_add(1)
                    })
                    .unwrap_or(Some(1));
                if expected != Some(plan.revision.get())
                    || plan.model_assignments.iter().any(|profile| {
                        !run.models
                            .iter()
                            .any(|configured| &configured.profile_id == profile)
                    })
                    || plan.model_assignments.iter().collect::<BTreeSet<_>>().len()
                        != plan.model_assignments.len()
                    || plan
                        .allowed_permissions
                        .iter()
                        .collect::<BTreeSet<_>>()
                        .len()
                        != plan.allowed_permissions.len()
                {
                    return Err(ServiceError::Conflict);
                }
                let key = actor(plan.plan_id.as_str())?;
                let previous = batch.get("workflow_plan", &key).await.map_err(database)?;
                if let Some(origin) = &previous {
                    let recorded: PlanOrigin = serde_json::from_value(origin.body.clone())
                        .map_err(|_| ServiceError::Unavailable)?;
                    if recorded.conversation_id != run.conversation_id
                        || origin.project.as_ref() != Some(&run.project_id)
                        || origin.assignment.as_ref() != Some(&run.assignment_id)
                    {
                        return Err(ServiceError::Conflict);
                    }
                }
                batch
                    .put(
                        "workflow_plan",
                        &key,
                        Some(&run.project_id),
                        Some(&actor(run.assignment_id.as_str())?),
                        previous.map(|row| row.revision),
                        &value(&PlanOrigin {
                            conversation_id: run.conversation_id.clone(),
                            revision: Some(plan.revision),
                            role: origin.clone(),
                        })?,
                    )
                    .await
                    .map_err(database)?;
                batch
                    .put(
                        "plan_revision",
                        &actor(&format!(
                            "{}:{}",
                            plan.plan_id.as_str(),
                            plan.revision.get()
                        ))?,
                        Some(&run.project_id),
                        Some(&actor(run.assignment_id.as_str())?),
                        None,
                        &value(&plan)?,
                    )
                    .await
                    .map_err(database)?;
                next.plan = Some(plan);
                next.approval = None;
            }
        }
        batch
            .set_dispatch_control(&run.assignment_id, &run.project_id, true, false)
            .await
            .map_err(database)?;
        let released = batch.yield_suspended_claim(claim).await.map_err(database)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let repair_yield = if let Some(question) = &repair_question {
            self.record_repair_question_yield(
                &mut batch,
                claim,
                &run,
                question,
                origin.as_ref(),
                &released,
            )
            .await?
        } else {
            None
        };
        let previous = run.revision;
        run.revision = Counter::new(
            previous
                .get()
                .checked_add(1)
                .ok_or(ServiceError::Conflict)?,
        );
        run.state = ExecutionState::WaitingForHuman;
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
        self.persist_turn_state(&mut batch, &run).await?;
        next.execution_state = Some(run.state);
        let mut changes = batch
            .dispatch_changes(&run.assignment_id)
            .await
            .map_err(database)?;
        changes
            .push(released.change(ironloom_storage::postgres::changes::LeaseTransition::Released));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(context) = repair_yield {
            batch.append_changes(&changes).await.map_err(database)?;
            changes.clear();
            self.require_repair_yield_authority(&mut batch, claim, &original, &context)
                .await?;
        }
        self.commit_conversation_change(
            batch,
            commands::ConversationChange {
                dispatch: Some(commands::DispatchCommit {
                    changes,
                    session: Some(run.origin_session.clone()),
                    released: Some(released),
                    claim: None,
                }),
                command_id,
                project_id: claim.project_id.clone(),
                human_interaction: false,
                worker_event: None,
            },
            &snapshot,
            next,
            None,
        )
        .await
    }
    pub(super) async fn answer_command(
        &self,
        session: AuthenticatedSession,
        command: Command,
        request: QuestionAnswer,
    ) -> Result<CommandReceipt, ServiceError> {
        self.authenticated(&session).await?;
        let turn = stored_turn(
            self.store
                .get("turn", &actor(request.turn_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &request.turn_id,
        )?;
        if turn.project_id != command.project_id {
            return Err(forbidden());
        }
        self.workflow_decision(session, command, turn.conversation_id)
            .await
    }
    pub(super) async fn approve_command(
        &self,
        session: AuthenticatedSession,
        command: Command,
        request: ApprovalCommand,
    ) -> Result<CommandReceipt, ServiceError> {
        self.authenticated(&session).await?;
        let record = self
            .store
            .get("workflow_plan", &actor(request.plan.plan_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if record.project.as_ref() != Some(&command.project_id) {
            return Err(forbidden());
        }
        let origin: PlanOrigin =
            serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
        self.workflow_decision(session, command, origin.conversation_id)
            .await
    }
    async fn workflow_decision(
        &self,
        session: AuthenticatedSession,
        command: Command,
        conversation: ConversationId,
    ) -> Result<CommandReceipt, ServiceError> {
        let initial = self.snapshot(session.clone(), conversation.clone()).await?;
        if initial.session.project_id != command.project_id {
            return Err(forbidden());
        }
        let resource = Resource::new(ResourceData {
            kind: ResourceKind::Conversation,
            id: actor(conversation.as_str())?,
            project_id: Some(command.project_id.clone()),
        })
        .map_err(ServiceError::Validation)?;
        let approval = matches!(command.action, CommandAction::Approve(_));
        let project = Resource::new(ResourceData {
            kind: ResourceKind::Project,
            id: actor(command.project_id.as_str())?,
            project_id: Some(command.project_id.clone()),
        })
        .map_err(ServiceError::Validation)?;
        self.require(&session.operator_id, resource.clone(), Permission::Operate)
            .await?;
        if approval {
            self.require(&session.operator_id, project.clone(), Permission::Approve)
                .await?;
        }
        let operation = self
            .store
            .begin(
                &session.operator_id,
                &command.command_id,
                &value(&command)?,
                &actor(&format!("conversation:{}", conversation.as_str()))?,
            )
            .await
            .map_err(database)?;
        let mut batch = match operation {
            Operation::Replay(outcome) => {
                if approval {
                    self.require(&session.operator_id, project, Permission::Approve)
                        .await?;
                }
                return self
                    .replayed_conversation_command(
                        &session,
                        &command,
                        &conversation,
                        &resource,
                        outcome,
                    )
                    .await;
            }
            Operation::Write(batch) => batch,
        };
        batch.lock_configuration().await.map_err(database)?;
        if !batch
            .session_active(&session.session_id)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ));
        }
        self.require(&session.operator_id, resource, Permission::Operate)
            .await?;
        if approval {
            self.require(&session.operator_id, project, Permission::Approve)
                .await?;
        }
        let snapshot = stored_snapshot(
            batch
                .get("conversation", &actor(conversation.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &conversation,
        )?;
        if snapshot.revision != command.expected_revision {
            return Err(ServiceError::Conflict);
        }
        let assignment = snapshot
            .active_assignment_id
            .as_ref()
            .ok_or(ServiceError::Conflict)?;
        let mut run = stored_run(
            batch
                .get("assignment", &actor(assignment.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            assignment,
        )?;
        if run.project_id != command.project_id
            || run.conversation_id != conversation
            || snapshot.session.active_turn_id.as_ref() != Some(&run.turn_id)
            || !matches!(
                run.state,
                ExecutionState::WaitingForHuman | ExecutionState::Paused
            )
        {
            return Err(ServiceError::Conflict);
        }
        let mut next = (*snapshot).clone();
        match &command.action {
            CommandAction::Answer(answer) => {
                let index = next
                    .pending_questions
                    .iter()
                    .position(|question| question.question_id == answer.question_id)
                    .ok_or(ServiceError::Conflict)?;
                let question = &next.pending_questions[index];
                if question.conversation_id != conversation
                    || question.assignment_id != *assignment
                    || question.turn_id != answer.turn_id
                    || question.turn_id != run.turn_id
                    || question.item_id != answer.item_id
                    || question.revision != answer.expected_revision
                {
                    return Err(ServiceError::Conflict);
                }
                question
                    .validate_response(&answer.choices, answer.text.as_deref())
                    .map_err(ServiceError::Validation)?;
                let mut text = answer
                    .choices
                    .iter()
                    .map(ActorId::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                if let Some(free) = &answer.text {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(free);
                }
                let remembered = RememberedAnswer::new(RememberedAnswerData {
                    answer_id: AnswerId::new(uuid::Uuid::new_v4().to_string())
                        .map_err(|_| ServiceError::Unavailable)?,
                    question: question.text.clone(),
                    answer: text,
                    operator_id: session.operator_id.clone(),
                    conversation_id: conversation.clone(),
                    project_id: command.project_id.clone(),
                    assignment_id: Some(assignment.clone()),
                    scope: RecordScope::Assignment,
                    answered_at_ms: Counter::new(batch.database_time_ms().await.map_err(database)?),
                    supersedes: None,
                })
                .map_err(ServiceError::Validation)?;
                batch
                    .put(
                        "remembered_answer",
                        &actor(remembered.answer_id.as_str())?,
                        Some(&command.project_id),
                        Some(&actor(assignment.as_str())?),
                        None,
                        &value(&remembered)?,
                    )
                    .await
                    .map_err(database)?;
                let key = actor(question.question_id.as_str())?;
                let stored = batch
                    .get("question", &key)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?;
                let persisted: ironloom_workers::factory::PendingQuestion = read(stored.body)?;
                if persisted != *question
                    || stored.project.as_ref() != Some(&command.project_id)
                    || stored.assignment.as_ref() != Some(assignment)
                    || stored.revision != question.revision.get()
                {
                    return Err(ServiceError::Unavailable);
                }
                let mut resolved = (**question).clone();
                resolved.resolved_by = Some(remembered.answer_id.clone());
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                self.record_repair_answer(
                    &mut batch,
                    &run,
                    &question.question_id,
                    &remembered.answer_id,
                )
                .await?;
                resolved.revision = Counter::new(
                    question
                        .revision
                        .get()
                        .checked_add(1)
                        .ok_or(ServiceError::Conflict)?,
                );
                let resolved = ironloom_workers::factory::PendingQuestion::new(resolved)
                    .map_err(ServiceError::Validation)?;
                batch
                    .put(
                        "question",
                        &key,
                        Some(&command.project_id),
                        Some(&actor(assignment.as_str())?),
                        Some(stored.revision),
                        &value(&resolved)?,
                    )
                    .await
                    .map_err(database)?;
                next.pending_questions.remove(index);
            }
            CommandAction::Approve(request) => {
                let plan = next.plan.as_ref().ok_or(ServiceError::Conflict)?;
                self.require_current_plan_validation(&mut batch, plan)
                    .await?;
                ironloom_supervisor::workflow::approve(
                    plan,
                    &request.plan,
                    &session.operator_id,
                    &command.project_id,
                )
                .map_err(ServiceError::Validation)?;
                next.approval = Some(request.plan.clone());
            }
            _ => return Err(ServiceError::Unavailable),
        }
        let blocked = !next.pending_questions.is_empty()
            || next.plan.as_ref().is_some_and(|plan| {
                next.approval.as_ref().is_none_or(|approved| {
                    approved.plan_id != plan.plan_id
                        || approved.revision != plan.revision
                        || approved.content_hash != plan.content_hash
                })
            });
        if !blocked && run.state != ExecutionState::Paused && !run.pause_requested {
            batch
                .set_dispatch_control(assignment, &command.project_id, false, false)
                .await
                .map_err(database)?;
            let previous = run.revision;
            run.revision = Counter::new(
                previous
                    .get()
                    .checked_add(1)
                    .ok_or(ServiceError::Conflict)?,
            );
            run.state = ExecutionState::Queued;
            batch
                .put(
                    "assignment",
                    &actor(assignment.as_str())?,
                    Some(&command.project_id),
                    Some(&actor(assignment.as_str())?),
                    Some(previous.get()),
                    &value(&run)?,
                )
                .await
                .map_err(database)?;
            self.persist_turn_state(&mut batch, &run).await?;
            next.execution_state = Some(run.state.clone());
        }
        batch
            .audit(
                Some(&command.project_id),
                if approval {
                    "workflow.plan_approved"
                } else {
                    "workflow.question_answered"
                },
                &serde_json::json!({"assignment":assignment,"turn":run.turn_id}),
            )
            .await
            .map_err(database)?;
        self.commit_conversation_command(batch, &command, &session, &snapshot, next, None)
            .await
    }
}
