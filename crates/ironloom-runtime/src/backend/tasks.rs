//! Approved tasks bind one actual worker to an exact plan revision; completion is never inferred.
use super::*;
use assignments::AssignmentRun;
use ironloom_process_graph::factory::{PlanRevision, PlanTask};
use ironloom_storage::postgres::dispatch::DispatchLease;

pub(super) const TASK_WORKER_KIND: &str = "plan_task_worker";
const TASK_KIND: &str = "plan_task";

/// Immutable service-created task identity; this is not a caller-supplied grant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ApprovedTaskContext {
    pub(super) plan: PlanRevision,
    pub(super) task: PlanTask,
    pub(super) worker: WorkerId,
    pub(super) delegator: WorkerId,
    assignment: AssignmentId,
}
impl validation::Validate for ApprovedTaskContext {
    fn validate(&self) -> Result<(), validation::ValidationErrors> {
        if self
            .plan
            .tasks
            .iter()
            .find(|task| task.task_id == self.task.task_id)
            != Some(&self.task)
            || ironloom_process_graph::plan::content_hash(&self.plan)? != self.plan.content_hash
            || self.worker == self.delegator
        {
            return Err(validation::ValidationErrors::field(
                "task",
                "exact_approved_binding_required",
            ));
        }
        Ok(())
    }
}
impl Wire for ApprovedTaskContext {
    fn decode(bytes: &[u8]) -> Result<Self, validation::ValidationErrors> {
        Ok((*decode::<validation::Validated<Self>>(bytes)?).clone())
    }
}
fn task_key(
    assignment: &AssignmentId,
    plan: &PlanRevision,
    task: &WorkItemId,
) -> Result<ActorId, ServiceError> {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(&(
        assignment,
        &plan.plan_id,
        plan.revision,
        &plan.content_hash,
        task,
    ))
    .map_err(|_| ServiceError::Unavailable)?;
    actor(&hex::encode(Sha256::digest(bytes)))
}
impl FactoryBackend {
    /// Resolves only the already-created actual worker of one exact approved task.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn existing_delivery_task(
        &self,
        claim: &DispatchLease,
        root: &WorkerId,
        plan: &PlanRevision,
        task_id: &WorkItemId,
    ) -> Result<ApprovedTaskContext, ServiceError> {
        let mut batch = self.commit_batch(claim, root).await?;
        let run = assignments::stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?,
            &claim.assignment_id,
        )?;
        if self.current_task_plan(&mut batch, claim, &run).await? != *plan {
            return Err(ServiceError::ApprovalRequired);
        }
        let key = task_key(&claim.assignment_id, plan, task_id)?;
        let row = batch
            .get(TASK_KIND, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let context: ApprovedTaskContext = read(row.body)?;
        self.require_task_row(&row.project, &row.assignment, &run, &context)?;
        if context.plan != *plan
            || context.task.task_id != *task_id
            || self
                .require_current_assignment_task(&mut batch, claim, &context.worker)
                .await?
                != context
        {
            return Err(ServiceError::Conflict);
        }
        Ok(context)
    }
    async fn current_task_plan(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
    ) -> Result<PlanRevision, ServiceError> {
        batch.require_dispatch(claim).await.map_err(database)?;
        self.role_authority(claim, run).await?;
        if run.pause_requested
            || !matches!(
                run.state,
                ironloom_queue::factory::ExecutionState::Queued
                    | ironloom_queue::factory::ExecutionState::Running
            )
        {
            return Err(ServiceError::Conflict);
        }
        if !batch
            .session_active(&run.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        let plan = snapshot
            .plan
            .clone()
            .ok_or(ServiceError::ApprovalRequired)?;
        let approval = snapshot
            .approval
            .as_ref()
            .ok_or(ServiceError::ApprovalRequired)?;
        self.require_current_plan_validation(batch, &plan).await?;
        ironloom_supervisor::workflow::approve(
            &plan,
            approval,
            &approval.approved_by,
            &run.project_id,
        )
        .map_err(ServiceError::Validation)?;
        Ok(plan)
    }
    /// Resolves only an approved task; absent prerequisite completion creates no worker or queue.
    pub(super) async fn bind_assignment_task(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        delegator: &WorkerId,
        task_id: &WorkItemId,
        decision: &roles::RoleDecisionContext,
    ) -> Result<Option<ApprovedTaskContext>, ServiceError> {
        let plan = self.current_task_plan(batch, claim, run).await?;
        let current = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        if decision.plan.as_ref() != Some(&plan) || decision.approval != current.approval {
            return Err(ServiceError::ApprovalRequired);
        }
        self.require_worker(
            &run.operator_id,
            delegator,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        let task = plan
            .tasks
            .iter()
            .find(|task| &task.task_id == task_id)
            .cloned()
            .ok_or(ServiceError::ApprovalRequired)?;
        let (_, profile) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, &task.role_id)
                .map_err(ServiceError::Validation)?;
        if !plan.model_assignments.contains(&profile.profile_id) {
            return Err(ServiceError::ApprovalRequired);
        }
        for dependency in &task.depends_on {
            let key = task_key(&run.assignment_id, &plan, dependency)?;
            let Some(row) = batch.get(TASK_KIND, &key).await.map_err(database)? else {
                return Ok(None);
            };
            let previous: ApprovedTaskContext = read(row.body)?;
            self.require_task_row(&row.project, &row.assignment, run, &previous)?;
            if previous.plan != plan || &previous.task.task_id != dependency {
                return Err(ServiceError::Conflict);
            }
            let Some(completed) = batch
                .get("role_outcome", &actor(previous.worker.as_str())?)
                .await
                .map_err(database)?
            else {
                return Ok(None);
            };
            if completed.project.as_ref() != Some(&run.project_id)
                || completed.assignment.as_ref() != Some(&run.assignment_id)
                || completed.body.get("worker_id") != Some(&value(&previous.worker)?)
                || completed.body.get("role_id") != Some(&value(&previous.task.role_id)?)
            {
                return Err(ServiceError::Conflict);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if self
                .assignment_repair_active(batch, claim, &previous.worker, completed.revision)
                .await?
            {
                return Ok(None);
            }
        }
        let key = task_key(&run.assignment_id, &plan, task_id)?;
        if let Some(row) = batch.get(TASK_KIND, &key).await.map_err(database)? {
            let context: ApprovedTaskContext = read(row.body.clone())?;
            self.require_task_row(&row.project, &row.assignment, run, &context)?;
            if context.plan != plan || context.task != task || context.worker == *delegator {
                return Err(ServiceError::Conflict);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(repair) = &decision.repair {
                self.enroll_repair_task(batch, claim, repair, &context)
                    .await?;
            }
            return Ok(Some(context));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if decision.repair.is_some() {
            return Err(ServiceError::Conflict);
        }
        let context = ApprovedTaskContext {
            plan,
            task,
            worker: WorkerId::new(uuid::Uuid::new_v4().to_string())
                .map_err(|_| ServiceError::Unavailable)?,
            delegator: delegator.clone(),
            assignment: run.assignment_id.clone(),
        };
        let body = value(&context)?;
        for (kind, id) in [
            (TASK_KIND, key),
            (TASK_WORKER_KIND, actor(context.worker.as_str())?),
        ] {
            batch
                .put(
                    kind,
                    &id,
                    Some(&run.project_id),
                    Some(&actor(run.assignment_id.as_str())?),
                    None,
                    &body,
                )
                .await
                .map_err(database)?;
        }
        Ok(Some(context))
    }
    fn require_task_row(
        &self,
        project: &Option<ProjectId>,
        assignment: &Option<AssignmentId>,
        run: &AssignmentRun,
        context: &ApprovedTaskContext,
    ) -> Result<(), ServiceError> {
        if project.as_ref() != Some(&run.project_id)
            || assignment.as_ref() != Some(&run.assignment_id)
            || context.assignment != run.assignment_id
            || context.plan.project_id != run.project_id
        {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }
    /// Checks the service-created mapping before its genuine initial worker registration.
    pub(super) async fn require_assignment_task_registration(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
    ) -> Result<ApprovedTaskContext, ServiceError> {
        let run = assignments::stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let row = batch
            .get(TASK_WORKER_KIND, &actor(worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::ApprovalRequired)?;
        let context: ApprovedTaskContext = read(row.body.clone())?;
        self.require_task_row(&row.project, &row.assignment, &run, &context)?;
        let plan = self.current_task_plan(batch, claim, &run).await?;
        if context.worker != *worker || context.plan != plan {
            return Err(ServiceError::ApprovalRequired);
        }
        let key = task_key(&run.assignment_id, &plan, &context.task.task_id)?;
        let mapped = batch
            .get(TASK_KIND, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if mapped.body != value(&context)? {
            return Err(ServiceError::Conflict);
        }
        let (_, profile) = ironloom_supervisor::workflow::configured_role(
            &run.roles,
            &run.models,
            &context.task.role_id,
        )
        .map_err(ServiceError::Validation)?;
        if !plan.model_assignments.contains(&profile.profile_id) {
            return Err(ServiceError::ApprovalRequired);
        }
        if let Some(row) = batch
            .get("role_worker", &actor(worker.as_str())?)
            .await
            .map_err(database)?
            && (row.project.as_ref() != Some(&run.project_id)
                || row.assignment.as_ref() != Some(&run.assignment_id)
                || row.body
                    != serde_json::json!({"worker_id":worker,"assignment_id":run.assignment_id,"role_id":context.task.role_id,"profile_id":profile.profile_id}))
        {
            return Err(ServiceError::Conflict);
        }
        Ok(context)
    }
    /// Requires an actually registered, currently authorized worker for the exact approved task.
    pub(super) async fn require_current_assignment_task(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
    ) -> Result<ApprovedTaskContext, ServiceError> {
        let context = self
            .require_assignment_task_registration(batch, claim, worker)
            .await?;
        let row = batch
            .get("role_worker", &actor(worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::ApprovalRequired)?;
        let run = assignments::stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        if row.assignment.as_ref() != Some(&run.assignment_id) {
            return Err(ServiceError::Conflict);
        }
        self.require_worker(
            &run.operator_id,
            worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        Ok(context)
    }
    /// Reopens the same staged registration under live original authority without requiring its yet-uncreated worker grant.
    pub(super) async fn require_task_registration_retry(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        expected: &ApprovedTaskContext,
    ) -> Result<(), ServiceError> {
        let mut batch = self
            .workspace_batch(
                run,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
                &serde_json::json!({"task_registration":expected.worker}),
            )
            .await?;
        batch.lock_configuration().await.map_err(database)?;
        if self
            .require_assignment_task_registration(&mut batch, claim, &expected.worker)
            .await?
            != *expected
        {
            return Err(ServiceError::Conflict);
        }
        batch
            .commit(&serde_json::json!({"worker_id":expected.worker}))
            .await
            .map_err(database)?;
        Ok(())
    }
    /// Uses the existing conversation transaction before admitting a task's new model request.
    pub(super) async fn require_task_request(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        worker: &WorkerId,
    ) -> Result<(), ServiceError> {
        let mut batch = self
            .workspace_batch(
                run,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
                &serde_json::json!({"task_request":worker}),
            )
            .await?;
        batch.lock_configuration().await.map_err(database)?;
        self.require_current_assignment_task(&mut batch, claim, worker)
            .await?;
        batch
            .commit(&serde_json::json!({"worker_id": worker}))
            .await
            .map_err(database)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context() -> ApprovedTaskContext {
        let task: PlanTask = serde_json::from_value(serde_json::json!({"task_id":"implement","role_id":"builder","brief":"Exact task","write_files":["src/change.rs"],"write_directories":[],"depends_on":[]})).unwrap();
        let mut draft = ironloom_process_graph::factory::PlanRevisionData {
            git_identity: None,
            git_identity_revision: None,
            tasks: vec![task.clone()],
            integration_order: vec![],
            validation: None,
            validation_revision: None,
            plan_id: PlanId::new("plan").unwrap(),
            revision: Counter::new(1),
            project_id: ProjectId::new("project").unwrap(),
            scope: "Exact work".into(),
            assumptions: vec![],
            acceptance_criteria: vec!["Tested".into()],
            content_hash: actor("pending").unwrap(),
            model_assignments: vec![ModelProfileId::new("selected").unwrap()],
            allowed_permissions: vec![],
        };
        draft.content_hash =
            ironloom_process_graph::plan::content_hash(&PlanRevision::new(draft.clone()).unwrap())
                .unwrap();
        ApprovedTaskContext {
            plan: PlanRevision::new(draft).unwrap(),
            task,
            worker: WorkerId::new("child").unwrap(),
            delegator: WorkerId::new("parent").unwrap(),
            assignment: AssignmentId::new("assignment").unwrap(),
        }
    }
    #[test]
    fn actual_worker_binding_rejects_altered_scope_and_self_delegation() {
        let original = context();
        let body = serde_json::to_vec(&original).unwrap();
        assert_eq!(ApprovedTaskContext::decode(&body).unwrap(), original);
        let mut changed = serde_json::to_value(&original).unwrap();
        changed["task"]["write_files"] = serde_json::json!(["other.rs"]);
        assert!(ApprovedTaskContext::decode(&serde_json::to_vec(&changed).unwrap()).is_err());
        changed = serde_json::to_value(&original).unwrap();
        changed["worker"] = serde_json::json!("parent");
        assert!(ApprovedTaskContext::decode(&serde_json::to_vec(&changed).unwrap()).is_err());
    }
    #[test]
    fn mapping_key_separates_real_assignment_and_exact_plan_revision() {
        let original = context();
        let key = task_key(&original.assignment, &original.plan, &original.task.task_id).unwrap();
        assert_ne!(
            key,
            task_key(
                &AssignmentId::new("another").unwrap(),
                &original.plan,
                &original.task.task_id
            )
            .unwrap()
        );
        let mut revised = (*original.plan).clone();
        revised.revision = Counter::new(2);
        revised.content_hash = ironloom_process_graph::plan::content_hash(
            &PlanRevision::new(revised.clone()).unwrap(),
        )
        .unwrap();
        assert_ne!(
            key,
            task_key(
                &original.assignment,
                &PlanRevision::new(revised).unwrap(),
                &original.task.task_id
            )
            .unwrap()
        );
    }
}
