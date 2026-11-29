//! Material validation policy remains bound to its original service-issued epoch.
use super::*;
use ironloom_process_graph::factory::PlanRevision;

impl FactoryBackend {
    /// Replaces model-supplied policy claims with the current locked project policy and epoch.
    pub(super) async fn bind_plan_validation(
        &self,
        batch: &mut Batch,
        plan: &PlanRevision,
    ) -> Result<PlanRevision, ServiceError> {
        let current = self.project_validation(batch, &plan.project_id).await?;
        let mut draft = (**plan).clone();
        draft.validation = current
            .as_ref()
            .and_then(|state| state.changes.validation.clone());
        draft.validation_revision = current.and_then(|state| state.validation_revision);
        let bound = PlanRevision::new(draft).map_err(ServiceError::Validation)?;
        let mut draft = (*bound).clone();
        draft.content_hash =
            ironloom_process_graph::plan::content_hash(&bound).map_err(ServiceError::Validation)?;
        PlanRevision::new(draft).map_err(ServiceError::Validation)
    }

    /// Rejects historical approval after any material policy change, including a later reversal.
    pub(super) async fn require_current_plan_validation(
        &self,
        batch: &mut Batch,
        plan: &PlanRevision,
    ) -> Result<(), ServiceError> {
        let current = self.project_validation(batch, &plan.project_id).await?;
        if plan.validation.is_none()
            || plan.validation_revision.is_none()
            || plan.validation.as_ref()
                != current
                    .as_ref()
                    .and_then(|state| state.changes.validation.as_ref())
            || plan.validation_revision != current.and_then(|state| state.validation_revision)
        {
            return Err(ServiceError::ApprovalRequired);
        }
        Ok(())
    }

    async fn project_validation(
        &self,
        batch: &mut Batch,
        project: &ProjectId,
    ) -> Result<Option<StoredConfiguration>, ServiceError> {
        batch
            .get(CONFIGURATION_KIND, &configuration_key(Some(project))?)
            .await
            .map_err(database)?
            .map(|record| configuration_record(record, Some(project)))
            .transpose()
    }
}
