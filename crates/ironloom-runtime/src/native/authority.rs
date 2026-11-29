//! Native identity and record reads delegate all execution and selection decisions to the service.
use super::*;
use ironloom_core::{
    BoxFuture, CommandId, Counter, ItemId, ProjectId, TurnId, validation::ValidationErrors,
};
use ironloom_native::{
    items::CompletedItem,
    relay::Peer,
    rpc::{
        NativeAuthority, NativeTurn, NativeTurnPage, NativeTurnQuery, StartHints, ThreadContext,
        TurnMetadata,
    },
};
use ironloom_service::factory::*;
use ironloom_storage::postgres::TurnWindow;

fn storage(error: DatabaseError) -> ServiceError {
    match error {
        DatabaseError::Conflict => ServiceError::Conflict,
        DatabaseError::NotFound => ServiceError::Authentication(AuthenticationError::Forbidden),
        _ => ServiceError::Unavailable,
    }
}
fn relay(error: RelayError) -> ServiceError {
    match error {
        RelayError::Authentication => {
            ServiceError::Authentication(AuthenticationError::Unauthenticated)
        }
        RelayError::ApprovalRequired => ServiceError::ApprovalRequired,
        _ => ServiceError::Unavailable,
    }
}
impl NativeRuntime {
    async fn authenticated(&self, session: &AuthenticatedSession) -> Result<(), ServiceError> {
        if session != &self.session {
            return Err(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ));
        }
        self.transaction()
            .await
            .map_err(relay)?
            .commit()
            .await
            .map_err(storage)
    }
}
impl NativeAuthority for NativeRuntime {
    fn session(&self, peer: Peer) -> BoxFuture<'_, Result<AuthenticatedSession, ServiceError>> {
        Box::pin(async move {
            let mut tx = self.transaction().await.map_err(relay)?;
            let (_, mut state) = self.state(&mut tx).await.map_err(relay)?;
            state.stream(&peer).map_err(relay)?;
            tx.commit().await.map_err(storage)?;
            Ok(self.session.clone())
        })
    }
    fn home(&self, session: AuthenticatedSession) -> BoxFuture<'_, Result<PathBuf, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            Ok(self.home.clone())
        })
    }
    fn turn(
        &self,
        session: AuthenticatedSession,
        conversation: ConversationId,
        turn: TurnId,
    ) -> BoxFuture<'_, Result<TurnMetadata, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            let snapshot = self.backend.snapshot(session, conversation.clone()).await?;
            let record = self
                .store
                .get(
                    "turn",
                    &ActorId::new(turn.as_str()).map_err(|_| ServiceError::Unavailable)?,
                )
                .await
                .map_err(storage)?
                .ok_or(ServiceError::Conflict)?;
            if record
                .body
                .get("revision")
                .cloned()
                .and_then(|value| serde_json::from_value::<Counter>(value).ok())
                != Some(Counter::new(record.revision))
                || record.project.as_ref() != Some(&snapshot.session.project_id)
                || record.assignment.as_ref().map(|id| id.as_str())
                    != record
                        .body
                        .get("assignment_id")
                        .and_then(serde_json::Value::as_str)
            {
                return Err(ServiceError::Unavailable);
            }
            crate::backend::native_turn_metadata(
                record.body,
                &conversation,
                &turn,
                &snapshot.session.project_id,
            )
        })
    }
    fn items(
        &self,
        session: AuthenticatedSession,
        as_of: ReplayCursor,
        turn: TurnId,
        items: Vec<ItemId>,
    ) -> BoxFuture<'_, Result<Vec<HistoryItem>, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            self.backend
                .snapshot(session, as_of.conversation_id.clone())
                .await?;
            let rows = self
                .store
                .history_items(&as_of.conversation_id, as_of.sequence.get(), &turn, &items)
                .await
                .map_err(storage)?;
            rows.into_iter()
                .map(|row| {
                    let item: HistoryItem =
                        serde_json::from_value(row).map_err(|_| ServiceError::Unavailable)?;
                    if item.conversation_id != as_of.conversation_id
                        || item.turn_id != turn
                        || !items.contains(&item.item_id)
                    {
                        return Err(ServiceError::Unavailable);
                    }
                    Ok(item)
                })
                .collect()
        })
    }
    fn turns(
        &self,
        session: AuthenticatedSession,
        query: NativeTurnQuery,
    ) -> BoxFuture<'_, Result<NativeTurnPage, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            if query.limit.get() == 0 || query.limit.get() > MAX_SESSION_PAGE {
                return Err(ServiceError::Conflict);
            }
            let snapshot = self
                .backend
                .snapshot(session, query.as_of.conversation_id.clone())
                .await?;
            let rows = self
                .store
                .turns(TurnWindow {
                    conversation: &query.as_of.conversation_id,
                    as_of: query.as_of.sequence.get(),
                    anchor: query.anchor.as_ref(),
                    forward: query.direction == HistoryDirection::Forward,
                    inclusive: query.inclusive,
                    limit: (query.limit.get() + 1)
                        .try_into()
                        .map_err(|_| ServiceError::Conflict)?,
                })
                .await
                .map_err(storage)?;
            let more = rows.len() > query.limit.get() as usize;
            let turns = rows
                .into_iter()
                .take(query.limit.get() as usize)
                .map(|(turn_id, body)| {
                    Ok(NativeTurn {
                        metadata: crate::backend::native_turn_metadata(
                            body,
                            &query.as_of.conversation_id,
                            &turn_id,
                            &snapshot.session.project_id,
                        )?,
                        turn_id,
                    })
                })
                .collect::<Result<Vec<_>, ServiceError>>()?;
            let next_anchor = if more {
                turns.last().map(|turn| turn.turn_id.clone())
            } else {
                None
            };
            Ok(NativeTurnPage {
                as_of: query.as_of,
                direction: query.direction,
                turns,
                next_anchor,
            })
        })
    }
    fn completed(
        &self,
        session: AuthenticatedSession,
        cursor: ReplayCursor,
        item: ItemId,
    ) -> BoxFuture<'_, Result<Vec<CompletedItem>, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            self.backend.native_completed(session, cursor, item).await
        })
    }
    fn start(
        &self,
        session: AuthenticatedSession,
        request: CreateConversation,
        hints: StartHints,
        fingerprint: String,
    ) -> BoxFuture<'_, Result<ConversationSnapshot, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            self.backend
                .native_start(session, request, hints, fingerprint)
                .await
        })
    }
    fn project(
        &self,
        session: AuthenticatedSession,
        project: Option<ProjectId>,
        cwd: Option<String>,
    ) -> BoxFuture<'_, Result<ProjectId, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            if let Some(project) = project {
                self.backend
                    .configuration(session, Some(project.clone()))
                    .await?;
                if cwd.as_ref().is_some_and(|cwd| {
                    std::path::Path::new(cwd)
                        != self.projects_root.join(project.as_str()).join("repository")
                }) {
                    return Err(ServiceError::Conflict);
                }
                return Ok(project);
            }
            let cwd = cwd.ok_or_else(|| {
                ServiceError::Validation(ValidationErrors::field(
                    "project",
                    "project_or_cwd_required",
                ))
            })?;
            let mut after = None;
            loop {
                let page = self
                    .backend
                    .projects(
                        session.clone(),
                        ProjectQuery::new(ProjectQueryData {
                            after,
                            limit: Counter::new(MAX_SESSION_PAGE),
                        })
                        .map_err(ServiceError::Validation)?,
                    )
                    .await?;
                for project in &page.projects {
                    if std::path::Path::new(&cwd)
                        == self
                            .projects_root
                            .join(project.project_id.as_str())
                            .join("repository")
                    {
                        return Ok(project.project_id.clone());
                    }
                }
                after = page.next_after.clone();
                if after.is_none() {
                    return Err(ServiceError::Authentication(AuthenticationError::Forbidden));
                }
            }
        })
    }
    fn context(
        &self,
        session: AuthenticatedSession,
        conversation: ConversationId,
    ) -> BoxFuture<'_, Result<ThreadContext, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            self.backend.native_context(session, conversation).await
        })
    }
    fn replay(
        &self,
        session: AuthenticatedSession,
        key: CommandId,
        fingerprint: String,
    ) -> BoxFuture<'_, Result<Option<Command>, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            self.backend.native_replay(session, key, fingerprint).await
        })
    }
    fn prepare(
        &self,
        session: AuthenticatedSession,
        fingerprint: String,
        candidate: Command,
    ) -> BoxFuture<'_, Result<Command, ServiceError>> {
        Box::pin(async move {
            self.authenticated(&session).await?;
            self.backend
                .native_prepare(session, fingerprint, candidate)
                .await
        })
    }
}
