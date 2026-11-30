//! Current human/source authority and atomic verified inventory publication for owned downloads.
use super::*;
use crate::downloads::{DOWNLOAD_KIND, DownloadAttempt, DownloadState, DownloadStateData};
use ironloom_config::factory::SourceAccountAccess;
use ironloom_models::{
    factory::{
        DownloadProgress, DownloadProgressData, FileChecksumProvenance, ModelCard, ModelCardData,
        ModelFileMetadata, ModelSource, ModelSourceData, SourceAccess,
    },
    sources::downloads::installation_key,
};
use ironloom_storage::postgres::downloads::DownloadTransaction;
use sha2::{Digest, Sha256};

const INVENTORY_KIND: &str = "inventory";
const INVENTORY_FILES_KIND: &str = "inventory_files";

impl FactoryBackend {
    /// Returns the enrolled original writer node selected by trusted service composition.
    pub(crate) fn download_node(&self) -> NodeId {
        self.infrastructure.node_id.clone()
    }

    /// Checks current human management and exact configured source before command admission.
    pub(crate) async fn authorize_download_command(
        &self,
        session: &AuthenticatedSession,
        command: &DownloadCommand,
    ) -> Result<(), ServiceError> {
        self.authenticated(session).await?;
        self.require(
            &session.operator_id,
            self.resource(command.project_id.as_ref()).await?,
            Permission::Manage,
        )
        .await?;
        self.source_access(session, command.project_id.as_ref(), &command.host)
            .await?;
        Ok(())
    }

    /// Reads present durable progress without resubmitting work or selecting a replacement writer.
    pub async fn download_status(
        &self,
        session: AuthenticatedSession,
        download: ActorId,
    ) -> Result<DownloadProgress, ServiceError> {
        self.authenticated(&session).await?;
        let mut tx = self
            .store
            .download_state(&session.operator_id, &download)
            .await
            .map_err(database)?;
        let row = tx
            .get(DOWNLOAD_KIND, &download)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let state: DownloadState = read(row.body)?;
        if row.assignment.is_some()
            || row.project != state.attempt.project
            || state.attempt.download_id != download
        {
            return Err(ServiceError::Unavailable);
        }
        self.validate_download(&mut tx, &session, &state.attempt)
            .await?;
        Ok(state.progress.clone())
    }

    /// Checks that command replay/control refers to the exact original scope and pinned source.
    pub(crate) async fn download_command_status(
        &self,
        session: &AuthenticatedSession,
        command: &DownloadCommand,
        download: &ActorId,
    ) -> Result<DownloadProgress, ServiceError> {
        let row = self
            .store
            .get(DOWNLOAD_KIND, download)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let state: DownloadState = read(row.body)?;
        if state.attempt.project != command.project_id
            || state.attempt.repository_id != command.repository_id
            || state.attempt.source.host != command.host
            || state.attempt.source.revision != command.revision
        {
            return Err(ServiceError::Conflict);
        }
        self.download_status(session.clone(), download.clone())
            .await
    }

    /// Rechecks the original current session, owning node, management grant and exact source binding.
    /// The caller retains this transaction until its immutable attempt comparison and mutation commit.
    pub async fn validate_download(
        &self,
        tx: &mut DownloadTransaction,
        session: &AuthenticatedSession,
        attempt: &DownloadAttempt,
    ) -> Result<(), ServiceError> {
        if !tx.owns_scope(&session.operator_id, &attempt.download_id)
            || attempt.node_id != self.infrastructure.node_id
        {
            return Err(ServiceError::Conflict);
        }
        if !tx
            .session_active(&session.session_id)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ));
        }
        tx.lock_configuration().await.map_err(database)?;
        self.require(
            &session.operator_id,
            self.resource(attempt.project.as_ref()).await?,
            Permission::Manage,
        )
        .await?;
        let configuration = self
            .configuration(session.clone(), attempt.project.clone())
            .await?;
        let account = configuration
            .source_accounts
            .iter()
            .find(|account| account.host == attempt.source.host)
            .ok_or_else(forbidden)?;
        if let SourceAccountAccess::Credential(id) = &account.access {
            tx.lock_credential(id).await.map_err(database)?;
        }
        let binding = self
            .source_access(session, attempt.project.as_ref(), &attempt.source.host)
            .await?;
        if binding.binding != attempt.source_binding {
            return Err(ServiceError::Conflict);
        }
        if attempt.source.access != SourceAccess::Accessible {
            return Err(forbidden());
        }
        Ok(())
    }

    /// Admits a fresh writer and its pending inventory atomically; unknown callback IDs never admit work.
    /// Existing transfers require explicit owner reconciliation rather than overwriting their generation.
    pub async fn admit_download(
        &self,
        session: &AuthenticatedSession,
        attempt: DownloadAttempt,
        model: ModelCard,
    ) -> Result<DownloadState, ServiceError> {
        if model.repository_id != attempt.repository_id || model.source != attempt.source {
            return Err(ServiceError::Conflict);
        }
        let mut tx = self
            .store
            .download_state(&session.operator_id, &attempt.download_id)
            .await
            .map_err(database)?;
        self.validate_download(&mut tx, session, &attempt).await?;
        if tx
            .get(DOWNLOAD_KIND, &attempt.download_id)
            .await
            .map_err(database)?
            .is_some()
            || tx
                .get(INVENTORY_KIND, &attempt.inventory_id)
                .await
                .map_err(database)?
                .is_some()
        {
            return Err(ServiceError::Conflict);
        }
        let progress = DownloadProgress::new(DownloadProgressData {
            source: attempt.source.clone(),
            repository_id: attempt.repository_id.clone(),
            download_id: attempt.download_id.clone(),
            received_bytes: Counter::new(0),
            total_bytes: model.weight_bytes,
            resume_token_ref: None,
            cancel_requested: false,
            terminated: false,
        })
        .map_err(ServiceError::Validation)?;
        let state =
            DownloadStateData::pending(attempt, progress).map_err(ServiceError::Validation)?;
        let inventory = ModelInventoryItem::new(ModelInventoryItemData {
            inventory_id: state.attempt.inventory_id.clone(),
            model,
            download_id: Some(state.attempt.download_id.clone()),
            transfer_complete: false,
            verification: ModelVerification::Pending,
            verified_manifest_hash: None,
            verified_at_ms: None,
            storage_available: false,
        })
        .map_err(ServiceError::Validation)?;
        tx.put(
            INVENTORY_KIND,
            &inventory.inventory_id,
            None,
            None,
            &value(&inventory)?,
        )
        .await
        .map_err(database)?;
        let revision = tx
            .put(
                DOWNLOAD_KIND,
                &state.attempt.download_id,
                state.attempt.project.as_ref(),
                None,
                &value(&state)?,
            )
            .await
            .map_err(database)?;
        tx.notify(revision).await.map_err(database)?;
        tx.append_changes(&[ironloom_storage::postgres::changes::ChangeInput {
            scope: ironloom_storage::postgres::changes::ChangeScope::Download(
                state.attempt.download_id.clone(),
            ),
            change: ironloom_storage::postgres::changes::Change::StateChanged {},
        }])
        .await
        .map_err(database)?;
        self.validate_download(&mut tx, session, &state.attempt)
            .await?;
        tx.commit().await.map_err(database)?;
        Ok(state)
    }

    /// Publishes only the admitted installation's exact verified manifest in the same writer transaction.
    /// File paths are relative to the installation root; the adapter layout prefix is restored only for hashing.
    pub async fn publish_download_inventory(
        &self,
        tx: &mut DownloadTransaction,
        attempt: &DownloadAttempt,
        source: &ModelSource,
        manifest: &ActorId,
        files: Vec<ModelFileMetadata>,
    ) -> Result<(), ServiceError> {
        if !tx.owns_download(&attempt.download_id) {
            return Err(ServiceError::Conflict);
        }
        let current = tx
            .get(DOWNLOAD_KIND, &attempt.download_id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        if current.project != attempt.project || current.assignment.is_some() {
            return Err(ServiceError::Conflict);
        }
        let current: DownloadState = read(current.body)?;
        if current.attempt != *attempt || current.progress.cancel_requested {
            return Err(ServiceError::Conflict);
        }
        let original = ModelSource::new(ModelSourceData {
            checksum: attempt.source.checksum.clone(),
            ..(**source).clone()
        })
        .map_err(ServiceError::Validation)?;
        if original != attempt.source
            || source.checksum.as_ref() != Some(manifest)
            || files.is_empty()
        {
            return Err(ServiceError::Conflict);
        }
        let mut ordered = files.clone();
        ordered.sort_by(|left, right| left.path.cmp(&right.path));
        let mut hash = Sha256::new();
        let prefix = installation_key(&attempt.source);
        let mut previous: Option<&str> = None;
        for file in &ordered {
            if previous == Some(file.path.as_str())
                || file.bytes.is_none()
                || !matches!(
                    file.checksum_provenance,
                    FileChecksumProvenance::Computed | FileChecksumProvenance::PublisherVerified
                )
            {
                return Err(ServiceError::Conflict);
            }
            let digest = file.sha256.as_ref().ok_or(ServiceError::Conflict)?;
            hash.update(prefix.as_bytes());
            hash.update(b"/");
            hash.update(file.path.as_bytes());
            hash.update([0]);
            hash.update(digest.as_str().as_bytes());
            hash.update([0]);
            previous = Some(&file.path);
        }
        if hex::encode(hash.finalize()) != manifest.as_str() {
            return Err(ServiceError::Conflict);
        }
        let record = tx
            .get(INVENTORY_KIND, &attempt.inventory_id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        if record.project.is_some() || record.assignment.is_some() {
            return Err(ServiceError::Conflict);
        }
        let inventory: ModelInventoryItem = read(record.body)?;
        if inventory.inventory_id != attempt.inventory_id
            || inventory.download_id.as_ref() != Some(&attempt.download_id)
            || inventory.model.repository_id != attempt.repository_id
        {
            return Err(ServiceError::Conflict);
        }
        let stored_source = ModelSource::new(ModelSourceData {
            checksum: attempt.source.checksum.clone(),
            ..(*inventory.model.source).clone()
        })
        .map_err(ServiceError::Validation)?;
        if stored_source != attempt.source {
            return Err(ServiceError::Conflict);
        }
        if inventory.verification == ModelVerification::Verified {
            let saved = tx
                .get(INVENTORY_FILES_KIND, &attempt.inventory_id)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            if saved.project.is_some() || saved.assignment.is_some() {
                return Err(ServiceError::Conflict);
            }
            let saved: model_files::InventoryFiles =
                serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
            if inventory.model.source != *source
                || inventory.verified_manifest_hash.as_ref() != Some(manifest)
                || saved.inventory_id != attempt.inventory_id
                || saved.source != *source
                || saved.manifest_hash != *manifest
                || saved.files != ordered
            {
                return Err(ServiceError::Conflict);
            }
            return Ok(());
        }
        if inventory.verification != ModelVerification::Pending
            || inventory.model.source != attempt.source
        {
            return Err(ServiceError::Conflict);
        }
        let existing_files = tx
            .get(INVENTORY_FILES_KIND, &attempt.inventory_id)
            .await
            .map_err(database)?;
        if existing_files.is_some() {
            return Err(ServiceError::Conflict);
        }
        let model = ModelCard::new(ModelCardData {
            source: source.clone(),
            ..(*inventory.model).clone()
        })
        .map_err(ServiceError::Validation)?;
        let inventory = ModelInventoryItem::new(ModelInventoryItemData {
            model,
            transfer_complete: true,
            verification: ModelVerification::Verified,
            verified_manifest_hash: Some(manifest.clone()),
            verified_at_ms: Some(Counter::new(tx.database_time_ms().await.map_err(database)?)),
            storage_available: true,
            ..(*inventory).clone()
        })
        .map_err(ServiceError::Validation)?;
        let metadata = model_files::InventoryFiles {
            inventory_id: attempt.inventory_id.clone(),
            source: source.clone(),
            manifest_hash: manifest.clone(),
            files: ordered,
        };
        tx.put(
            INVENTORY_KIND,
            &attempt.inventory_id,
            None,
            Some(record.revision),
            &value(&inventory)?,
        )
        .await
        .map_err(database)?;
        tx.put(
            INVENTORY_FILES_KIND,
            &attempt.inventory_id,
            None,
            None,
            &value(&metadata)?,
        )
        .await
        .map_err(database)?;
        Ok(())
    }
}
