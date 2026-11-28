//! Native reconnect retains the first shared command envelope under its actual actor/key/scope locks.
use super::*;
use assignments::{stored_run, stored_turn};
use conversations::stored_snapshot;
use ironloom_storage::postgres::native::NativeTransaction;
const PREPARED_KIND: &str = "native_prepared_command";
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepared {
    fingerprint: String,
    command: Command,
}
fn prepared_id(operator: &OperatorId, command: &CommandId) -> Result<ActorId, ServiceError> {
    actor(&format!(
        "native:{}:{}",
        operator.as_str(),
        command.as_str()
    ))
}
impl FactoryBackend {
    async fn native_command_conversation(
        &self,
        command: &Command,
    ) -> Result<ConversationId, ServiceError> {
        match &command.action {
            CommandAction::Input(value) => Ok(value.conversation_id.clone()),
            CommandAction::Steer(value) => Ok(value.conversation_id.clone()),
            CommandAction::Answer(value) => Ok(stored_turn(
                self.store
                    .get("turn", &actor(value.turn_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or_else(forbidden)?,
                &value.turn_id,
            )?
            .conversation_id),
            CommandAction::Control(value) => Ok(stored_run(
                self.store
                    .get("assignment", &actor(value.assignment_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or_else(forbidden)?,
                &value.assignment_id,
            )?
            .conversation_id),
            CommandAction::Approve(value) => {
                let row = self
                    .store
                    .get("workflow_plan", &actor(value.plan.plan_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or_else(forbidden)?;
                if row.project.as_ref() != Some(&command.project_id) {
                    return Err(forbidden());
                }
                let origin: super::PlanOrigin =
                    serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
                Ok(origin.conversation_id)
            }
            CommandAction::Budget(value) => Ok(value.conversation_id.clone()),
            CommandAction::Lesson(_) => Err(ServiceError::Unavailable),
        }
    }
    async fn native_command_access(
        &self,
        tx: &mut NativeTransaction,
        session: &AuthenticatedSession,
        command: &Command,
    ) -> Result<ConversationSnapshot, ServiceError> {
        let conversation = self.native_command_conversation(command).await?;
        tx.command_scope(&conversation).await.map_err(database)?;
        if !tx
            .session_active(&session.session_id)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ));
        }
        let snapshot = stored_snapshot(
            tx.get("conversation", &actor(conversation.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &conversation,
        )?;
        if snapshot.session.project_id != command.project_id {
            return Err(forbidden());
        }
        self.require(
            &session.operator_id,
            Resource::new(ResourceData {
                kind: ResourceKind::Conversation,
                id: actor(conversation.as_str())?,
                project_id: Some(command.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            if matches!(command.action, CommandAction::Control(_)) {
                Permission::View
            } else {
                Permission::Operate
            },
        )
        .await?;
        if let CommandAction::Control(control) = &command.action {
            self.require(
                &session.operator_id,
                Resource::new(ResourceData {
                    kind: ResourceKind::Assignment,
                    id: actor(control.assignment_id.as_str())?,
                    project_id: Some(command.project_id.clone()),
                })
                .map_err(ServiceError::Validation)?,
                Permission::Operate,
            )
            .await?;
        }
        if matches!(command.action, CommandAction::Approve(_)) {
            self.require(
                &session.operator_id,
                self.resource(Some(&command.project_id)).await?,
                Permission::Approve,
            )
            .await?;
        }
        Ok(snapshot)
    }
    /// Looks up the original shared envelope before mutable turn/question checks, under current grants.
    pub async fn native_replay(
        &self,
        session: AuthenticatedSession,
        key: CommandId,
        fingerprint: String,
    ) -> Result<Option<Command>, ServiceError> {
        self.authenticated(&session).await?;
        let mut tx = self
            .store
            .native_command_state(&session.operator_id, &key)
            .await
            .map_err(database)?;
        let Some(row) = tx
            .get(PREPARED_KIND, &prepared_id(&session.operator_id, &key)?)
            .await
            .map_err(database)?
        else {
            return Ok(None);
        };
        let prepared: Prepared =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        if prepared.fingerprint != fingerprint || prepared.command.command_id != key {
            return Err(ServiceError::Conflict);
        }
        self.native_command_access(&mut tx, &session, &prepared.command)
            .await?;
        tx.commit().await.map_err(database)?;
        Ok(Some(prepared.command))
    }
    /// Retains the first validated shared envelope atomically; a reconnect cannot adopt a new revision.
    pub async fn native_prepare(
        &self,
        session: AuthenticatedSession,
        fingerprint: String,
        candidate: Command,
    ) -> Result<Command, ServiceError> {
        self.authenticated(&session).await?;
        let mut tx = self
            .store
            .native_command_state(&session.operator_id, &candidate.command_id)
            .await
            .map_err(database)?;
        let id = prepared_id(&session.operator_id, &candidate.command_id)?;
        if let Some(row) = tx.get(PREPARED_KIND, &id).await.map_err(database)? {
            let prepared: Prepared =
                serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
            if prepared.fingerprint != fingerprint
                || prepared.command.command_id != candidate.command_id
            {
                return Err(ServiceError::Conflict);
            }
            self.native_command_access(&mut tx, &session, &prepared.command)
                .await?;
            tx.commit().await.map_err(database)?;
            return Ok(prepared.command);
        }
        let snapshot = self
            .native_command_access(&mut tx, &session, &candidate)
            .await?;
        if snapshot.revision != candidate.expected_revision {
            return Err(ServiceError::Conflict);
        }
        tx.put(
            PREPARED_KIND,
            &id,
            None,
            &value(&Prepared {
                fingerprint,
                command: candidate.clone(),
            })?,
        )
        .await
        .map_err(database)?;
        tx.commit().await.map_err(database)?;
        Ok(candidate)
    }
}
