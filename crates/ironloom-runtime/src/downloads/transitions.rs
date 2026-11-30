//! Pure fenced state changes; storage commits these under the original attempt lock.
use super::*;
use ironloom_models::{
    factory::{DownloadProgressData, ModelSourceData},
    providers::AdapterError,
    sources::downloads::{VerifiedFile, is_reserved_archive_path},
};
use std::path::Path;

fn invalid() -> AdapterError {
    AdapterError::Interrupted
}
fn validated(data: DownloadStateData) -> Result<DownloadState, AdapterError> {
    DownloadState::new(data).map_err(|_| invalid())
}
pub(super) fn fence(state: &DownloadState, attempt: &DownloadAttempt) -> Result<(), AdapterError> {
    if &state.attempt != attempt {
        return Err(invalid());
    }
    Ok(())
}
fn progress_identity(state: &DownloadState, value: &DownloadProgress) -> Result<(), AdapterError> {
    if value.download_id != state.attempt.download_id
        || value.repository_id != state.attempt.repository_id
        || value.resume_token_ref != state.progress.resume_token_ref
    {
        return Err(invalid());
    }
    let original = ModelSource::new(ModelSourceData {
        checksum: state.attempt.source.checksum.clone(),
        ..(*value.source).clone()
    })
    .map_err(|_| invalid())?;
    if original != state.attempt.source {
        return Err(invalid());
    }
    Ok(())
}
pub(super) fn progress(
    state: &DownloadState,
    value: DownloadProgress,
) -> Result<DownloadState, AdapterError> {
    progress_identity(state, &value)?;
    if let Some(manifest) = &state.verified_manifest {
        if value.source.checksum.as_ref() != Some(manifest)
            || !value.terminated
            || value.cancel_requested
        {
            return Err(invalid());
        }
    } else if value.source != state.attempt.source {
        return Err(invalid());
    }
    let received = state.progress.received_bytes.max(value.received_bytes);
    let total = match (state.progress.total_bytes, value.total_bytes) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
    .filter(|total| *total >= received);
    let merged = DownloadProgress::new(DownloadProgressData {
        source: state.progress.source.clone(),
        received_bytes: received,
        total_bytes: total,
        cancel_requested: state.progress.cancel_requested || value.cancel_requested,
        terminated: state.progress.terminated || value.terminated,
        ..(*state.progress).clone()
    })
    .map_err(|_| invalid())?;
    validated(DownloadStateData {
        progress: merged,
        ..(**state).clone()
    })
}
pub(super) fn reset(state: &DownloadState) -> Result<DownloadState, AdapterError> {
    if state.verified_manifest.is_some() || state.progress.terminated {
        return Err(invalid());
    }
    let progress = DownloadProgress::new(DownloadProgressData {
        received_bytes: Counter::new(0),
        total_bytes: None,
        resume_token_ref: None,
        ..(*state.progress).clone()
    })
    .map_err(|_| invalid())?;
    validated(DownloadStateData {
        progress,
        checkpoints: BTreeMap::new(),
        ..(**state).clone()
    })
}
pub(super) fn file(
    attempt: &DownloadAttempt,
    value: VerifiedFile,
) -> Result<DownloadCheckpoint, AdapterError> {
    let path = value.path.to_str().ok_or_else(invalid)?.to_owned();
    let prefix = format!("{}/", installation_key(&attempt.source));
    if !path.starts_with(&prefix) || path.len() == prefix.len() {
        return Err(invalid());
    }
    DownloadCheckpoint::new(DownloadCheckpointData {
        path,
        bytes: Counter::new(value.bytes),
        sha256: ActorId::new(value.sha256.to_ascii_lowercase()).map_err(|_| invalid())?,
        publisher_checksum: value.publisher_checksum,
    })
    .map_err(|_| invalid())
}
pub(super) fn checkpoint(
    state: &DownloadState,
    source: &ModelSource,
    file: DownloadCheckpoint,
) -> Result<DownloadState, AdapterError> {
    if source != &state.attempt.source
        || state.progress.cancel_requested
        || state.progress.terminated
        || state.verified_manifest.is_some()
    {
        return Err(invalid());
    }
    let file = merge_checkpoint(state.checkpoints.get(&file.path), file)?;
    let mut checkpoints = state.checkpoints.clone();
    checkpoints.insert(file.path.clone(), file);
    validated(DownloadStateData {
        checkpoints,
        ..(**state).clone()
    })
}
pub(super) fn verify(
    state: &DownloadState,
    source: ModelSource,
    files: Vec<VerifiedFile>,
) -> Result<DownloadState, AdapterError> {
    if state.progress.cancel_requested {
        return Err(invalid());
    }
    let prefix = format!("{}/", installation_key(&state.attempt.source));
    let mut checkpoints = BTreeMap::new();
    for value in files {
        let value = file(&state.attempt, value)?;
        let value = merge_checkpoint(state.checkpoints.get(&value.path), value)?;
        if value
            .path
            .strip_prefix(&prefix)
            .is_some_and(|path| is_reserved_archive_path(Path::new(path)))
            || checkpoints.insert(value.path.clone(), value).is_some()
        {
            return Err(invalid());
        }
    }
    let manifest = ActorId::new(manifest_hash(&checkpoints)).map_err(|_| invalid())?;
    if state
        .verified_manifest
        .as_ref()
        .is_some_and(|old| old != &manifest)
        || state.progress.terminated && state.verified_manifest.is_none()
    {
        return Err(invalid());
    }
    let progress = DownloadProgress::new(DownloadProgressData {
        source,
        // Only this trusted completion transition replaces an earlier source size estimate.
        total_bytes: Some(state.progress.received_bytes),
        terminated: true,
        ..(*state.progress).clone()
    })
    .map_err(|_| invalid())?;
    if state.verified_manifest.is_some() && checkpoints != state.checkpoints {
        return Err(invalid());
    }
    validated(DownloadStateData {
        progress,
        checkpoints,
        verified_manifest: Some(manifest),
        ..(**state).clone()
    })
}
fn merge_checkpoint(
    previous: Option<&DownloadCheckpoint>,
    file: DownloadCheckpoint,
) -> Result<DownloadCheckpoint, AdapterError> {
    let Some(previous) = previous else {
        return Ok(file);
    };
    if previous.path != file.path || previous.bytes != file.bytes || previous.sha256 != file.sha256
    {
        return Err(invalid());
    }
    DownloadCheckpoint::new(DownloadCheckpointData {
        publisher_checksum: previous.publisher_checksum || file.publisher_checksum,
        ..(*file).clone()
    })
    .map_err(|_| invalid())
}
