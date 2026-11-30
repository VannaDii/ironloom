//! Request-bound typed inference material under current execution and credential authority.
use super::*;
use assignments::stored_run;
use ironloom_config::factory::ProviderEndpoint;
use ironloom_models::{factory::InferenceRequest, providers::http::Secret};
use ironloom_observability::factory::BillingMode;
use ironloom_queue::factory::ExecutionState;
use ironloom_storage::postgres::dispatch::DispatchLease;

impl FactoryBackend {
    /// Resolves purpose-matched material only for an exact active admitted request and captured endpoint.
    /// Native control credentials and account billing never become generic inference bearer tokens.
    pub async fn provider_credentials(
        &self,
        session: &AuthenticatedSession,
        endpoint: &ProviderEndpoint,
        request: &InferenceRequest,
    ) -> Result<Secret, ServiceError> {
        self.resolve_provider_credentials(session, endpoint, request, None)
            .await
    }

    pub(super) async fn resolve_provider_credentials(
        &self,
        session: &AuthenticatedSession,
        endpoint: &ProviderEndpoint,
        request: &InferenceRequest,
        claim: Option<&DispatchLease>,
    ) -> Result<Secret, ServiceError> {
        if !matches!(
            request.selection.billing,
            BillingMode::ApiKey | BillingMode::Account
        ) || endpoint.billing != request.selection.billing
            || request.selection.engine.is_some()
            || endpoint.provider != request.selection.provider
        {
            return Err(ServiceError::Unavailable);
        }
        let credential = request
            .selection
            .credential_id
            .as_ref()
            .ok_or_else(forbidden)?;
        // Resolve immutable conversation identity before entering its existing control scope.
        // All mutable authority and the same mapping are rechecked inside the read-only guard.
        let original = stored_run(
            self.store
                .get("assignment", &actor(request.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &request.assignment_id,
        )?;
        let mut guard = self
            .store
            .inference_credentials(
                &session.operator_id,
                &session.session_id,
                &request.inference_id,
                &original.conversation_id,
            )
            .await
            .map_err(database)?;
        let persisted = guard.record();
        if persisted.request != value(request)?
            || persisted.worker != request.worker_id
            || persisted.assignment != request.assignment_id
            || persisted.node != self.infrastructure.node_id
        {
            return Err(forbidden());
        }
        if let Some(claim) = claim
            && (persisted.assignment != claim.assignment_id
                || persisted.node != claim.node_id
                || persisted.instance != claim.instance
                || persisted.fence != claim.fence
                || original.project_id != claim.project_id)
        {
            return Err(forbidden());
        }
        let run = stored_run(
            guard
                .get("assignment", &actor(request.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &request.assignment_id,
        )?;
        if claim.is_some()
            && (run.origin_session.session_id != session.session_id
                || run.origin_session.operator_id != session.operator_id)
        {
            return Err(forbidden());
        }
        if run.conversation_id != original.conversation_id
            || run.project_id != original.project_id
            || run.operator_id != session.operator_id
            || run.owner_node != self.infrastructure.node_id
            || run.turn_id != request.turn_id
            || run.state != ExecutionState::Running
            || run.pause_requested
        {
            return Err(forbidden());
        }
        let snapshot = conversations::stored_snapshot(
            guard
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &run.conversation_id,
        )?;
        if snapshot.active_assignment_id.as_ref() != Some(&run.assignment_id)
            || snapshot.session.active_turn_id.as_ref() != Some(&run.turn_id)
        {
            return Err(ServiceError::Conflict);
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
        .await?;
        self.require_worker(
            &run.operator_id,
            &request.worker_id,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        let worker = guard
            .get("role_worker", &actor(request.worker_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let role = ActorId::new(
            worker
                .body
                .get("role_id")
                .and_then(Value::as_str)
                .ok_or(ServiceError::Unavailable)?,
        )
        .map_err(|_| ServiceError::Unavailable)?;
        if worker.project.as_ref() != Some(&run.project_id)
            || worker.assignment.as_ref() != Some(&run.assignment_id)
            || worker.body
                != serde_json::json!({"worker_id":request.worker_id,"assignment_id":run.assignment_id,"role_id":role,"profile_id":request.selection.profile_id})
        {
            return Err(forbidden());
        }
        let global = guard
            .get(CONFIGURATION_KIND, &configuration_key(None)?)
            .await
            .map_err(database)?
            .map(|record| configuration_record(record, None))
            .transpose()?;
        let local = guard
            .get(
                CONFIGURATION_KIND,
                &configuration_key(Some(&run.project_id))?,
            )
            .await
            .map_err(database)?
            .map(|record| configuration_record(record, Some(&run.project_id)))
            .transpose()?;
        let empty = BTreeSet::new();
        let facts = ReadinessFacts {
            usable_profiles: &empty,
            workspace_available: true,
            sandbox_available: self.infrastructure.sandbox_available,
            node_enrolled: false,
        };
        let base = effective_snapshot(
            None,
            ironloom_service::configuration::ConfigurationRevision {
                current: global
                    .as_ref()
                    .map(|state| state.revision)
                    .unwrap_or(Counter::new(1)),
                git_identity: global
                    .as_ref()
                    .and_then(|state| state.git_identity_revision),
            },
            global.as_ref().and_then(|state| state.validation_revision),
            None,
            global.as_ref().map(|state| &state.changes),
            self.infrastructure.devices.clone(),
            &facts,
        )
        .map_err(ServiceError::Validation)?;
        let current = effective_snapshot(
            Some(run.project_id.clone()),
            ironloom_service::configuration::ConfigurationRevision {
                current: local
                    .as_ref()
                    .map(|state| state.revision)
                    .unwrap_or(Counter::new(1)),
                git_identity: None,
            },
            local.as_ref().and_then(|state| state.validation_revision),
            Some(&base),
            local.as_ref().map(|state| &state.changes),
            self.infrastructure.devices.clone(),
            &facts,
        )
        .map_err(ServiceError::Validation)?;
        let (configured, profile) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, &role)
                .map_err(ServiceError::Validation)?;
        let (live_role, live_profile) =
            ironloom_supervisor::workflow::configured_role(&current.roles, &current.models, &role)
                .map_err(ServiceError::Validation)?;
        if profile != live_profile
            || configured.reasoning_effort != live_role.reasoning_effort
            || profile.profile_id != request.selection.profile_id
            || profile.provider != request.selection.provider
            || profile.model_id != request.selection.model_id
            || profile.billing != request.selection.billing
            || profile.credential_id.as_ref() != Some(credential)
            || profile.engine != request.selection.engine
            || profile.generation_controls != request.controls
            || configured.reasoning_effort != request.selection.reasoning_effort
            || request.selection.revision.is_some()
            || request.selection.quantization.is_some()
            || request.selection.checkpoint_hash.is_some()
            || !request.selection.devices.is_empty()
            || !self.remote_profile_available(profile, &current.endpoints)
            || current
                .endpoints
                .iter()
                .find(|value| value.provider == profile.provider)
                != Some(endpoint)
        {
            return Err(ServiceError::Conflict);
        }
        self.inference_credential_material(
            guard,
            session,
            credential,
            request.selection.billing.clone(),
            &run.project_id,
            &run.conversation_id,
        )
        .await
    }
}
