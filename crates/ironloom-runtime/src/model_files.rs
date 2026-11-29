//! Authorized model file metadata transport and selector-bound continuation handling.
use crate::backend::FactoryBackend;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ironloom_core::{ActorId, validation::ValidationErrors};
use ironloom_models::{
    factory::{ModelFileMetadata, ModelSource},
    sources::hubs::{Hub, HubHttp, SourceCredentials},
};
use ironloom_service::factory::{
    AuthenticatedSession, MAX_CURSOR_LENGTH, ModelFilesPage, ModelFilesPageData, ModelFilesQuery,
    ServiceError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Service-owned authorized selector and its current account/configuration namespace.
pub(crate) struct ModelFilesSelection {
    /// Exact pinned provenance without private transfer URLs.
    pub(crate) source: ModelSource,
    /// Explicit repository identity selected by the operator.
    pub(crate) repository_id: ActorId,
    /// Verified inventory identity, absent for remote source metadata.
    pub(crate) inventory_id: Option<ActorId>,
    /// Current operator/project/source-account/credential revision binding.
    pub(crate) binding: ActorId,
    /// Authoritative local manifest or the explicitly selected source adapter.
    pub(crate) origin: ModelFilesOrigin,
}
/// Distinguishes verified inventory paths from unverified source metadata.
pub(crate) enum ModelFilesOrigin {
    /// Allowed verified and extracted inventory files supplied by the domain owner.
    Inventory(Vec<ModelFileMetadata>),
    /// Metadata transport with live service-owned credential authorization.
    Source {
        /// Explicitly selected official host.
        hub: Hub,
        /// Current grants, rechecked for every HTTP request.
        credentials: Arc<dyn SourceCredentials>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    binding: String,
    offset: usize,
}

/// Resolves metadata through owning authority and rechecks scope after source I/O.
pub(crate) async fn model_files(
    backend: &FactoryBackend,
    session: AuthenticatedSession,
    query: ModelFilesQuery,
) -> Result<ModelFilesPage, ServiceError> {
    let selected = backend.model_files_selection(&session, &query).await?;
    let identity = selection_identity(&selected)?;
    let files = match &selected.origin {
        ModelFilesOrigin::Inventory(files) => files.clone(),
        ModelFilesOrigin::Source { hub, credentials } => {
            HubHttp::official(*hub, Arc::clone(credentials))
                .map_err(|_| ServiceError::Unavailable)?
                .file_metadata(&selected.source)
                .await
                .map_err(|_| ServiceError::Unavailable)?
        }
    };
    let current = backend.model_files_selection(&session, &query).await?;
    if selection_identity(&current)? != identity {
        return Err(ServiceError::Conflict);
    }
    page(selected, &query, files)
}

fn selection_identity(selected: &ModelFilesSelection) -> Result<String, ServiceError> {
    let inventory_files = match &selected.origin {
        ModelFilesOrigin::Inventory(files) => Some(files),
        ModelFilesOrigin::Source { .. } => None,
    };
    let bytes = serde_json::to_vec(&(
        &selected.binding,
        &selected.source,
        &selected.repository_id,
        &selected.inventory_id,
        inventory_files,
    ))
    .map_err(|_| ServiceError::Unavailable)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn page(
    selected: ModelFilesSelection,
    query: &ModelFilesQuery,
    mut files: Vec<ModelFileMetadata>,
) -> Result<ModelFilesPage, ServiceError> {
    files.sort_by(|left, right| left.path.cmp(&right.path));
    if files.windows(2).any(|pair| pair[0].path == pair[1].path) {
        return Err(ServiceError::Unavailable);
    }
    // Include the file-list digest so a changed remote listing cannot silently skip entries.
    let bytes = serde_json::to_vec(&(
        selection_identity(&selected)?,
        &query.project_id,
        &query.host,
        &query.repository_id,
        &query.revision,
        &query.inventory_id,
        query.limit,
        &files,
    ))
    .map_err(|_| ServiceError::Unavailable)?;
    let binding = hex::encode(Sha256::digest(bytes));
    let offset = match &query.after {
        None => 0,
        Some(after) => {
            if after.as_str().len() > MAX_CURSOR_LENGTH {
                return Err(invalid_cursor());
            }
            let cursor: Cursor = URL_SAFE_NO_PAD
                .decode(after.as_str())
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .ok_or_else(invalid_cursor)?;
            if cursor.binding != binding || cursor.offset == 0 || cursor.offset >= files.len() {
                return Err(invalid_cursor());
            }
            cursor.offset
        }
    };
    let limit = usize::try_from(query.limit.get()).map_err(|_| ServiceError::Unavailable)?;
    let end = offset.saturating_add(limit).min(files.len());
    let next_after = if end < files.len() {
        let bytes = serde_json::to_vec(&Cursor {
            binding,
            offset: end,
        })
        .map_err(|_| ServiceError::Unavailable)?;
        Some(ActorId::new(URL_SAFE_NO_PAD.encode(bytes)).map_err(|_| ServiceError::Unavailable)?)
    } else {
        None
    };
    ModelFilesPage::new(ModelFilesPageData {
        source: selected.source,
        repository_id: selected.repository_id,
        inventory_id: selected.inventory_id,
        files: files[offset..end].to_vec(),
        next_after,
    })
    .map_err(ServiceError::Validation)
}
fn invalid_cursor() -> ServiceError {
    ServiceError::Validation(ValidationErrors::field(
        "after",
        "selector_changed_or_invalid",
    ))
}

#[cfg(test)]
mod tests;
