//! Authenticated durable commands. Replay is checked before mutable execution preconditions.
use super::*;
use ironloom_observability::budget::BudgetError;

/// Causal identity for a durable conversation change; it grants no authority.
pub(super) struct ConversationChange {
    /// Explicit owning dispatch notifications and their existing final live checks.
    pub dispatch: Option<DispatchCommit>,
    /// Persisted human command or service observation identity.
    pub command_id: CommandId,
    /// Actual immutable project scope.
    pub project_id: ProjectId,
    /// Only authenticated human interactions update dashboard ordering.
    pub human_interaction: bool,
    /// Exact validated worker observation, independent from assignment completion.
    pub worker_event: Option<ironloom_workers::factory::WorkerEvent>,
}
/// Explicit values carried to one owning commit, not staged transaction state or authority.
pub(super) struct DispatchCommit {
    /// Complete affected scopes; append once after all owning writes.
    pub changes: Vec<ironloom_storage::postgres::changes::ChangeInput>,
    /// Actual existing command/origin session to recheck after feed-head waits.
    /// Only the confirmed-control service observation omits it; human/new work requires Some.
    pub session: Option<AuthenticatedSession>,
    /// Exact owner for a still-claimed state transition, rechecked after feed-head waits.
    pub claim: Option<ironloom_storage::postgres::dispatch::DispatchLease>,
    /// Actual locked lease released in this transaction, if any.
    pub released: Option<ironloom_storage::postgres::dispatch::DispatchLease>,
}
impl FactoryBackend {
    /// Executes supported typed commands under their existing resource/actor identities.
    /// An unavailable unfinished operation never dispatches work or fabricates a success receipt.
    pub async fn command(
        &self,
        session: AuthenticatedSession,
        command: Command,
    ) -> Result<CommandReceipt, ServiceError> {
        // Keep each existing handler in its own heap-owned future; an unrelated branch
        // must not enlarge the active command's poll frame.
        match &command.action {
            CommandAction::Lesson(_) => Box::pin(self.lesson_command(session, command)).await,
            CommandAction::Steer(request) => {
                Box::pin(self.steer_command(session, command.clone(), request.clone())).await
            }
            CommandAction::Control(request) => {
                Box::pin(self.control_command(session, command.clone(), request.clone())).await
            }
            CommandAction::Input(request) => {
                // Input retains the original role/session/configuration snapshot while projecting
                // grants. Keep that composed future off callers' nested command stacks.
                Box::pin(self.input_command(session, command.clone(), request.clone())).await
            }
            CommandAction::Budget(request) => {
                Box::pin(self.budget_command(session, command.clone(), request.clone())).await
            }
            CommandAction::Answer(request) => {
                Box::pin(self.answer_command(session, command.clone(), request.clone())).await
            }
            CommandAction::Approve(request) => {
                Box::pin(self.approve_command(session, command.clone(), request.clone())).await
            }
        }
    }
    /// Returns the original committed outcome only after rechecking present session/resource access.
    pub(super) async fn replayed_conversation_command(
        &self,
        session: &AuthenticatedSession,
        command: &Command,
        conversation: &ConversationId,
        resource: &Resource,
        outcome: Value,
    ) -> Result<CommandReceipt, ServiceError> {
        self.authenticated(session).await?;
        self.require(&session.operator_id, resource.clone(), Permission::Operate)
            .await?;
        let mut receipt = (*read::<CommandReceipt>(outcome)?).clone();
        if receipt.command_id != command.command_id
            || receipt
                .cursor
                .as_ref()
                .is_none_or(|cursor| &cursor.conversation_id != conversation)
        {
            return Err(ServiceError::Unavailable);
        }
        // Recover the original input's immutable parent mapping, even after a later turn starts.
        // A committed receipt with a failed grant write must not create a second assignment.
        let cursor = receipt.cursor.as_ref().ok_or(ServiceError::Unavailable)?;
        let after = cursor
            .sequence
            .get()
            .checked_sub(1)
            .ok_or(ServiceError::Unavailable)?;
        let events = self
            .store
            .events(conversation, after, 1)
            .await
            .map_err(database)?;
        let event: ServiceEvent =
            read(events.into_iter().next().ok_or(ServiceError::Unavailable)?)?;
        if event.cursor != *cursor
            || event.command_id != command.command_id
            || event.project_id != command.project_id
        {
            return Err(ServiceError::Unavailable);
        }
        let original = event.snapshot.as_ref().ok_or(ServiceError::Unavailable)?;
        let assignment = original
            .active_assignment_id
            .as_ref()
            .ok_or(ServiceError::Unavailable)?;
        self.recover_assignment_grant(&actor(assignment.as_str())?,serde_json::json!({"kind":"assignment_parent","project":command.project_id,"assignment":assignment})).await?;
        receipt.disposition = CommandDisposition::Replayed;
        CommandReceipt::new(receipt).map_err(ServiceError::Validation)
    }
    /// Commits an authenticated human command without fabricating an execution identity.
    pub(super) async fn commit_conversation_command(
        &self,
        mut batch: Box<Batch>,
        command: &Command,
        session: &AuthenticatedSession,
        previous: &ConversationSnapshot,
        draft: ConversationSnapshotData,
        item: Option<HistoryItem>,
    ) -> Result<CommandReceipt, ServiceError> {
        let assignment = draft
            .active_assignment_id
            .as_ref()
            .or(previous.active_assignment_id.as_ref())
            .ok_or(ServiceError::Conflict)?;
        let changes = batch.dispatch_changes(assignment).await.map_err(database)?;
        self.commit_conversation_change(
            batch,
            ConversationChange {
                dispatch: Some(DispatchCommit {
                    changes,
                    session: Some(session.clone()),
                    released: None,
                    claim: None,
                }),
                command_id: command.command_id.clone(),
                project_id: command.project_id.clone(),
                human_interaction: true,
                worker_event: None,
            },
            previous,
            draft,
            item,
        )
        .await
    }
    /// Persists state/history/event/outcome atomically; background observations never reorder projects.
    pub(super) async fn commit_conversation_change(
        &self,
        mut batch: Box<Batch>,
        change: ConversationChange,
        previous: &ConversationSnapshot,
        mut draft: ConversationSnapshotData,
        item: Option<HistoryItem>,
    ) -> Result<CommandReceipt, ServiceError> {
        let conversation = &previous.session.conversation_id;
        if &draft.session.conversation_id != conversation
            || draft.session.project_id != change.project_id
            || previous.session.project_id != change.project_id
        {
            return Err(ServiceError::Unavailable);
        }
        draft.revision = Counter::new(
            previous
                .revision
                .get()
                .checked_add(1)
                .ok_or(ServiceError::Conflict)?,
        );
        if change.human_interaction {
            let mut summary = (*draft.session).clone();
            summary.last_human_interaction_ms = Counter::new(
                batch
                    .conversation_interaction(conversation)
                    .await
                    .map_err(database)?,
            );
            draft.session = SessionSummary::new(summary).map_err(ServiceError::Validation)?;
            batch
                .human_interaction(&change.project_id)
                .await
                .map_err(database)?;
        }
        draft.cursor = ReplayCursor::new(ReplayCursorData {
            conversation_id: conversation.clone(),
            sequence: Counter::new(batch.next_sequence(conversation).await.map_err(database)?),
        })
        .map_err(ServiceError::Validation)?;
        let next = ConversationSnapshot::new(draft).map_err(ServiceError::Validation)?;
        batch
            .put(
                "conversation",
                &actor(conversation.as_str())?,
                Some(&change.project_id),
                None,
                Some(previous.revision.get()),
                &value(&next)?,
            )
            .await
            .map_err(database)?;
        let state_event = change.worker_event.is_none().then(|| next.clone());
        let event = ServiceEvent::new(ServiceEventData {
            cursor: next.cursor.clone(),
            command_id: change.command_id.clone(),
            project_id: change.project_id.clone(),
            event: change.worker_event,
            snapshot: state_event,
        })
        .map_err(ServiceError::Validation)?;
        batch
            .append_event(conversation, next.cursor.sequence.get(), &value(&event)?)
            .await
            .map_err(database)?;
        let turns = previous
            .session
            .active_turn_id
            .iter()
            .chain(next.session.active_turn_id.iter())
            .collect::<BTreeSet<_>>();
        for turn_id in turns {
            let record = batch
                .get("turn", &actor(turn_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            let turn = super::assignments::stored_turn(record, turn_id)?;
            if turn.conversation_id != *conversation || turn.project_id != change.project_id {
                return Err(ServiceError::Unavailable);
            }
            batch
                .turn_version(
                    conversation,
                    turn_id,
                    &turn.assignment_id,
                    next.cursor.sequence.get(),
                    &value(&turn)?,
                )
                .await
                .map_err(database)?;
        }
        if let Some(item) = item {
            if &item.conversation_id != conversation {
                return Err(ServiceError::Unavailable);
            }
            batch
                .history_version(
                    conversation,
                    &item.item_id,
                    &item.turn_id,
                    next.cursor.sequence.get(),
                    &value(&item)?,
                )
                .await
                .map_err(database)?;
        }
        let receipt = CommandReceipt::new(CommandReceiptData {
            command_id: change.command_id.clone(),
            disposition: CommandDisposition::Accepted,
            cursor: Some(next.cursor.clone()),
        })
        .map_err(ServiceError::Validation)?;
        let released = change
            .dispatch
            .as_ref()
            .and_then(|dispatch| dispatch.released.clone());
        if let Some(dispatch) = change.dispatch {
            batch
                .append_changes(&dispatch.changes)
                .await
                .map_err(database)?;
            // New assignment-parent enqueue adds an Installation head wait. Repeat the original
            // Input's two current Operate checks after that complete append, before final DB guards.
            if let Some(session) = &dispatch.session
                && dispatch.changes.iter().any(|input| matches!(&input.change,
                    ironloom_storage::postgres::changes::Change::GrantIntentChanged { operation }
                    if next.active_assignment_id.as_ref().is_some_and(|assignment| assignment.as_str() == operation.as_str())))
            {
                for (kind, id) in [
                    (ResourceKind::Conversation, actor(conversation.as_str())?),
                    (ResourceKind::Project, actor(change.project_id.as_str())?),
                ] {
                    self.require(&session.operator_id, Resource::new(ResourceData {
                        kind, id, project_id: Some(change.project_id.clone()),
                    }).map_err(ServiceError::Validation)?, Permission::Operate).await?;
                }
            }
            if let Some(session) = &dispatch.session
                && !batch
                    .session_active_for(&session.session_id, &session.operator_id)
                    .await
                    .map_err(database)?
            {
                return Err(ServiceError::Authentication(
                    AuthenticationError::Unauthenticated,
                ));
            }
            if let Some(claim) = dispatch.claim {
                batch.require_claim(&claim).await.map_err(database)?;
            }
            if let Some(released) = dispatch.released {
                batch
                    .require_released_claim(&released)
                    .await
                    .map_err(database)?;
            }
        }
        (*batch).commit(&value(&receipt)?).await.map_err(database)?;
        if let Some(released) = &released {
            self.owner_leases.record_release(released).await;
        }
        Ok(receipt)
    }
    async fn budget_command(
        &self,
        session: AuthenticatedSession,
        command: Command,
        request: BudgetCommand,
    ) -> Result<CommandReceipt, ServiceError> {
        let current = self
            .snapshot(session.clone(), request.conversation_id.clone())
            .await?;
        if command.project_id != current.session.project_id {
            return Err(forbidden());
        }
        let resource = Resource::new(ResourceData {
            kind: ResourceKind::Conversation,
            id: actor(request.conversation_id.as_str())?,
            project_id: Some(command.project_id.clone()),
        })
        .map_err(ServiceError::Validation)?;
        self.require(&session.operator_id, resource.clone(), Permission::Operate)
            .await?;
        let scope = actor(&format!(
            "conversation:{}",
            request.conversation_id.as_str()
        ))?;
        let operation = self
            .store
            .begin(
                &session.operator_id,
                &command.command_id,
                &value(&command)?,
                &scope,
            )
            .await
            .map_err(database)?;
        let mut batch = match operation {
            Operation::Replay(outcome) => {
                self.authenticated(&session).await?;
                self.require(&session.operator_id, resource.clone(), Permission::Operate)
                    .await?;
                let mut receipt = (*read::<CommandReceipt>(outcome)?).clone();
                if receipt.command_id != command.command_id
                    || receipt
                        .cursor
                        .as_ref()
                        .is_none_or(|cursor| cursor.conversation_id != request.conversation_id)
                {
                    return Err(ServiceError::Unavailable);
                }
                receipt.disposition = CommandDisposition::Replayed;
                return CommandReceipt::new(receipt).map_err(ServiceError::Validation);
            }
            Operation::Write(batch) => batch,
        };
        let key = actor(request.conversation_id.as_str())?;
        let record = batch
            .get("conversation", &key)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let snapshot = conversations::stored_snapshot(record, &request.conversation_id)?;
        if snapshot.session.project_id != command.project_id {
            return Err(forbidden());
        }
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
        if snapshot.revision != command.expected_revision {
            return Err(ServiceError::Conflict);
        }
        let budget =
            ironloom_observability::budget::edit(snapshot.budget.as_ref(), &request.budget)
                .map_err(|error| match error {
                    BudgetError::Conflict => ServiceError::Conflict,
                    BudgetError::Invalid(mut errors) => {
                        for error in &mut errors.fields {
                            error.field = format!("action.data.budget.{}", error.field);
                        }
                        ServiceError::Validation(errors)
                    }
                })?;
        let mut draft = (*snapshot).clone();
        draft.revision = Counter::new(
            snapshot
                .revision
                .get()
                .checked_add(1)
                .ok_or(ServiceError::Conflict)?,
        );
        draft.budget = Some(budget);
        let mut summary = (*draft.session).clone();
        summary.last_human_interaction_ms = Counter::new(
            batch
                .conversation_interaction(&request.conversation_id)
                .await
                .map_err(database)?,
        );
        draft.session = SessionSummary::new(summary).map_err(ServiceError::Validation)?;
        batch
            .human_interaction(&command.project_id)
            .await
            .map_err(database)?;
        draft.cursor = ReplayCursor::new(ReplayCursorData {
            conversation_id: request.conversation_id.clone(),
            sequence: Counter::new(
                batch
                    .next_sequence(&request.conversation_id)
                    .await
                    .map_err(database)?,
            ),
        })
        .map_err(ServiceError::Validation)?;
        let next = ConversationSnapshot::new(draft).map_err(ServiceError::Validation)?;
        batch
            .put(
                "conversation",
                &key,
                Some(&command.project_id),
                None,
                Some(snapshot.revision.get()),
                &value(&next)?,
            )
            .await
            .map_err(database)?;
        let event = ServiceEvent::new(ServiceEventData {
            cursor: next.cursor.clone(),
            command_id: command.command_id.clone(),
            project_id: command.project_id.clone(),
            event: None,
            snapshot: Some(next.clone()),
        })
        .map_err(ServiceError::Validation)?;
        batch
            .append_event(
                &request.conversation_id,
                next.cursor.sequence.get(),
                &value(&event)?,
            )
            .await
            .map_err(database)?;
        batch.audit(Some(&command.project_id),"budget.changed",&serde_json::json!({"conversation":request.conversation_id,"revision":next.budget.as_ref().map(|budget|budget.revision)})).await.map_err(database)?;
        let receipt = CommandReceipt::new(CommandReceiptData {
            command_id: command.command_id.clone(),
            disposition: CommandDisposition::Accepted,
            cursor: Some(next.cursor.clone()),
        })
        .map_err(ServiceError::Validation)?;
        (*batch).commit(&value(&receipt)?).await.map_err(database)?;
        Ok(receipt)
    }
}
