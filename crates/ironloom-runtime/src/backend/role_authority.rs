//! Explicit worker delegation before inference or workflow proposals; revocation is never restored.
use super::*;
use assignments::stored_run;
use ironloom_models::factory::InferenceRequest;
use ironloom_policy::live::Relationship;
use ironloom_storage::postgres::dispatch::DispatchLease;

const WORKER_KIND: &str = "role_worker";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerGrantIntent {
    resource_kind: String,
    resource_id: ActorId,
    assignment_id: AssignmentId,
}
impl FactoryBackend {
    /// Persists one exact configured worker identity and its initial grant intent before inference I/O.
    pub(super) async fn authorize_response_worker(
        &self,
        claim: &DispatchLease,
        role: &ActorId,
        request: &InferenceRequest,
    ) -> Result<(), ServiceError> {
        let run = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        self.role_authority(claim, &run).await?;
        let (_, profile) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, role)
                .map_err(ServiceError::Validation)?;
        if request.assignment_id != run.assignment_id
            || request.turn_id != run.turn_id
            || request.selection.profile_id != profile.profile_id
            || !run.next_roles.contains(role)
        {
            return Err(ServiceError::Conflict);
        }
        self.authorize_role_worker(claim, &run, role, &request.worker_id)
            .await
    }
    /// Establishes the actual configured worker before local loading or inference preparation.
    /// This uses the same original grant intent as response admission and never restores revocation.
    pub(super) async fn authorize_role_worker(
        &self,
        claim: &DispatchLease,
        run: &assignments::AssignmentRun,
        role: &ActorId,
        worker_id: &WorkerId,
    ) -> Result<(), ServiceError> {
        self.role_authority(claim, run).await?;
        let (_, profile) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, role)
                .map_err(ServiceError::Validation)?;
        if !run.next_roles.contains(role) {
            return Err(ServiceError::Conflict);
        }
        let worker = actor(worker_id.as_str())?;
        let body = serde_json::json!({"worker_id":worker_id,"assignment_id":run.assignment_id,"role_id":role,"profile_id":profile.profile_id});
        if let Some(record) = self
            .store
            .get(WORKER_KIND, &worker)
            .await
            .map_err(database)?
        {
            if record.body != body
                || record.project.as_ref() != Some(&run.project_id)
                || record.assignment.as_ref() != Some(&run.assignment_id)
            {
                return Err(ServiceError::Conflict);
            }
        } else {
            let command = CommandId::new(format!("worker-{}-register", worker_id.as_str()))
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
            if let Operation::Write(mut batch) = operation {
                batch.require_dispatch(claim).await.map_err(database)?;
                self.role_authority(claim, run).await?;
                batch
                    .put(
                        WORKER_KIND,
                        &worker,
                        Some(&run.project_id),
                        Some(&actor(run.assignment_id.as_str())?),
                        None,
                        &body,
                    )
                    .await
                    .map_err(database)?;
                let grant_change = batch
                    .grant_intent(
                        &worker,
                        &value(&WorkerGrantIntent {
                            resource_kind: WORKER_KIND.into(),
                            resource_id: worker.clone(),
                            assignment_id: run.assignment_id.clone(),
                        })?,
                    )
                    .await
                    .map_err(database)?;
                batch
                    .append_changes(&grant_change.into_iter().collect::<Vec<_>>())
                    .await
                    .map_err(database)?;
                self.role_authority(claim, run).await?;
                batch.require_dispatch(claim).await.map_err(database)?;
                (*batch).commit(&body).await.map_err(database)?;
            }
        }
        self.recover_worker_grants(&worker, &worker).await?;
        self.require_worker(
            &run.operator_id,
            worker_id,
            &run.assignment_id,
            &run.project_id,
        )
        .await
    }
    /// Replays only a pending first projection, never a deliberately revoked completed delegation.
    pub(super) async fn recover_worker_grants(
        &self,
        worker: &ActorId,
        operation: &ActorId,
    ) -> Result<(), ServiceError> {
        use ironloom_storage::postgres::GrantDisposition;
        let mut guard = self
            .store
            .resource_grants(WORKER_KIND, worker)
            .await
            .map_err(database)?;
        let saved = guard
            .intent(operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let intent: WorkerGrantIntent =
            serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
        if intent.resource_kind != WORKER_KIND
            || intent.resource_id != *worker
            || operation != worker
        {
            return Err(ServiceError::Unavailable);
        }
        match saved.disposition {
            GrantDisposition::Applied => return Ok(()),
            GrantDisposition::Admitted => return Err(ServiceError::Unavailable),
            GrantDisposition::Prepared => {}
        }
        let record = guard.current().ok_or(ServiceError::Unavailable)?;
        let assignment = record
            .assignment
            .as_ref()
            .ok_or(ServiceError::Unavailable)?;
        let run = stored_run(
            self.store
                .get("assignment", &actor(assignment.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            assignment,
        )?;
        let role: ActorId = serde_json::from_value(
            record
                .body
                .get("role_id")
                .cloned()
                .ok_or(ServiceError::Unavailable)?,
        )
        .map_err(|_| ServiceError::Unavailable)?;
        let profile: ModelProfileId = serde_json::from_value(
            record
                .body
                .get("profile_id")
                .cloned()
                .ok_or(ServiceError::Unavailable)?,
        )
        .map_err(|_| ServiceError::Unavailable)?;
        let worker_id: WorkerId = serde_json::from_value(
            record
                .body
                .get("worker_id")
                .cloned()
                .ok_or(ServiceError::Unavailable)?,
        )
        .map_err(|_| ServiceError::Unavailable)?;
        let (_, configured) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, &role)
                .map_err(ServiceError::Validation)?;
        if intent.assignment_id != run.assignment_id
            || worker_id.as_str() != worker.as_str()
            || profile != configured.profile_id
            || !run.next_roles.contains(&role)
            || record.project.as_ref() != Some(&run.project_id)
            || record.body.get("assignment_id").and_then(Value::as_str)
                != Some(run.assignment_id.as_str())
        {
            return Err(ServiceError::Unavailable);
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
        let delegation = Relationship::new(
            format!("worker:{}", intent.resource_id.as_str()),
            "delegated",
            format!("assignment:{}", intent.assignment_id.as_str()),
        )
        .map_err(|_| ServiceError::Unavailable)?;
        // Commit original admission before transport; an unknown response must never regrant.
        guard.prepare_admission(operation).await.map_err(database)?;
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
        if *self.reader_shutdown.borrow() {
            return Err(ServiceError::Unavailable);
        }
        guard.commit_admission().await.map_err(database)?;
        self.authority
            .write(vec![delegation], vec![])
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        self.store
            .resource_grants(WORKER_KIND, worker)
            .await
            .map_err(database)?
            .complete_intent(operation)
            .await
            .map_err(database)
    }
    /// Checks current human authority and the exact worker's explicit assignment delegation.
    pub(super) async fn require_worker(
        &self,
        operator: &OperatorId,
        worker: &WorkerId,
        assignment: &AssignmentId,
        project: &ProjectId,
    ) -> Result<(), ServiceError> {
        let request = AuthorityCheck::new(AuthorityCheckData {
            operator_id: operator.clone(),
            worker_id: Some(worker.clone()),
            assignment_id: Some(assignment.clone()),
            resource: Resource::new(ResourceData {
                kind: ResourceKind::Assignment,
                id: actor(assignment.as_str())?,
                project_id: Some(project.clone()),
            })
            .map_err(ServiceError::Validation)?,
            permission: Permission::Operate,
            authorization_model: model_revision(),
        })
        .map_err(ServiceError::Validation)?;
        match self.authority.check(request).await {
            AuthorizationOutcome::Allowed => Ok(()),
            AuthorizationOutcome::Denied => Err(forbidden()),
            AuthorizationOutcome::ApprovalRequired => Err(ServiceError::ApprovalRequired),
            AuthorizationOutcome::Unavailable => Err(ServiceError::Unavailable),
        }
    }
}
