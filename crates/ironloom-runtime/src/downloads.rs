//! Durable model-download callbacks bound to one immutable admitted writer attempt.
use ironloom_core::{ActorId, Counter, NodeId, ProjectId, validation::ValidationErrors};
use ironloom_models::{
    factory::{DownloadProgress, ModelSource, validate_model_file_path},
    sources::downloads::{installation_key, is_reserved_archive_path},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Component, PathBuf},
};

/// Owning record kind shared by admission, cancellation and fenced download callbacks.
pub const DOWNLOAD_KIND: &str = "download";
const SHA256_HEX_LENGTH: usize = 64;

ironloom_core::contract! {
/// Trusted immutable writer identity captured at admission, never selected by a callback.
DownloadAttempt, DownloadAttemptData {
    /// Stable service-owned transfer identity.
    download_id: ActorId,
    /// Exact authorized repository identity.
    repository_id: ActorId,
    /// Original pinned provenance, before the computed installation checksum is attached.
    source: ModelSource,
    /// Enrolled node owning this writer.
    node_id: NodeId,
    /// Configured absolute shared model root, independent from projects.
    model_root: PathBuf,
    /// Unique admission generation; replacing the writer invalidates captured callbacks.
    writer_generation: ActorId,
    /// Original human/session/configuration/source-credential revision namespace.
    source_binding: ActorId,
    /// Original management scope; absent means installation-level management.
    project: Option<ProjectId>,
    /// Existing pending inventory selected by admission, never created by an observer.
    inventory_id: ActorId,
} |value| {
    if !value.model_root.is_absolute()
        || value.model_root.components().any(|part| matches!(part,Component::CurDir|Component::ParentDir))
    {
        return Err(ValidationErrors::field("model_root","absolute_normal_path_required"));
    }
    if value.source.access!=ironloom_models::factory::SourceAccess::Accessible {
        return Err(ValidationErrors::field("source.access","accessible_source_required"));
    }
    Ok(())
}
}

ironloom_core::contract! {
/// Persisted digest of one staged or installed file; no source URL or credential material.
DownloadCheckpoint, DownloadCheckpointData {
    /// Normalized model-root-relative path, including the exact installation directory.
    path: String,
    /// Measured local byte count.
    bytes: Counter,
    /// SHA-256 computed from the actual local bytes.
    sha256: ActorId,
    /// True only when the adapter matched a publisher-supplied checksum.
    publisher_checksum: bool,
} |value| {
    validate_model_file_path("path", &value.path)?;
    if value.sha256.as_str().len()!=SHA256_HEX_LENGTH
        || !value.sha256.as_str().bytes().all(|byte|byte.is_ascii_hexdigit())
    {
        return Err(ValidationErrors::field("sha256","invalid_sha256"));
    }
    Ok(())
}
}

ironloom_core::contract! {
/// One atomically persisted attempt, progress and file-checkpoint state.
DownloadState, DownloadStateData {
    /// Exact admission fence checked before every callback.
    attempt: DownloadAttempt,
    /// Current cancellation/termination and monotonic progress.
    progress: DownloadProgress,
    /// Current per-file digests; after verification this is exactly the installation manifest.
    checkpoints: BTreeMap<String,DownloadCheckpoint>,
    /// Computed installation manifest, present only after atomic verified publication.
    verified_manifest: Option<ActorId>,
} |value| {
    if value.progress.download_id!=value.attempt.download_id
        || value.progress.repository_id!=value.attempt.repository_id
    {
        return Err(ValidationErrors::field("progress","attempt_identity_mismatch"));
    }
    let source=ModelSource::new(ironloom_models::factory::ModelSourceData {
        checksum:value.attempt.source.checksum.clone(), ..(*value.progress.source).clone()
    })?;
    if source!=value.attempt.source {
        return Err(ValidationErrors::field("progress.source","attempt_source_mismatch"));
    }
    let prefix=format!("{}/",installation_key(&value.attempt.source));
    for (key,file) in &value.checkpoints {
        if key!=&file.path || !key.starts_with(&prefix) || key.len()==prefix.len() {
            return Err(ValidationErrors::field("checkpoints","attempt_path_mismatch"));
        }
    }
    match &value.verified_manifest {
        None if value.progress.source!=value.attempt.source => {
            return Err(ValidationErrors::field("progress.source.checksum","unverified_checksum_change"));
        }
        Some(manifest) if value.checkpoints.is_empty()
            || value.checkpoints.values().any(|file| file.path.strip_prefix(&prefix)
                .is_some_and(|path| is_reserved_archive_path(std::path::Path::new(path))))
            || value.progress.source.checksum.as_ref()!=Some(manifest)
            || !value.progress.terminated || value.progress.cancel_requested
            || value.progress.total_bytes!=Some(value.progress.received_bytes)
            || manifest.as_str()!=manifest_hash(&value.checkpoints) => {
            return Err(ValidationErrors::field("verified_manifest","verified_state_mismatch"));
        }
        _=>{}
    }
    Ok(())
}
}
impl DownloadStateData {
    /// Constructs only a new pending admission; restart recovery decodes the complete saved state.
    pub fn pending(
        attempt: DownloadAttempt,
        progress: DownloadProgress,
    ) -> Result<DownloadState, ValidationErrors> {
        if progress.received_bytes.get() != 0
            || progress.terminated
            || progress.cancel_requested
            || progress.resume_token_ref.is_some()
        {
            return Err(ValidationErrors::field(
                "progress",
                "fresh_pending_state_required",
            ));
        }
        DownloadState::new(Self {
            attempt,
            progress,
            checkpoints: BTreeMap::new(),
            verified_manifest: None,
        })
    }
}
fn manifest_hash(files: &BTreeMap<String, DownloadCheckpoint>) -> String {
    let mut hash = Sha256::new();
    for file in files.values() {
        hash.update(file.path.as_bytes());
        hash.update([0]);
        hash.update(file.sha256.as_str().as_bytes());
        hash.update([0]);
    }
    hex::encode(hash.finalize())
}

mod binding;
pub use binding::DownloadRuntime;
mod transitions;

#[cfg(test)]
mod tests;
