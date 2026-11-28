//! Owning-record validation for native callbacks; wire adapters do not duplicate runtime records.
use super::*;
use assignments::TurnRecord;
use ironloom_native::rpc::{TurnMetadata, TurnStatus};
use ironloom_queue::factory::ExecutionState;

/// Validates one persisted turn version against its authorized immutable scope before rendering it.
/// The caller supplies the exact conversation watermark and separately checks current view authority.
pub fn native_turn_metadata(
    value: Value,
    conversation: &ConversationId,
    turn_id: &TurnId,
    project: &ProjectId,
) -> Result<TurnMetadata, ServiceError> {
    let turn: TurnRecord = serde_json::from_value(value).map_err(|_| ServiceError::Unavailable)?;
    if &turn.conversation_id != conversation
        || &turn.turn_id != turn_id
        || &turn.project_id != project
        || turn.revision.get() == 0
        || turn
            .started_at_ms
            .zip(turn.completed_at_ms)
            .is_some_and(|(start, end)| end < start)
    {
        return Err(ServiceError::Unavailable);
    }
    let status = match turn.state {
        ExecutionState::Completed => TurnStatus::Completed,
        ExecutionState::Terminated => TurnStatus::Interrupted,
        ExecutionState::Failed => TurnStatus::Failed,
        _ => TurnStatus::InProgress,
    };
    let terminal = matches!(
        status,
        TurnStatus::Completed | TurnStatus::Interrupted | TurnStatus::Failed
    );
    if terminal != turn.completed_at_ms.is_some() {
        return Err(ServiceError::Unavailable);
    }
    Ok(TurnMetadata {
        status,
        started_at_ms: turn.started_at_ms,
        completed_at_ms: turn.completed_at_ms,
        duration_ms: turn
            .started_at_ms
            .zip(turn.completed_at_ms)
            .map(|(start, end)| Counter::new(end.get() - start.get())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn value() -> Value {
        serde_json::json!({"turn_id":"turn","conversation_id":"conversation","project_id":"project","assignment_id":"assignment","revision":"1","state":"completed","started_at_ms":"100","completed_at_ms":"150"})
    }
    fn convert(value: Value) -> Result<TurnMetadata, ServiceError> {
        native_turn_metadata(
            value,
            &ConversationId::new("conversation").unwrap(),
            &TurnId::new("turn").unwrap(),
            &ProjectId::new("project").unwrap(),
        )
    }
    #[test]
    fn recorded_outcome_and_duration_require_exact_scope_and_consistent_timestamps() {
        let metadata = convert(value()).unwrap();
        assert!(matches!(metadata.status, TurnStatus::Completed));
        assert_eq!(metadata.duration_ms.unwrap().get(), 50);
        for field in ["turn_id", "conversation_id", "project_id"] {
            let mut wrong = value();
            wrong[field] = serde_json::json!("foreign");
            assert!(convert(wrong).is_err());
        }
        let mut reversed = value();
        reversed["completed_at_ms"] = serde_json::json!("90");
        assert!(convert(reversed).is_err());
        let mut incomplete = value();
        incomplete["completed_at_ms"] = Value::Null;
        assert!(convert(incomplete).is_err());
        let mut waiting = value();
        waiting["state"] = serde_json::json!("waiting_for_human");
        waiting["completed_at_ms"] = Value::Null;
        assert!(matches!(
            convert(waiting).unwrap().status,
            TurnStatus::InProgress
        ));
    }
}

/// Current native authority metadata. Protected OAuth/control bytes live in separate encrypted rows.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeConnectionRecord {
    pub operator_id: OperatorId,
    pub node_id: NodeId,
    pub session: AuthenticatedSession,
    pub generation: Counter,
    pub enabled: bool,
    pub state: NativeConnectionState,
    pub registration_id: Option<CredentialId>,
}
/// Owning current-connection record kind, shared only by runtime composition callbacks.
pub(crate) const NATIVE_CONNECTION_KIND: &str = "native_connection";
impl FactoryBackend {
    /// Rechecks current enrollment/session mapping within the caller's existing enrollment lock.
    pub async fn validate_native(
        &self,
        tx: &mut ironloom_storage::postgres::native::NativeTransaction,
        enrollment: &NativeEnrollment,
        session: &AuthenticatedSession,
    ) -> Result<(), ServiceError> {
        if !tx.owns_scope(&session.operator_id, &enrollment.node_id) {
            return Err(forbidden());
        }
        let key =
            ironloom_storage::postgres::native::scope(&session.operator_id, &enrollment.node_id)
                .map_err(database)?;
        let record = tx
            .get(NATIVE_CONNECTION_KIND, &key)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let current: NativeConnectionRecord =
            serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
        current.validate(enrollment, session)?;
        if !tx
            .session_active(&session.session_id)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ));
        }
        Ok(())
    }
}

impl NativeConnectionRecord {
    fn validate(
        &self,
        enrollment: &NativeEnrollment,
        session: &AuthenticatedSession,
    ) -> Result<(), ServiceError> {
        if self.operator_id != session.operator_id
            || self.node_id != enrollment.node_id
            || self.session != *session
            || self.generation != enrollment.authentication_generation
            || self.state.generation != self.generation
            || self.state.node_id != self.node_id
            || !self.enabled
            || !enrollment.enabled
            || self.state.enrollment.as_ref() != Some(enrollment)
            || self.registration_id.as_ref() != Some(&enrollment.control_registration_ref)
            || enrollment.operator_id != session.operator_id
        {
            return Err(forbidden());
        }
        Ok(())
    }
}

#[cfg(test)]
mod connection_tests {
    use super::*;
    #[test]
    fn native_binding_rejects_changed_session_generation_identity_or_preference() {
        let fixtures: Value =
            serde_json::from_str(include_str!("../../../../fixtures/contracts/decode.json"))
                .unwrap();
        let input = fixtures["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| {
                case["contract"] == "native_enrollment"
                    && case["expected_errors"].as_array().unwrap().is_empty()
            })
            .unwrap()["input"]
            .clone();
        let enrollment: NativeEnrollment = read(input).unwrap();
        let session = AuthenticatedSession::new(AuthenticatedSessionData {
            operator_id: enrollment.operator_id.clone(),
            session_id: ActorId::new("session").unwrap(),
            method: LoginMethod::Local,
            expires_at_ms: Counter::new(1000),
        })
        .unwrap();
        let current = NativeConnectionRecord {
            operator_id: session.operator_id.clone(),
            node_id: enrollment.node_id.clone(),
            session: session.clone(),
            generation: enrollment.authentication_generation,
            enabled: true,
            state: NativeConnectionState::new(NativeConnectionStateData {
                node_id: enrollment.node_id.clone(),
                generation: enrollment.authentication_generation,
                status: NativeConnectionStatus::Connected,
                enrollment: Some(enrollment.clone()),
            })
            .unwrap(),
            registration_id: Some(enrollment.control_registration_ref.clone()),
        };
        assert!(current.validate(&enrollment, &session).is_ok());
        for field in [
            "session",
            "generation",
            "enabled",
            "registration",
            "node",
            "operator",
        ] {
            let mut stale = current.clone();
            match field {
                "session" => {
                    let mut changed = (*session).clone();
                    changed.session_id = ActorId::new("other-session").unwrap();
                    stale.session = AuthenticatedSession::new(changed).unwrap();
                }
                "generation" => stale.generation = Counter::new(1),
                "enabled" => stale.enabled = false,
                "registration" => stale.registration_id = None,
                "node" => stale.node_id = NodeId::new("other-node").unwrap(),
                _ => stale.operator_id = OperatorId::new("other-human").unwrap(),
            }
            assert!(stale.validate(&enrollment, &session).is_err(), "{field}");
        }
    }
}
