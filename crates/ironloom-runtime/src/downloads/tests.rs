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
    assert!(serde_json::from_value::<DownloadState>(final_state.clone()).is_ok());
    for (pointer, value) in [
        ("/progress/terminated", json!(false)),
        ("/progress/cancel_requested", json!(true)),
        ("/verified_manifest", json!("foreign")),
    ] {
        let mut invalid = final_state.clone();
        *invalid.pointer_mut(pointer).unwrap() = value;
        rejects(invalid);
    }
    final_state["checkpoints"][path]["bytes"] = json!("4");
    // Manifest identifies file digests, while actual byte measurements remain independently typed.
    assert!(serde_json::from_value::<DownloadState>(final_state.clone()).is_ok());
    final_state["checkpoints"] = json!({});
    rejects(final_state);
}
