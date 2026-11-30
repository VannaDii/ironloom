use super::*;
use ironloom_core::validation::decode;
use serde_json::{Value, json};

fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
fn attempt() -> DownloadAttempt {
    serde_json::from_value(json!({
        "download_id":"download","repository_id":"huggingface:publisher/model",
        "source":{"publisher":"publisher","host":"huggingface","repository_url":"https://huggingface.co/publisher/model",
        "revision":"pinned","checksum":null,"access":"accessible","license":null},
        "node_id":"node","model_root":"/fixture/models","writer_generation":"generation",
        "source_binding":"binding","project":null,"inventory_id":"inventory"
    })).unwrap()
}
fn progress(attempt: &DownloadAttempt) -> DownloadProgress {
    serde_json::from_value(
        json!({"source":attempt.source,"repository_id":attempt.repository_id,
        "download_id":attempt.download_id,"received_bytes":"0","total_bytes":null,
        "resume_token_ref":null,"cancel_requested":false,"terminated":false}),
    )
    .unwrap()
}
fn pending() -> DownloadState {
    let attempt = attempt();
    DownloadStateData::pending(attempt.clone(), progress(&attempt)).unwrap()
}
fn rejects(value: Value) {
    let bytes = serde_json::to_vec(&value).unwrap();
    assert!(serde_json::from_slice::<DownloadState>(&bytes).is_err());
    assert!(decode::<DownloadState>(&bytes).is_err());
}
#[test]
fn saved_attempt_and_checkpoint_invariants_are_enforced_on_every_decode() {
    let state = pending();
    let encoded = serde_json::to_value(&state).unwrap();
    assert_eq!(
        decode::<DownloadState>(&serde_json::to_vec(&state).unwrap()).unwrap(),
        state
    );
    for (pointer, value) in [
        ("/attempt/model_root", json!("relative")),
        ("/attempt/source/access", json!("denied")),
        ("/progress/download_id", json!("foreign")),
        ("/progress/repository_id", json!("foreign")),
        ("/progress/source/revision", json!("moving")),
        ("/progress/source/checksum", json!("unverified")),
    ] {
        let mut value_state = encoded.clone();
        *value_state.pointer_mut(pointer).unwrap() = value;
        rejects(value_state);
    }
    let mut unknown = encoded.clone();
    unknown["attempt"]["unchecked_identity"] = json!("foreign");
    rejects(unknown);
    let prefix = installation_key(&state.attempt.source);
    for (key, path, digest) in [
        (
            "other/file".into(),
            "other/file".into(),
            "a".repeat(SHA256_HEX_LENGTH),
        ),
        (
            format!("{prefix}/file"),
            format!("{prefix}/../file"),
            "a".repeat(SHA256_HEX_LENGTH),
        ),
        (
            format!("{prefix}/file"),
            format!("{prefix}/file"),
            "bad".into(),
        ),
    ] {
        let mut bad = encoded.clone();
        bad["checkpoints"][key] =
            json!({"path":path,"bytes":"3","sha256":digest,"publisher_checksum":false});
        rejects(bad);
    }
}
#[test]
fn admission_cannot_reconstruct_a_partial_or_cancelled_attempt_as_new() {
    let original = attempt();
    for (field, value) in [
        ("received_bytes", json!("1")),
        ("cancel_requested", json!(true)),
        ("terminated", json!(true)),
        ("resume_token_ref", json!("protected-ref")),
    ] {
        let mut draft = serde_json::to_value(progress(&original)).unwrap();
        draft[field] = value;
        assert!(
            DownloadStateData::pending(original.clone(), serde_json::from_value(draft).unwrap())
                .is_err()
        );
    }
}
#[test]
fn verified_state_requires_exact_manifest_provenance_and_completed_non_cancelled_progress() {
    let state = pending();
    let path = format!(
        "{}/weights with\nnewline.gguf",
        installation_key(&state.attempt.source)
    );
    let checkpoint = DownloadCheckpoint::new(DownloadCheckpointData {
        path: path.clone(),
        bytes: Counter::new(3),
        sha256: id(&"a".repeat(SHA256_HEX_LENGTH)),
        publisher_checksum: false,
    })
    .unwrap();
    let files = BTreeMap::from([(path.clone(), checkpoint)]);
    let manifest = manifest_hash(&files);
    let mut final_state = serde_json::to_value(state).unwrap();
    final_state["checkpoints"] = serde_json::to_value(files).unwrap();
    final_state["verified_manifest"] = json!(manifest);
    final_state["progress"]["source"]["checksum"] = json!(manifest);
    final_state["progress"]["terminated"] = json!(true);
    final_state["progress"]["total_bytes"] = json!("0");
    assert!(serde_json::from_value::<DownloadState>(final_state.clone()).is_ok());
    for (pointer, value) in [
        ("/progress/terminated", json!(false)),
        ("/progress/total_bytes", json!("100")),
        ("/progress/total_bytes", json!(null)),
        ("/progress/cancel_requested", json!(true)),
        ("/verified_manifest", json!("foreign")),
    ] {
        let mut invalid = final_state.clone();
        *invalid.pointer_mut(pointer).unwrap() = value;
        rejects(invalid);
    }
    final_state["checkpoints"] = json!({});
    rejects(final_state);
}

fn staged(
    state: &DownloadState,
    name: &str,
    bytes: u64,
) -> ironloom_models::sources::downloads::VerifiedFile {
    ironloom_models::sources::downloads::VerifiedFile {
        path: format!("{}/{name}", installation_key(&state.attempt.source)).into(),
        bytes,
        sha256: "a".repeat(SHA256_HEX_LENGTH),
        publisher_checksum: false,
    }
}
fn changed_progress(
    state: &DownloadState,
    bytes: u64,
    cancel: bool,
    terminated: bool,
) -> DownloadProgress {
    DownloadProgress::new(ironloom_models::factory::DownloadProgressData {
        received_bytes: Counter::new(bytes),
        total_bytes: None,
        cancel_requested: cancel,
        terminated,
        ..(*state.progress).clone()
    })
    .unwrap()
}
#[test]
fn captured_writer_cannot_borrow_another_generation_root_node_or_scope() {
    let state = pending();
    transitions::fence(&state, &state.attempt).unwrap();
    let original = serde_json::to_value(&state.attempt).unwrap();
    for (field, value) in [
        ("writer_generation", json!("new-generation")),
        ("node_id", json!("another-node")),
        ("model_root", json!("/another/models")),
        ("source_binding", json!("another-account-revision")),
        ("project", json!("another-project")),
        ("inventory_id", json!("another-inventory")),
    ] {
        let mut different = original.clone();
        different[field] = value;
        assert!(transitions::fence(&state, &serde_json::from_value(different).unwrap()).is_err());
    }
}
#[test]
fn stale_cancel_updates_preserve_newer_bytes_and_writer_updates_preserve_cancellation() {
    let state = pending();
    let latest = transitions::progress(&state, changed_progress(&state, 80, false, false)).unwrap();
    let cancel = transitions::progress(&latest, changed_progress(&state, 12, true, false)).unwrap();
    assert_eq!(cancel.progress.received_bytes.get(), 80);
    assert!(cancel.progress.cancel_requested);
    assert!(!cancel.progress.terminated);
    let stopped =
        transitions::progress(&cancel, changed_progress(&state, 90, false, true)).unwrap();
    assert_eq!(stopped.progress.received_bytes.get(), 90);
    assert!(stopped.progress.cancel_requested && stopped.progress.terminated);
    let replay =
        transitions::progress(&stopped, changed_progress(&state, 10, false, false)).unwrap();
    assert_eq!(replay, stopped);
    let checkpoint = transitions::file(&cancel.attempt, staged(&cancel, "weights", 1)).unwrap();
    assert!(transitions::checkpoint(&cancel, &cancel.attempt.source, checkpoint).is_err());
    assert!(
        transitions::verify(
            &cancel,
            cancel.attempt.source.clone(),
            vec![staged(&cancel, "weights", 1)]
        )
        .is_err()
    );
}
#[test]
fn reset_is_only_unverified_live_recovery_and_retains_requested_cancellation() {
    let state = pending();
    let file = transitions::file(&state.attempt, staged(&state, "weights", 3)).unwrap();
    let state = transitions::checkpoint(&state, &state.attempt.source, file).unwrap();
    let state = transitions::progress(&state, changed_progress(&state, 50, true, false)).unwrap();
    let reset = transitions::reset(&state).unwrap();
    assert!(reset.progress.cancel_requested);
    assert!(!reset.progress.terminated);
    assert_eq!(reset.progress.received_bytes.get(), 0);
    assert!(reset.progress.total_bytes.is_none() && reset.checkpoints.is_empty());
    assert_eq!(reset.attempt, state.attempt);
    let stopped = transitions::progress(&reset, changed_progress(&reset, 0, true, true)).unwrap();
    assert!(transitions::reset(&stopped).is_err());
}
#[test]
fn staged_digest_replays_exactly_and_retains_verified_publisher_provenance() {
    let state = pending();
    let file =
        transitions::file(&state.attempt, staged(&state, "weights with\nnewline", 3)).unwrap();
    let saved = transitions::checkpoint(&state, &state.attempt.source, file.clone()).unwrap();
    assert_eq!(
        transitions::checkpoint(&saved, &saved.attempt.source, file.clone()).unwrap(),
        saved
    );
    let changed = DownloadCheckpoint::new(DownloadCheckpointData {
        publisher_checksum: true,
        ..(*file).clone()
    })
    .unwrap();
    let publisher = transitions::checkpoint(&saved, &saved.attempt.source, changed).unwrap();
    assert!(publisher.checkpoints[&file.path].publisher_checksum);
    let replay =
        transitions::checkpoint(&publisher, &publisher.attempt.source, file.clone()).unwrap();
    assert!(replay.checkpoints[&file.path].publisher_checksum);
    let wrong = DownloadCheckpoint::new(DownloadCheckpointData {
        bytes: Counter::new(4),
        ..(*file).clone()
    })
    .unwrap();
    assert!(transitions::checkpoint(&saved, &saved.attempt.source, wrong).is_err());
    for path in [
        "/arbitrary/weights".to_string(),
        format!("{}/../weights", installation_key(&state.attempt.source)),
        format!(
            "{}/.ironloom/private",
            installation_key(&state.attempt.source)
        ),
    ] {
        let mut invalid = staged(&state, "weights", 3);
        invalid.path = path.into();
        assert!(transitions::file(&state.attempt, invalid).is_err());
    }
}
#[test]
fn verified_publication_matches_checkpoint_and_final_source_and_replays_idempotently() {
    let state = pending();
    let file = staged(&state, "weights", 3);
    let checkpoint = transitions::file(&state.attempt, file.clone()).unwrap();
    let state = transitions::checkpoint(&state, &state.attempt.source, checkpoint.clone()).unwrap();
    let measured = DownloadProgress::new(ironloom_models::factory::DownloadProgressData {
        received_bytes: Counter::new(3),
        total_bytes: Some(Counter::new(100)),
        ..(*state.progress).clone()
    })
    .unwrap();
    let state = transitions::progress(&state, measured).unwrap();
    let manifest = manifest_hash(&BTreeMap::from([(checkpoint.path.clone(), checkpoint)]));
    let source = ModelSource::new(ironloom_models::factory::ModelSourceData {
        checksum: Some(id(&manifest)),
        ..(*state.attempt.source).clone()
    })
    .unwrap();
    let mut corrupt = file.clone();
    corrupt.bytes = 4;
    assert!(transitions::verify(&state, source.clone(), vec![corrupt]).is_err());
    assert!(transitions::verify(&state, state.attempt.source.clone(), vec![file.clone()]).is_err());
    assert!(transitions::verify(&state, source.clone(), vec![file.clone(), file.clone()]).is_err());
    let complete = transitions::verify(&state, source.clone(), vec![file.clone()]).unwrap();
    assert_eq!(complete.verified_manifest, Some(id(&manifest)));
    assert!(complete.progress.terminated);
    assert_eq!(complete.progress.received_bytes.get(), 3);
    assert_eq!(complete.progress.total_bytes.unwrap().get(), 3);
    assert!(transitions::reset(&complete).is_err());
    assert_eq!(
        transitions::verify(&complete, source, vec![file]).unwrap(),
        complete
    );
    let final_progress = changed_progress(&complete, 3, false, true);
    let delivered = transitions::progress(&complete, final_progress).unwrap();
    assert_eq!(delivered.progress.received_bytes.get(), 3);
    assert!(transitions::progress(&delivered, changed_progress(&state, 0, true, false)).is_err());
}

#[test]
fn delayed_totals_do_not_erase_newer_progress_or_invent_a_known_size() {
    let state = pending();
    let first = DownloadProgress::new(ironloom_models::factory::DownloadProgressData {
        received_bytes: Counter::new(5),
        total_bytes: Some(Counter::new(10)),
        ..(*state.progress).clone()
    })
    .unwrap();
    let state = transitions::progress(&state, first).unwrap();
    let latest = transitions::progress(&state, changed_progress(&state, 12, false, false)).unwrap();
    assert_eq!(latest.progress.received_bytes.get(), 12);
    assert!(latest.progress.total_bytes.is_none());
    let stale = DownloadProgress::new(ironloom_models::factory::DownloadProgressData {
        received_bytes: Counter::new(2),
        total_bytes: Some(Counter::new(10)),
        ..(*state.progress).clone()
    })
    .unwrap();
    let merged = transitions::progress(&latest, stale).unwrap();
    assert_eq!(merged.progress.received_bytes.get(), 12);
    assert!(merged.progress.total_bytes.is_none());
}

#[test]
fn verified_inventory_cannot_publish_archive_cache_or_its_own_transfer_sidecar() {
    for name in [".source-bundle.tar.gz", ".source-bundle.tar.gz.part"] {
        let state = pending();
        let path = format!("{}/{}", installation_key(&state.attempt.source), name);
        let file = ironloom_models::sources::downloads::VerifiedFile {
            path: path.clone().into(),
            bytes: 3,
            sha256: "a".repeat(SHA256_HEX_LENGTH),
            publisher_checksum: false,
        };
        assert!(transitions::verify(&state, state.attempt.source.clone(), vec![file]).is_err());
        let checkpoint = DownloadCheckpoint::new(DownloadCheckpointData {
            path: path.clone(),
            bytes: Counter::new(3),
            sha256: id(&"a".repeat(SHA256_HEX_LENGTH)),
            publisher_checksum: false,
        })
        .unwrap();
        let checkpoints = BTreeMap::from([(path, checkpoint)]);
        let manifest = manifest_hash(&checkpoints);
        let mut saved = serde_json::to_value(&state).unwrap();
        saved["checkpoints"] = serde_json::to_value(checkpoints).unwrap();
        saved["verified_manifest"] = json!(manifest);
        saved["progress"]["source"]["checksum"] = json!(manifest);
        saved["progress"]["terminated"] = json!(true);
        saved["progress"]["total_bytes"] = json!("0");
        assert!(
            serde_json::from_value::<DownloadState>(saved).is_err(),
            "{name}"
        );
    }
}
