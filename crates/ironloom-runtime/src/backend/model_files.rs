//! Service-owned source selection and verified installation file authority.
use super::*;
use crate::model_files::{ModelFilesOrigin, ModelFilesSelection};
use ironloom_models::{
    factory::{ModelFileMetadata, ModelSource, SourceAccess},
    sources::hubs::HubHttp,
};
use sha2::{Digest, Sha256};

/// Current verified installation manifest, committed atomically with its inventory by the writer.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InventoryFiles {
    /// Exact shared installation identity.
    pub(super) inventory_id: ActorId,
    /// Immutable source provenance of the installed bytes.
    pub(super) source: ModelSource,
    /// Owning writer manifest identity, also persisted on inventory.
    pub(super) manifest_hash: ActorId,
    /// Individually verified paths relative to this installation artifact root.
    pub(super) files: Vec<ModelFileMetadata>,
}
impl FactoryBackend {
    /// Returns only current authorized pinned file metadata; it never downloads or loads a model.
    pub async fn model_files(
        &self,
        session: AuthenticatedSession,
        query: ModelFilesQuery,
    ) -> Result<ModelFilesPage, ServiceError> {
        crate::model_files::model_files(self, session, query).await
    }
    /// Resolves pinned provenance and current source authority; unverified installations never supply files.
    pub(crate) async fn model_files_selection(
        &self,
        session: &AuthenticatedSession,
        query: &ModelFilesQuery,
    ) -> Result<ModelFilesSelection, ServiceError> {
        self.authenticated(session).await?;
        self.require(
            &session.operator_id,
            self.resource(query.project_id.as_ref()).await?,
            Permission::View,
        )
        .await?;
        if let Some(inventory_id) = &query.inventory_id {
            let record = self
                .store
                .get("inventory", inventory_id)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?;
            // Installations are shared model-root state; project-specific access is always rechecked
            // against the selected source account rather than copied into a filesystem permission.
            if record.project.is_some() || record.assignment.is_some() {
                return Err(ServiceError::Unavailable);
            }
            let inventory: ModelInventoryItem = read(record.body)?;
            if inventory.inventory_id != *inventory_id {
                return Err(ServiceError::Unavailable);
            }
            if inventory.model.source.access != SourceAccess::Accessible {
                return Err(forbidden());
            }
            if inventory.verification != ModelVerification::Verified
                || !inventory.transfer_complete
                || !inventory.storage_available
            {
                return Err(ServiceError::Unavailable);
            }
            let access = self
                .source_access(
                    session,
                    query.project_id.as_ref(),
                    &inventory.model.source.host,
                )
                .await?;
            let manifest = self
                .store
                .get("inventory_files", inventory_id)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            if manifest.project.is_some() || manifest.assignment.is_some() {
                return Err(ServiceError::Unavailable);
            }
            let manifest: InventoryFiles =
                serde_json::from_value(manifest.body).map_err(|_| ServiceError::Unavailable)?;
            if manifest.inventory_id != *inventory_id
                || manifest.source != inventory.model.source
                || Some(&manifest.manifest_hash) != inventory.verified_manifest_hash.as_ref()
                || manifest.files.is_empty()
            {
                return Err(ServiceError::Unavailable);
            }
            let binding = actor(&hex::encode(Sha256::digest(
                serde_json::to_vec(&(&access.binding, &inventory, &manifest.manifest_hash))
                    .map_err(|_| ServiceError::Unavailable)?,
            )))?;
            return Ok(ModelFilesSelection {
                source: manifest.source,
                repository_id: inventory.model.repository_id.clone(),
                inventory_id: Some(inventory_id.clone()),
                binding,
                origin: ModelFilesOrigin::Inventory(manifest.files),
            });
        }
        let host = query.host.as_ref().ok_or_else(forbidden)?;
        let repository = query.repository_id.as_ref().ok_or_else(forbidden)?;
        let revision = query.revision.as_ref().ok_or_else(forbidden)?;
        let access = self
            .source_access(session, query.project_id.as_ref(), host)
            .await?;
        let source = HubHttp::official(access.hub, access.credentials.clone())
            .map_err(|_| ServiceError::Unavailable)?
            .metadata_at(repository.clone(), revision.clone())
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        if &source.host != host || &source.revision != revision {
            return Err(ServiceError::Conflict);
        }
        match source.access {
            SourceAccess::Accessible => {}
            SourceAccess::TermsRequired | SourceAccess::AwaitingApproval => {
                return Err(ServiceError::ApprovalRequired);
            }
            SourceAccess::AuthenticationRequired | SourceAccess::Denied => return Err(forbidden()),
        }
        Ok(ModelFilesSelection {
            source,
            repository_id: repository.clone(),
            inventory_id: None,
            binding: access.binding,
            origin: ModelFilesOrigin::Source {
                hub: access.hub,
                credentials: access.credentials,
            },
        })
    }
}
