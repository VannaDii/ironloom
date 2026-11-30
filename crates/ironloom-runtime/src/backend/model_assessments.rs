//! Authorized inventory reads and metadata-only assessment. No model execution or capacity admission.
use super::*;
use crate::source_downloads::{OfficialSourceCatalogs, SourceCatalogs};
use ironloom_models::{engines::requirements, factory::*, sources::compatibility::model_fit};

impl FactoryBackend {
    /// Lists currently authorized inventory metadata, retaining unavailable and unverified records.
    pub async fn inventory(
        &self,
        session: AuthenticatedSession,
        query: ModelInventoryQuery,
    ) -> Result<ModelInventoryPage, ServiceError> {
        self.authenticated(&session).await?;
        self.require(
            &session.operator_id,
            self.resource(query.project_id.as_ref()).await?,
            Permission::View,
        )
        .await?;
        let records = self
            .store
            .list(
                "inventory",
                None,
                query.after.as_ref(),
                query.limit.get() as i64,
            )
            .await
            .map_err(database)?;
        let next_after = (records.len() == query.limit.get() as usize)
            .then(|| records.last().unwrap().0.clone());
        let mut models = Vec::new();
        for (id, record) in records {
            if record.project.is_some() || record.assignment.is_some() {
                return Err(ServiceError::Unavailable);
            }
            let item: ModelInventoryItem = read(record.body)?;
            if item.inventory_id != id {
                return Err(ServiceError::Unavailable);
            }
            if query
                .publisher
                .as_ref()
                .is_some_and(|value| value != &item.model.source.publisher)
                || query
                    .host
                    .as_ref()
                    .is_some_and(|value| value != &item.model.source.host)
                || query
                    .verification
                    .as_ref()
                    .is_some_and(|value| value != &item.verification)
            {
                continue;
            }
            match self
                .source_access(&session, query.project_id.as_ref(), &item.model.source.host)
                .await
            {
                Ok(_) => models.push(item),
                Err(ServiceError::Authentication(AuthenticationError::Forbidden)) => {}
                Err(error) => return Err(error),
            }
        }
        self.authenticated(&session).await?;
        self.require(
            &session.operator_id,
            self.resource(query.project_id.as_ref()).await?,
            Permission::View,
        )
        .await?;
        // Access is checked again after reading the page; no stale source credential grants are returned.
        for item in &models {
            self.source_access(&session, query.project_id.as_ref(), &item.model.source.host)
                .await?;
        }
        ModelInventoryPage::new(ModelInventoryPageData { models, next_after })
            .map_err(ServiceError::Validation)
    }

    /// Assesses exact authorized metadata using configured candidates only, without loading or probing.
    pub async fn assess_model(
        &self,
        session: AuthenticatedSession,
        query: ModelAssessmentQuery,
    ) -> Result<Vec<EngineAssessment>, ServiceError> {
        self.assess_model_with(session, query, &OfficialSourceCatalogs)
            .await
    }
    pub(crate) async fn assess_model_with(
        &self,
        session: AuthenticatedSession,
        query: ModelAssessmentQuery,
        catalogs: &dyn SourceCatalogs,
    ) -> Result<Vec<EngineAssessment>, ServiceError> {
        let configuration = self
            .configuration(session.clone(), query.project_id.clone())
            .await?;
        let (model, original_inventory, binding) = if let Some(id) = &query.inventory_id {
            let record = self
                .store
                .get("inventory", id)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?;
            if record.project.is_some() || record.assignment.is_some() {
                return Err(ServiceError::Unavailable);
            }
            let item: ModelInventoryItem = read(record.body)?;
            if &item.inventory_id != id {
                return Err(ServiceError::Unavailable);
            }
            let access = self
                .source_access(&session, query.project_id.as_ref(), &item.model.source.host)
                .await?;
            (item.model.clone(), Some(item), access.binding)
        } else {
            let host = query.host.as_ref().ok_or_else(forbidden)?;
            let repository = query.repository_id.as_ref().ok_or_else(forbidden)?;
            let revision = query.revision.as_ref().ok_or_else(forbidden)?;
            let access = self
                .source_access(&session, query.project_id.as_ref(), host)
                .await?;
            let binding = access.binding.clone();
            let card = catalogs
                .catalog(access)
                .map_err(|_| ServiceError::Unavailable)?
                .card(repository.clone(), revision.clone())
                .await
                .map_err(|_| ServiceError::Unavailable)?;
            if &card.source.host != host
                || &card.source.revision != revision
                || &card.repository_id != repository
            {
                return Err(ServiceError::Conflict);
            }
            (card, None, binding)
        };
        match model.source.access {
            SourceAccess::Accessible => {}
            SourceAccess::TermsRequired | SourceAccess::AwaitingApproval => {
                return Err(ServiceError::ApprovalRequired);
            }
            _ => return Err(forbidden()),
        }
        let mut assessments = Vec::new();
        for profile in &configuration.models {
            if query
                .profile_id
                .as_ref()
                .is_some_and(|id| id != &profile.profile_id)
            {
                continue;
            }
            let Some(engine) = &profile.engine else {
                continue;
            };
            if query.engine.as_ref().is_some_and(|id| id != engine) {
                continue;
            }
            let mut options = profile
                .local_binding
                .as_ref()
                .map(|value| (*value.options).clone())
                .unwrap_or(EngineLoadOptionsData {
                    draft: None,
                    cache: None,
                    memory_allowance_bytes: None,
                    context_tokens: query.context_tokens,
                    concurrency: query.concurrency,
                    accelerators: Vec::new(),
                });
            options.context_tokens = query.context_tokens;
            options.concurrency = query.concurrency;
            let options = EngineLoadOptions::new(options).map_err(ServiceError::Validation)?;
            let mut files = Vec::new();
            if let (Some(item), Some(local)) = (&original_inventory, &profile.local_binding)
                && local.inventory_id == item.inventory_id
                && item.verification == ModelVerification::Verified
                && item.storage_available
                && item.transfer_complete
            {
                let selection = self
                    .model_files_selection(
                        &session,
                        &ModelFilesQuery::new(ModelFilesQueryData {
                            project_id: query.project_id.clone(),
                            inventory_id: Some(item.inventory_id.clone()),
                            host: None,
                            repository_id: None,
                            revision: None,
                            after: None,
                            limit: Counter::new(1),
                        })
                        .map_err(ServiceError::Validation)?,
                    )
                    .await?;
                if let crate::model_files::ModelFilesOrigin::Inventory(available) = selection.origin
                {
                    for path in &local.weights {
                        files.push(
                            available
                                .iter()
                                .find(|file| &file.path == path)
                                .cloned()
                                .ok_or(ServiceError::Conflict)?,
                        );
                    }
                }
            }
            let devices = self
                .local_resources
                .as_ref()
                .map(|resources| {
                    resources.assessment_devices(profile, &configuration.device_preferences)
                })
                .unwrap_or_default();
            let requirements = if let Some(capabilities) = self
                .local_resources
                .as_ref()
                .and_then(|resources| resources.assessment_capabilities(engine))
            {
                requirements::assessment(&options, capabilities, &model, &files, devices.len())
                    .map_err(|_| ServiceError::Unavailable)?
            } else {
                EngineRequirements::new(EngineRequirementsData {
                    compatibility: Compatibility::Unknown,
                    reason:
                        "Selected engine has no bound driver metadata; no load or probe performed"
                            .into(),
                    target_weight_bytes: None,
                    draft_weight_bytes: None,
                    cache_bytes: None,
                    runtime_overhead_bytes: None,
                    accelerator_bytes: None,
                })
                .map_err(ServiceError::Validation)?
            };
            let fit = model_fit(&requirements, None, BackendQualification::Unqualified)
                .map_err(ServiceError::Validation)?;
            assessments.push(
                EngineAssessment::new(EngineAssessmentData {
                    engine: engine.clone(),
                    devices,
                    requirements,
                    fit,
                })
                .map_err(ServiceError::Validation)?,
            );
        }
        let current = self
            .source_access(&session, query.project_id.as_ref(), &model.source.host)
            .await?;
        if current.binding != binding
            || self
                .configuration(session.clone(), query.project_id.clone())
                .await?
                != configuration
        {
            return Err(ServiceError::Conflict);
        }
        if let Some(original) = original_inventory {
            let record = self
                .store
                .get("inventory", &original.inventory_id)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?;
            let current: ModelInventoryItem = read(record.body)?;
            if current != original {
                return Err(ServiceError::Conflict);
            }
        }
        Ok(assessments)
    }
}
