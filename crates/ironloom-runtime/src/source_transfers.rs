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

    /// Returns committed pending progress once the original adapter has registered its owned
    /// writer. The completion handle observes that same writer and never cancels it on drop.
    pub(crate) async fn start_fresh_owned(
        self: &Arc<Self>,
        model: ModelCard,
    ) -> Result<
        (
            DownloadProgress,
            tokio::task::JoinHandle<Result<DownloadProgress, ServiceError>>,
        ),
        ServiceError,
    > {
        let state = self
            .backend
            .admit_download(&self.session, self.attempt.clone(), model)
            .await?;
        let progress = state.progress.clone();
        let initial = progress.clone();
        let owner = self.clone();
        let (started, registered) = tokio::sync::oneshot::channel();
        let completion = tokio::spawn(async move {
            let transfer = owner.files.transfer(initial);
            tokio::pin!(transfer);
            let mut started = Some(started);
            // FileDownloads registers and owns its writer on the first poll, before awaiting
            // completion. Cancellation must see that registration before Start exposes the ID.
            std::future::poll_fn(|cx| {
                let result = transfer.as_mut().poll(cx);
                if let Some(started) = started.take() {
                    let _ = started.send(());
                }
                result
            })
            .await
            .map_err(adapter)
        });
        registered.await.map_err(|_| ServiceError::Unavailable)?;
        Ok((progress, completion))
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
