//! Original authorized source-plan observations for one actual planning response.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_process_graph::factory::{
    PlanIntegration, PlanIntegrationData, PlanIntegrationSelection, PlanRevision,
};
use ironloom_storage::postgres::mutations::MutationState;
use ironloom_worktrees::factory::AssignmentWorkspace;

/// Immutable source facts exposed before the original request, without model-selected hashes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlanSource {
    source_assignment: AssignmentId,
    source_start_revision: ActorId,
    source_plan_id: PlanId,
    source_plan_revision: Counter,
    source_plan_hash: ActorId,
}
impl PlanSource {
    fn bind(&self, task: WorkItemId) -> Result<PlanIntegration, ServiceError> {
        PlanIntegration::new(PlanIntegrationData {
            source_assignment: self.source_assignment.clone(),
            source_start_revision: self.source_start_revision.clone(),
            source_plan_id: self.source_plan_id.clone(),
            source_plan_revision: self.source_plan_revision,
            source_plan_hash: self.source_plan_hash.clone(),
            task_id: task,
        })
        .map_err(ServiceError::Validation)
    }
}
impl FactoryBackend {
    async fn plan_source(
        &self,
        destination: &AssignmentRun,
        worker: Option<&WorkerId>,
        source: &AssignmentId,
    ) -> Result<Option<PlanSource>, ServiceError> {
        if source == &destination.assignment_id {
            return Ok(None);
        }
        let check = AuthorityCheck::new(AuthorityCheckData {
            operator_id: destination.operator_id.clone(),
            worker_id: worker.cloned(),
            assignment_id: worker.map(|_| destination.assignment_id.clone()),
            resource: Resource::new(ResourceData {
                kind: ResourceKind::Assignment,
                id: actor(source.as_str())?,
                project_id: Some(destination.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            permission: Permission::View,
            authorization_model: model_revision(),
        })
        .map_err(ServiceError::Validation)?;
        match self.authority.check(check).await {
            AuthorizationOutcome::Allowed => {}
            AuthorizationOutcome::Denied | AuthorizationOutcome::ApprovalRequired => {
                return Ok(None);
            }
            AuthorizationOutcome::Unavailable => return Err(ServiceError::Unavailable),
        }
        // No source metadata is exposed before the importing human/worker's actual View check.
        let Some(saved) = self
            .store
            .get("assignment", &actor(source.as_str())?)
            .await
            .map_err(database)?
        else {
            return Ok(None);
        };
        let run = stored_run(saved, source)?;
        if run.project_id != destination.project_id || run.owner_node != destination.owner_node {
            return Ok(None);
        }
        let Some(saved) = self
            .store
            .get(workspaces::WORKSPACE_KIND, &actor(source.as_str())?)
            .await
            .map_err(database)?
        else {
            return Ok(None);
        };
        let binding: AssignmentWorkspace = read(saved.body)?;
        let Some(mutation) = self
            .store
            .mutation(&actor(&format!("workspace-{}", source.as_str()))?)
            .await
            .map_err(database)?
        else {
            return Ok(None);
        };
        if saved.project.as_ref() != Some(&run.project_id)
            || saved.assignment.as_ref() != Some(source)
            || binding.assignment_id != *source
            || binding.project_id != run.project_id
            || binding.owner_node != run.owner_node
            || binding.branch.as_str() != format!("assignment/{}", source.as_str())
            || mutation.assignment_id != *source
            || mutation.fence != binding.mutation_fence
            || mutation.operation.as_str() != workspaces::CREATE_WORKSPACE
            || mutation.body != value(&binding)?
        {
            return Err(ServiceError::Unavailable);
        }
        if mutation.state != MutationState::Applied {
            return Ok(None);
        }
        let snapshot = self.role_snapshot(&run).await?;
        let (Some(plan), Some(approval)) = (snapshot.plan.as_ref(), snapshot.approval.as_ref())
        else {
            return Ok(None);
        };
        if ironloom_supervisor::workflow::approve(
            plan,
            approval,
            &approval.approved_by,
            &run.project_id,
        )
        .is_err()
        {
            return Ok(None);
        }
        Ok(Some(PlanSource {
            source_assignment: source.clone(),
            source_start_revision: binding.base_revision.clone(),
            source_plan_id: plan.plan_id.clone(),
            source_plan_revision: plan.revision,
            source_plan_hash: plan.content_hash.clone(),
        }))
    }
    /// Captures bounded pages of existing project workspaces; each candidate requires actual View.
    /// Missing/unresolved sources are not offered and this never creates or probes a worktree.
    pub(super) async fn plan_sources(
        &self,
        run: &AssignmentRun,
        worker: &WorkerId,
    ) -> Result<Vec<PlanSource>, ServiceError> {
        let mut sources = vec![];
        let mut after = None;
        loop {
            let rows = self
                .store
                .list(
                    workspaces::WORKSPACE_KIND,
                    Some(&run.project_id),
                    after.as_ref(),
                    MAX_SESSION_PAGE as i64,
                )
                .await
                .map_err(database)?;
            let exhausted = rows.len() < MAX_SESSION_PAGE as usize;
            for (id, record) in rows {
                after = Some(id);
                let source = record.assignment.ok_or(ServiceError::Unavailable)?;
                if let Some(binding) = self.plan_source(run, Some(worker), &source).await? {
                    sources.push(binding)
                }
            }
            if exhausted {
                break;
            }
        }
        Ok(sources)
    }
    /// Resolves only facts seen by this exact original request, then rechecks current source View.
    pub(super) async fn bind_plan_sources(
        &self,
        run: &AssignmentRun,
        worker: &WorkerId,
        original: &[PlanSource],
        selections: Vec<PlanIntegrationSelection>,
    ) -> Result<Vec<PlanIntegration>, ServiceError> {
        let mut bound = vec![];
        for selection in selections {
            let source = original
                .iter()
                .find(|source| source.source_assignment == selection.source_assignment)
                .ok_or(ServiceError::Conflict)?;
            if self
                .plan_source(run, Some(worker), &selection.source_assignment)
                .await?
                .as_ref()
                != Some(source)
            {
                return Err(ServiceError::Conflict);
            }
            bound.push(source.bind(selection.task_id.clone())?);
        }
        Ok(bound)
    }
    /// Rechecks every originally exposed source before request bytes can leave the service.
    pub(super) async fn require_plan_source_snapshot(
        &self,
        run: &AssignmentRun,
        worker: &WorkerId,
        original: &[PlanSource],
    ) -> Result<(), ServiceError> {
        for source in original {
            if self
                .plan_source(run, Some(worker), &source.source_assignment)
                .await?
                .as_ref()
                != Some(source)
            {
                return Err(ServiceError::Conflict);
            }
        }
        Ok(())
    }
    /// Manual publication verifies bound source facts against actual currently visible records.
    pub(super) async fn require_plan_sources(
        &self,
        run: &AssignmentRun,
        plan: &PlanRevision,
    ) -> Result<(), ServiceError> {
        for selected in &plan.integration_order {
            let source = self
                .plan_source(run, None, &selected.source_assignment)
                .await?
                .ok_or(ServiceError::Unavailable)?;
            if source.bind(selected.task_id.clone())? != *selected {
                return Err(ServiceError::Conflict);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source() -> PlanSource {
        serde_json::from_value(serde_json::json!({"source_assignment":"source","source_start_revision":"base",
            "source_plan_id":"approved","source_plan_revision":"2","source_plan_hash":"exact-hash"})).unwrap()
    }
    #[test]
    fn binding_retains_all_original_source_facts_and_only_supplies_destination_task() {
        let original = source();
        let bound = original
            .bind(WorkItemId::new("destination-task").unwrap())
            .unwrap();
        assert_eq!(bound.source_assignment, original.source_assignment);
        assert_eq!(bound.source_start_revision, original.source_start_revision);
        assert_eq!(bound.source_plan_id, original.source_plan_id);
        assert_eq!(bound.source_plan_revision, original.source_plan_revision);
        assert_eq!(bound.source_plan_hash, original.source_plan_hash);
        assert_eq!(bound.task_id.as_str(), "destination-task");
    }
    #[test]
    fn request_snapshot_preserves_revision_and_rejects_injected_authority_fields() {
        let original = source();
        let mut changed = value(&original).unwrap();
        changed["source_plan_hash"] = serde_json::json!("new-hash");
        assert_ne!(
            serde_json::from_value::<PlanSource>(changed.clone()).unwrap(),
            original
        );
        changed["worker_id"] = serde_json::json!("invented-worker");
        assert!(serde_json::from_value::<PlanSource>(changed).is_err());
    }
}
