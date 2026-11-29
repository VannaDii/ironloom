//! Original-command download composition around the existing admitted transfer owner.
use crate::{
    backend::{FactoryBackend, SourceAccessBinding},
    downloads::{DownloadAttempt, DownloadAttemptData},
    source_transfers::SourceTransfer,
};
use ironloom_core::{ActorId, BoxFuture, OperatorId};
use ironloom_models::{
    factory::{DownloadProgress, ModelCard, ModelCardData, ModelSource, SourcePage, SourceQuery},
    providers::AdapterError,
    sources::{
        downloads::{DownloadLimits, FileCatalog},
        hubs::HubHttp,
    },
};
use ironloom_service::factory::{
    AuthenticatedSession, DownloadCommand, DownloadOperation, ServiceError,
};
use ironloom_storage::postgres::{Operation, Store};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadReceipt {
    download_id: ActorId,
}

/// Trusted source adapter for pinned metadata and the existing file catalog protocol.
pub trait SourceCatalog: FileCatalog {
    /// Browses the exact selected source with account-bound continuation; no inference is used.
    fn search(&self, query: SourceQuery) -> BoxFuture<'_, Result<SourcePage, AdapterError>>;
    /// Reads an exact pinned card for metadata assessment. Unsupported adapters fail closed.
    fn card(
        &self,
        _repository: ActorId,
        _revision: ActorId,
    ) -> BoxFuture<'_, Result<ModelCard, AdapterError>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
    /// Resolves only the explicitly selected repository/revision; no latest revision substitution.
    fn metadata(
        &self,
        repository: ActorId,
        revision: ActorId,
    ) -> BoxFuture<'_, Result<ModelSource, AdapterError>>;
}
impl SourceCatalog for HubHttp {
    fn card(
        &self,
        repository: ActorId,
        revision: ActorId,
    ) -> BoxFuture<'_, Result<ModelCard, AdapterError>> {
        Box::pin(self.card_at(repository, revision))
    }
    fn search(&self, query: SourceQuery) -> BoxFuture<'_, Result<SourcePage, AdapterError>> {
        Box::pin(HubHttp::search(self, query))
    }
    fn metadata(
        &self,
        repository: ActorId,
        revision: ActorId,
    ) -> BoxFuture<'_, Result<ModelSource, AdapterError>> {
        Box::pin(self.metadata_at(repository, revision))
    }
}

/// Infrastructure-selected metadata/file adapter constructor, using current captured source access.
pub trait SourceCatalogs: Send + Sync {
    /// Creates an inert adapter. The service rechecks the captured binding before admission.
    fn catalog(&self, access: SourceAccessBinding) -> Result<Arc<dyn SourceCatalog>, AdapterError>;
}
/// Existing official hub transports; no alternate authenticated host or anonymous fallback.
pub struct OfficialSourceCatalogs;
impl SourceCatalogs for OfficialSourceCatalogs {
    fn catalog(&self, access: SourceAccessBinding) -> Result<Arc<dyn SourceCatalog>, AdapterError> {
        Ok(Arc::new(HubHttp::official(access.hub, access.credentials)?))
    }
}

/// Physical transfer handles for one service's trusted model root. Durable admission remains in
/// FactoryBackend; this map only retains the original adapter for bounded cancellation.
pub struct SourceDownloads {
    store: Store,
    backend: Arc<FactoryBackend>,
    root: PathBuf,
    limits: DownloadLimits,
    catalogs: Arc<dyn SourceCatalogs>,
    handles: Mutex<BTreeMap<ActorId, Arc<SourceTransfer>>>,
}
impl SourceDownloads {
    /// Shares only the trusted catalog constructor with metadata routes, never transfer authority.
    pub(crate) fn catalogs(&self) -> Arc<dyn SourceCatalogs> {
        self.catalogs.clone()
    }
    /// Validates an existing trusted root and binds explicit ceilings/adapters without source I/O.
    pub fn new(
        store: Store,
        backend: Arc<FactoryBackend>,
        root: PathBuf,
        limits: DownloadLimits,
        catalogs: Arc<dyn SourceCatalogs>,
    ) -> Result<Self, ServiceError> {
        let root = std::fs::canonicalize(root).map_err(|_| ServiceError::Unavailable)?;
        if !root.is_dir() || limits.per_file_bytes == 0 || limits.transfer_bytes == 0 {
            return Err(ServiceError::Unavailable);
        }
        Ok(Self {
            store,
            backend,
            root,
            limits,
            catalogs,
            handles: Mutex::new(BTreeMap::new()),
        })
    }

    /// Journals the exact actor/command before starting its owned operation. Identical replay
    /// reads present authorized progress; it never launches or replaces a writer.
    pub async fn download(
        self: &Arc<Self>,
        session: AuthenticatedSession,
        command: DownloadCommand,
    ) -> Result<DownloadProgress, ServiceError> {
        self.backend
            .authorize_download_command(&session, &command)
            .await?;
        let id = match &command.download_id {
            Some(id) => id.clone(),
            None => download_id(&session.operator_id, &command)?,
        };
        if command.operation != DownloadOperation::Start {
            self.backend
                .download_command_status(&session, &command, &id)
                .await?;
        }
        if command.operation == DownloadOperation::Resume {
            // An existing uncertain writer needs owner reconciliation, not another transfer call.
            return Err(ServiceError::Unavailable);
        }
        let operation = self
            .store
            .begin(
                &session.operator_id,
                &command.command_id,
                &serde_json::to_value(&command).map_err(|_| ServiceError::Unavailable)?,
                &id,
            )
            .await
            .map_err(database)?;
        match operation {
            Operation::Replay(receipt) => {
                let recorded: DownloadReceipt =
                    serde_json::from_value(receipt).map_err(|_| ServiceError::Unavailable)?;
                if recorded.download_id != id {
                    return Err(ServiceError::Conflict);
                }
                return self
                    .backend
                    .download_command_status(&session, &command, &id)
                    .await;
            }
            Operation::Write(mut batch) => {
                if !batch
                    .session_active(&session.session_id)
                    .await
                    .map_err(database)?
                {
                    return Err(ServiceError::Authentication(
                        ironloom_service::factory::AuthenticationError::Unauthenticated,
                    ));
                }
                self.backend
                    .authorize_download_command(&session, &command)
                    .await?;
                batch.audit(command.project_id.as_ref(), "model.download_requested",
                    &serde_json::json!({"download":id,"operation":command.operation,"host":command.host}))
                    .await.map_err(database)?;
                batch
                    .commit(
                        &serde_json::to_value(DownloadReceipt {
                            download_id: id.clone(),
                        })
                        .map_err(|_| ServiceError::Unavailable)?,
                    )
                    .await
                    .map_err(database)?;
            }
        }
        let owner = self.clone();
        tokio::spawn(async move {
            match command.operation {
                DownloadOperation::Start => owner.start(&session, &command, id).await,
                DownloadOperation::Cancel => {
                    let current = owner
                        .backend
                        .download_command_status(&session, &command, &id)
                        .await?;
                    if current.terminated {
                        return Ok(current);
                    }
                    let handle = owner
                        .handles
                        .lock()
                        .map_err(|_| ServiceError::Unavailable)?
                        .get(&id)
                        .cloned()
                        .ok_or(ServiceError::Unavailable)?;
                    let progress = handle.cancel().await?;
                    if progress.terminated {
                        owner
                            .handles
                            .lock()
                            .map_err(|_| ServiceError::Unavailable)?
                            .remove(&id);
                    }
                    owner
                        .backend
                        .download_command_status(&session, &command, &id)
                        .await
                }
                // Recovery never infers writer quiescence or replaces an uncertain generation.
                DownloadOperation::Resume => Err(ServiceError::Unavailable),
            }
        })
        .await
        .map_err(|_| ServiceError::Unavailable)?
    }

    async fn start(
        self: &Arc<Self>,
        session: &AuthenticatedSession,
        command: &DownloadCommand,
        id: ActorId,
    ) -> Result<DownloadProgress, ServiceError> {
        let access = self
            .backend
            .source_access(session, command.project_id.as_ref(), &command.host)
            .await?;
        let original = access.binding.clone();
        let catalog = self.catalogs.catalog(access).map_err(adapter)?;
        let source = catalog
            .metadata(command.repository_id.clone(), command.revision.clone())
            .await
            .map_err(adapter)?;
        if source.host != command.host || source.revision != command.revision {
            return Err(ServiceError::Conflict);
        }
        let current = self
            .backend
            .source_access(session, command.project_id.as_ref(), &command.host)
            .await?;
        if current.binding != original {
            return Err(ServiceError::Conflict);
        }
        let model = ModelCard::new(ModelCardData {
            repository_id: command.repository_id.clone(),
            model_id: command.repository_id.clone(),
            source: source.clone(),
            architecture: None,
            format: None,
            quantization: None,
            weight_bytes: None,
            context_tokens: None,
            template_capabilities: None,
        })
        .map_err(ServiceError::Validation)?;
        let attempt = DownloadAttempt::new(DownloadAttemptData {
            download_id: id.clone(),
            repository_id: command.repository_id.clone(),
            source,
            node_id: self.backend.download_node(),
            model_root: self.root.clone(),
            writer_generation: ActorId::new(uuid::Uuid::new_v4().to_string())
                .map_err(|_| ServiceError::Unavailable)?,
            source_binding: original,
            project: command.project_id.clone(),
            inventory_id: ActorId::new(uuid::Uuid::new_v4().to_string())
                .map_err(|_| ServiceError::Unavailable)?,
        })
        .map_err(ServiceError::Validation)?;
        let transfer = Arc::new(
            SourceTransfer::new(
                self.store.clone(),
                self.backend.clone(),
                session.clone(),
                attempt,
                self.root.clone(),
                catalog,
                self.limits,
            )
            .map_err(adapter)?,
        );
        self.handles
            .lock()
            .map_err(|_| ServiceError::Unavailable)?
            .insert(id.clone(), transfer.clone());
        let (_, completion) = transfer.start_fresh_owned(model).await?;
        let owner = self.clone();
        let completed_id = id.clone();
        tokio::spawn(async move {
            if matches!(completion.await, Ok(Ok(progress)) if progress.terminated)
                && let Ok(mut handles) = owner.handles.lock()
            {
                handles.remove(&completed_id);
            }
            // Errors/uncertain quiescence retain the original physical handle for cancellation.
        });
        self.backend
            .download_command_status(session, command, &id)
            .await
    }
}
fn download_id(operator: &OperatorId, command: &DownloadCommand) -> Result<ActorId, ServiceError> {
    let bytes = serde_json::to_vec(&(operator, &command.command_id))
        .map_err(|_| ServiceError::Unavailable)?;
    ActorId::new(hex::encode(Sha256::digest(bytes))).map_err(|_| ServiceError::Unavailable)
}
fn database(error: ironloom_storage::postgres::DatabaseError) -> ServiceError {
    match error {
        ironloom_storage::postgres::DatabaseError::Conflict => ServiceError::Conflict,
        _ => ServiceError::Unavailable,
    }
}
fn adapter(error: AdapterError) -> ServiceError {
    match error {
        AdapterError::Interrupted => ServiceError::Conflict,
        _ => ServiceError::Unavailable,
    }
}
