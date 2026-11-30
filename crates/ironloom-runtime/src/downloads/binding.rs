//! Existing model-source observer callbacks delegated to the original admitted service writer.
use super::*;
use crate::backend::FactoryBackend;
use ironloom_core::BoxFuture;
use ironloom_models::{
    factory::{FileChecksumProvenance, ModelFileMetadata, ModelFileMetadataData},
    providers::AdapterError,
    sources::downloads::{DownloadObserver, DownloadWait, VerifiedFile},
};
use ironloom_service::factory::{AuthenticatedSession, ServiceError};
use ironloom_storage::postgres::{DatabaseError, Store, downloads::DownloadTransaction};
use std::{path::Path, sync::Arc};

/// Service callback set for one original admitted download writer; construction starts no transfer.
pub struct DownloadRuntime {
    store: Store,
    backend: Arc<FactoryBackend>,
    session: AuthenticatedSession,
    attempt: DownloadAttempt,
}
impl DownloadRuntime {
    /// Captures the original immutable attempt and existing human session. Every operation compares
    /// that attempt to current durable state and rechecks live session, grants and source binding.
    /// The separate root is the trusted existing canonical root used by the actual file adapter;
    /// this constructor performs no filesystem probe or creation and rejects another root.
    pub fn new(
        store: Store,
        backend: Arc<FactoryBackend>,
        session: AuthenticatedSession,
        attempt: DownloadAttempt,
        model_root: PathBuf,
    ) -> Result<Self, AdapterError> {
        if !model_root.is_absolute() || model_root != attempt.model_root {
            return Err(AdapterError::Unsupported);
        }
        Ok(Self {
            store,
            backend,
            session,
            attempt,
        })
    }
    async fn transaction(&self) -> Result<(DownloadTransaction, u64, DownloadState), AdapterError> {
        let mut tx = self
            .store
            .download_state(&self.session.operator_id, &self.attempt.download_id)
            .await
            .map_err(database)?;
        self.backend
            .validate_download(&mut tx, &self.session, &self.attempt)
            .await
            .map_err(service)?;
        let record = tx
            .get(DOWNLOAD_KIND, &self.attempt.download_id)
            .await
            .map_err(database)?
            .ok_or(AdapterError::Interrupted)?;
        if record.project != self.attempt.project || record.assignment.is_some() {
            return Err(AdapterError::Interrupted);
        }
        let state: DownloadState =
            serde_json::from_value(record.body).map_err(|_| AdapterError::Unavailable)?;
        transitions::fence(&state, &self.attempt)?;
        Ok((tx, record.revision, state))
    }
    async fn save(
        &self,
        mut tx: DownloadTransaction,
        revision: u64,
        previous: &DownloadState,
        next: DownloadState,
    ) -> Result<(), AdapterError> {
        if previous != &next {
            let revision = tx
                .put(
                    DOWNLOAD_KIND,
                    &self.attempt.download_id,
                    self.attempt.project.as_ref(),
                    Some(revision),
                    &serde_json::to_value(next).map_err(|_| AdapterError::Unavailable)?,
                )
                .await
                .map_err(database)?;
            tx.notify(revision).await.map_err(database)?;
            tx.append_changes(&[ironloom_storage::postgres::changes::ChangeInput {
                scope: ironloom_storage::postgres::changes::ChangeScope::Download(
                    self.attempt.download_id.clone(),
                ),
                change: ironloom_storage::postgres::changes::Change::StateChanged {},
            }])
            .await
            .map_err(database)?;
            self.backend
                .validate_download(&mut tx, &self.session, &self.attempt)
                .await
                .map_err(service)?;
        }
        tx.commit().await.map_err(database)
    }
    fn id(&self, id: &ActorId) -> Result<(), AdapterError> {
        if id != &self.attempt.download_id {
            return Err(AdapterError::Interrupted);
        }
        Ok(())
    }
    fn source(&self, source: &ModelSource, state: &DownloadState) -> Result<(), AdapterError> {
        if source != &self.attempt.source && source != &state.progress.source {
            return Err(AdapterError::Interrupted);
        }
        Ok(())
    }
}
impl DownloadObserver for DownloadRuntime {
    fn wait(
        &self,
        id: ActorId,
        until: DownloadWait,
    ) -> BoxFuture<'_, Result<DownloadProgress, AdapterError>> {
        Box::pin(async move {
            self.id(&id)?;
            let mut control = self
                .backend
                .download_control(&self.session, &self.attempt)
                .await
                .map_err(service)?;
            loop {
                // A new actual invalidation supersedes an older read-only authority snapshot.
                // Keep the known session deadline and invalidations polled even while that read
                // is blocked on a remote authority or owning database lock.
                let progress = tokio::select! {
                    biased;
                    result = control.next() => { result.map_err(service)?; continue; },
                    result = self.load(id.clone()) => result?,
                };
                if until.matches(&progress) {
                    return Ok(progress);
                }
                control.next().await.map_err(service)?;
            }
        })
    }
    fn load(&self, id: ActorId) -> BoxFuture<'_, Result<DownloadProgress, AdapterError>> {
        Box::pin(async move {
            self.id(&id)?;
            let (tx, _, state) = self.transaction().await?;
            tx.commit().await.map_err(database)?;
            Ok(state.progress.clone())
        })
    }
    fn progress(&self, value: DownloadProgress) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            self.id(&value.download_id)?;
            let (tx, revision, state) = self.transaction().await?;
            let next = transitions::progress(&state, value)?;
            self.save(tx, revision, &state, next).await
        })
    }
    fn reset(&self, id: ActorId) -> BoxFuture<'_, Result<DownloadProgress, AdapterError>> {
        Box::pin(async move {
            self.id(&id)?;
            let (tx, revision, state) = self.transaction().await?;
            let next = transitions::reset(&state)?;
            let progress = next.progress.clone();
            self.save(tx, revision, &state, next).await?;
            Ok(progress)
        })
    }
    fn file_checkpoint<'a>(
        &'a self,
        source: &'a ModelSource,
        path: &'a Path,
    ) -> BoxFuture<'a, Result<Option<VerifiedFile>, AdapterError>> {
        Box::pin(async move {
            let (tx, _, state) = self.transaction().await?;
            self.source(source, &state)?;
            let path = path.to_str().ok_or(AdapterError::Unsupported)?;
            let prefix = format!("{}/", installation_key(&self.attempt.source));
            validate_model_file_path("path", path).map_err(|_| AdapterError::Unsupported)?;
            if !path.starts_with(&prefix) || path.len() == prefix.len() {
                return Err(AdapterError::Interrupted);
            }
            let checkpoint = state.checkpoints.get(path).map(|file| VerifiedFile {
                path: file.path.clone().into(),
                bytes: file.bytes.get(),
                sha256: file.sha256.as_str().to_owned(),
                publisher_checksum: file.publisher_checksum,
            });
            tx.commit().await.map_err(database)?;
            Ok(checkpoint)
        })
    }
    fn checkpoint_file(
        &self,
        source: ModelSource,
        file: VerifiedFile,
    ) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            let (tx, revision, state) = self.transaction().await?;
            let file = transitions::file(&self.attempt, file)?;
            let next = transitions::checkpoint(&state, &source, file)?;
            self.save(tx, revision, &state, next).await
        })
    }
    fn verified(
        &self,
        source: ModelSource,
        files: Vec<VerifiedFile>,
    ) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            let (mut tx, revision, state) = self.transaction().await?;
            let next = transitions::verify(&state, source.clone(), files)?;
            if state.verified_manifest.is_none() {
                let prefix = format!("{}/", installation_key(&self.attempt.source));
                let files = next
                    .checkpoints
                    .values()
                    .map(|file| {
                        ModelFileMetadata::new(ModelFileMetadataData {
                            path: file
                                .path
                                .strip_prefix(&prefix)
                                .ok_or(AdapterError::Interrupted)?
                                .to_owned(),
                            bytes: Some(file.bytes),
                            sha256: Some(file.sha256.clone()),
                            checksum_provenance: if file.publisher_checksum {
                                FileChecksumProvenance::PublisherVerified
                            } else {
                                FileChecksumProvenance::Computed
                            },
                        })
                        .map_err(|_| AdapterError::Unavailable)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                self.backend
                    .publish_download_inventory(
                        &mut tx,
                        &self.attempt,
                        &source,
                        next.verified_manifest
                            .as_ref()
                            .ok_or(AdapterError::Interrupted)?,
                        files,
                    )
                    .await
                    .map_err(service)?;
            }
            self.save(tx, revision, &state, next).await
        })
    }
}
fn database(error: DatabaseError) -> AdapterError {
    match error {
        DatabaseError::NotFound | DatabaseError::Conflict => AdapterError::Interrupted,
        DatabaseError::Unavailable | DatabaseError::Corrupt => AdapterError::Unavailable,
    }
}
fn service(error: ServiceError) -> AdapterError {
    match error {
        ServiceError::Unavailable => AdapterError::Unavailable,
        _ => AdapterError::Interrupted,
    }
}
