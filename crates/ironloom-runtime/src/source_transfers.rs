//! Trusted fresh-transfer binding to the existing durable observer and owned file writer.
use crate::{
    backend::FactoryBackend,
    downloads::{DownloadAttempt, DownloadRuntime},
};
use ironloom_core::validation::ValidationErrors;
use ironloom_models::{
    factory::{DownloadProgress, ModelCard},
    providers::AdapterError,
    sources::downloads::{DownloadExecutor, DownloadLimits, FileCatalog, FileDownloads},
};
use ironloom_service::factory::{AuthenticatedSession, ServiceError};
use ironloom_storage::postgres::Store;
use std::{path::PathBuf, sync::Arc};

/// One original session and immutable attempt, using the same adapter for start and cancellation.
/// No transfer or admission occurs during construction; no restart generation is synthesized.
pub struct SourceTransfer {
    backend: Arc<FactoryBackend>,
    session: AuthenticatedSession,
    attempt: DownloadAttempt,
    files: FileDownloads,
}
impl SourceTransfer {
    /// Captures a trusted existing canonical model root and infrastructure limits. The root must
    /// match the immutable attempt before any admission; this never creates directories or state.
    pub fn new(
        store: Store,
        backend: Arc<FactoryBackend>,
        session: AuthenticatedSession,
        attempt: DownloadAttempt,
        model_root: PathBuf,
        catalog: Arc<dyn FileCatalog>,
        limits: DownloadLimits,
    ) -> Result<Self, AdapterError> {
        let root = std::fs::canonicalize(model_root).map_err(|_| AdapterError::Unavailable)?;
        let observer = Arc::new(DownloadRuntime::new(
            store,
            backend.clone(),
            session.clone(),
            attempt.clone(),
            root.clone(),
        )?);
        let files = FileDownloads::new(root, catalog, observer, limits)?;
        Ok(Self {
            backend,
            session,
            attempt,
            files,
        })
    }

    /// Admits only a fresh attempt and starts the existing owned writer. Caller loss does not
    /// cancel that writer; repeated admission conflicts rather than replacing its generation.
    pub async fn start_fresh(&self, model: ModelCard) -> Result<DownloadProgress, ServiceError> {
        let state = self
            .backend
            .admit_download(&self.session, self.attempt.clone(), model)
            .await?;
        self.files
            .transfer(state.progress.clone())
            .await
            .map_err(adapter)
    }

    /// Persists cancellation through this attempt's observer and waits for the same owned writer.
    /// A nonterminated result means quiescence remains uncertain, never permission to replace it.
    pub async fn cancel(&self) -> Result<DownloadProgress, ServiceError> {
        self.files
            .cancel(self.attempt.download_id.clone())
            .await
            .map_err(adapter)
    }
}
fn adapter(error: AdapterError) -> ServiceError {
    match error {
        AdapterError::Unavailable => ServiceError::Unavailable,
        AdapterError::Interrupted => ServiceError::Conflict,
        AdapterError::Unsupported => {
            ServiceError::Validation(ValidationErrors::field("source_transfer", "unsupported"))
        }
    }
}
