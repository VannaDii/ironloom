//! Authorized current download/copy payloads over the existing durable scoped change feed.
use super::*;
use crate::downloads::{DOWNLOAD_KIND, DownloadState};
use ironloom_storage::postgres::changes::{ChangeCursor, ChangeDelivery, ChangeScope};

const PROJECTION_BUFFER: usize = 16;
/// One route-specific, authorized current-state payload, never an old event body.
#[derive(Serialize)]
#[serde(untagged)]
pub enum StateProjection {
    /// Actual current download metadata and its own scope watermark.
    Download(Box<DownloadProjection>),
    /// Actual complete copied instructions and their assignment watermark.
    InstructionCopies(InstructionCopiesProjection),
}
impl StateProjection {
    /// Returns only the watermark belonging to this exact route scope.
    pub fn watermark(&self) -> Counter {
        match self {
            Self::Download(value) => value.watermark,
            Self::InstructionCopies(value) => value.watermark,
        }
    }
}
/// Bounded viewer delivery; dropping it never cancels or mutates background work.
pub struct StateProjectionSubscription {
    /// Current typed snapshots or an explicit terminal resync/authority error.
    pub updates: tokio::sync::mpsc::Receiver<Result<StateProjection, ServiceError>>,
}
#[derive(Clone)]
enum Target {
    Download(ActorId),
    Copies(AssignmentId),
}
impl Target {
    fn scope(&self) -> ChangeScope {
        match self {
            Self::Download(id) => ChangeScope::Download(id.clone()),
            Self::Copies(id) => ChangeScope::Assignment(id.clone()),
        }
    }
}
impl FactoryBackend {
    /// Subscribes to authorized coalesced download payloads after a route-scoped watermark.
    pub async fn subscribe_download_progress(
        &self,
        session: AuthenticatedSession,
        id: ActorId,
        after: Option<Counter>,
    ) -> Result<StateProjectionSubscription, ServiceError> {
        self.subscribe_state_projection(session, Target::Download(id), after)
            .await
    }
    /// Subscribes to authorized complete copied instructions, including an empty initial list.
    pub async fn subscribe_instruction_copies(
        &self,
        session: AuthenticatedSession,
        id: AssignmentId,
        after: Option<Counter>,
    ) -> Result<StateProjectionSubscription, ServiceError> {
        self.subscribe_state_projection(session, Target::Copies(id), after)
            .await
    }
    async fn projection_project(
        &self,
        session: &AuthenticatedSession,
        target: &Target,
    ) -> Result<Option<ProjectId>, ServiceError> {
        match target {
            Target::Download(id) => {
                self.download_status(session.clone(), id.clone()).await?;
                let row = self
                    .store
                    .get(DOWNLOAD_KIND, id)
                    .await
                    .map_err(database)?
                    .ok_or_else(forbidden)?;
                Ok(row.project)
            }
            Target::Copies(id) => {
                self.instruction_copies(session.clone(), id.clone()).await?;
                let row = self
                    .store
                    .get("assignment", &actor(id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or_else(forbidden)?;
                Ok(Some(assignments::stored_run(row, id)?.project_id))
            }
        }
    }
    async fn current_projection(
        &self,
        session: &AuthenticatedSession,
        target: &Target,
    ) -> Result<StateProjection, ServiceError> {
        let project = self.projection_project(session, target).await?;
        match target {
            Target::Download(id) => {
                let (row, cursor) = self
                    .store
                    .get_with_change_cursor(DOWNLOAD_KIND, id, &target.scope())
                    .await
                    .map_err(database)?;
                let row = row.ok_or_else(forbidden)?;
                let state: DownloadState = read(row.body)?;
                if row.project != project
                    || row.assignment.is_some()
                    || state.attempt.download_id != *id
                    || state.attempt.project != project
                {
                    return Err(ServiceError::Unavailable);
                }
                // This reuses exact original source/session/credential revision authority, not metadata access alone.
                let mut tx = self
                    .store
                    .download_state(&session.operator_id, id)
                    .await
                    .map_err(database)?;
                self.validate_download(&mut tx, session, &state.attempt)
                    .await?;
                Ok(StateProjection::Download(Box::new(
                    DownloadProjection::new(DownloadProjectionData {
                        progress: state.progress.clone(),
                        watermark: Counter::new(cursor.sequence),
                    })
                    .map_err(ServiceError::Validation)?,
                )))
            }
            Target::Copies(id) => {
                let (rows, cursor) = self
                    .store
                    .assignment_records_with_change_cursor("instruction_copy", id)
                    .await
                    .map_err(database)?;
                let mut copies = Vec::with_capacity(rows.len());
                for row in rows {
                    if row.project != project || row.assignment.as_ref() != Some(id) {
                        return Err(ServiceError::Unavailable);
                    }
                    copies.push(read(row.body)?);
                }
                // Recheck actual current view before exposing every snapshot, not just subscribing.
                self.authenticated(session).await?;
                self.require(
                    &session.operator_id,
                    Resource::new(ResourceData {
                        kind: ResourceKind::Assignment,
                        id: actor(id.as_str())?,
                        project_id: project,
                    })
                    .map_err(ServiceError::Validation)?,
                    Permission::View,
                )
                .await?;
                Ok(StateProjection::InstructionCopies(
                    InstructionCopiesProjection::new(InstructionCopiesProjectionData {
                        assignment_id: id.clone(),
                        copies,
                        watermark: Counter::new(cursor.sequence),
                    })
                    .map_err(ServiceError::Validation)?,
                ))
            }
        }
    }
    async fn subscribe_state_projection(
        &self,
        session: AuthenticatedSession,
        target: Target,
        after: Option<Counter>,
    ) -> Result<StateProjectionSubscription, ServiceError> {
        // Scope discovery is authorized, but no data is delivered before all wake sources register.
        let project = self.projection_project(&session, &target).await?;
        let mut changes = self
            .store
            .subscribe_changes(ChangeCursor {
                scope: target.scope(),
                sequence: after.map_or(0, |value| value.get()),
            })
            .await
            .map_err(database)?;
        let mut grants = self
            .authority
            .subscribe_invalidation()
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        let mut sessions = self
            .store
            .subscribe_current_changes(ChangeScope::Operator(session.operator_id.clone()))
            .await
            .map_err(database)?;
        let mut installation = self
            .store
            .subscribe_current_changes(ChangeScope::Installation(
                InstallationId::new(self.installation.as_str())
                    .map_err(|_| ServiceError::Unavailable)?,
            ))
            .await
            .map_err(database)?;
        let mut projects = if let Some(project) = project {
            Some(
                self.store
                    .subscribe_current_changes(ChangeScope::Project(project))
                    .await
                    .map_err(database)?,
            )
        } else {
            None
        };
        let started = tokio::time::Instant::now();
        let lifetime = self
            .store
            .session_valid_for(&session.session_id, &session.operator_id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ))?;
        let deadline = started
            .checked_add(lifetime)
            .ok_or(ServiceError::Unavailable)?;
        let initial = self.current_projection(&session, &target).await?;
        if after.is_some_and(|after| after > initial.watermark()) {
            return Err(ServiceError::Conflict);
        }
        let (sender, updates) = tokio::sync::mpsc::channel(PROJECTION_BUFFER);
        let service = self.clone();
        let mut shutdown = self.reader_shutdown.subscribe();
        tokio::spawn(async move {
            let result: Result<(),ServiceError> = async {
                let mut next = Some(initial);
                let mut last = None;
                loop {
                    if let Some(projection) = next.take() {
                        if *shutdown.borrow() || sender.is_closed() { return Ok(()); }
                        if tokio::time::Instant::now() >= deadline { return Err(ServiceError::Authentication(AuthenticationError::Unauthenticated)); }
                        // Current authority is checked after snapshot and immediately before each actual emission.
                        tokio::select! {
                            _ = sender.closed() => return Ok(()),
                            _ = shutdown.changed() => return Ok(()),
                            _ = tokio::time::sleep_until(deadline) => return Err(ServiceError::Authentication(AuthenticationError::Unauthenticated)),
                            result = service.projection_project(&session,&target) => { result?; },
                        }
                        if tokio::time::Instant::now() >= deadline { return Err(ServiceError::Authentication(AuthenticationError::Unauthenticated)); }
                        if last.is_none_or(|last| projection.watermark() > last) {
                            if sender.capacity() < 2 { return Err(ServiceError::ResyncRequired); }
                            last = Some(projection.watermark());
                            if sender.try_send(Ok(projection)).is_err() { return Ok(()); }
                        }
                    }
                    let refresh = tokio::select! {
                        _ = sender.closed() => return Ok(()),
                        _ = shutdown.changed() => return Ok(()),
                        _ = tokio::time::sleep_until(deadline) => return Err(ServiceError::Authentication(AuthenticationError::Unauthenticated)),
                        value = changes.next() => match value.map_err(database)? { ChangeDelivery::Change(change) => last.is_none_or(|last|change.cursor.sequence > last.get()), ChangeDelivery::ResyncRequired(_) => return Err(ServiceError::ResyncRequired) },
                        value = grants.next() => { value.map_err(|_|ServiceError::Unavailable)?; true },
                        value = sessions.next() => { match value.map_err(database)? { ChangeDelivery::Change(_) => true, ChangeDelivery::ResyncRequired(_) => return Err(ServiceError::ResyncRequired) } },
                        value = installation.next() => { match value.map_err(database)? { ChangeDelivery::Change(_) => true, ChangeDelivery::ResyncRequired(_) => return Err(ServiceError::ResyncRequired) } },
                        value = async { match projects.as_mut() { Some(subscription) => subscription.next().await, None => std::future::pending().await } } => { match value.map_err(database)? { ChangeDelivery::Change(_) => true, ChangeDelivery::ResyncRequired(_) => return Err(ServiceError::ResyncRequired) } },
                    };
                    if refresh {
                        next = Some(tokio::select! {
                            _ = sender.closed() => return Ok(()),
                            _ = shutdown.changed() => return Ok(()),
                            _ = tokio::time::sleep_until(deadline) => return Err(ServiceError::Authentication(AuthenticationError::Unauthenticated)),
                            result = service.current_projection(&session,&target) => result?,
                        });
                    }
                }
            }.await;
            if let Err(error) = result {
                let _ = sender.try_send(Err(error));
            }
        });
        Ok(StateProjectionSubscription { updates })
    }
}
