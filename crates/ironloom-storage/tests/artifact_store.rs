use ironloom_artifacts::{ArtifactEnvelope, ArtifactKind};
use ironloom_core::{CorrelationId, WorkItemId};
use ironloom_storage::FilesystemStore;
use serde_json::json;

#[test]
fn artifact_write_is_atomic_and_indexed_by_work_item() {
    let temp = tempfile::tempdir().expect("temp dir should exist");
    let store = FilesystemStore::new(temp.path()).expect("store should initialize");
    let artifact = ArtifactEnvelope::new(
        ArtifactKind::GateResult,
        WorkItemId::new("work-1").expect("work item should be valid"),
        CorrelationId::new("corr-1").expect("correlation should be valid"),
        json!({"status": "passed"}),
    )
    .expect("artifact should build");

    store
        .write_artifact(&artifact)
        .expect("write should succeed");

    let by_work_item = store
        .artifact_ids_for_work_item(&WorkItemId::new("work-1").expect("work item should be valid"))
        .expect("work item index should read");

    assert_eq!(vec![artifact.id().to_owned()], by_work_item);
    assert!(
        temp.path()
            .join(".ironloom")
            .join("artifacts")
            .join(format!("{}.json", artifact.id()))
            .is_file()
    );
}

#[test]
fn artifacts_do_not_require_or_accept_retired_thread_identity() {
    let artifact = ArtifactEnvelope::new(
        ArtifactKind::GateResult,
        WorkItemId::new("work-1").unwrap(),
        CorrelationId::new("corr-1").unwrap(),
        json!({"status": "passed"}),
    )
    .unwrap();
    let encoded = serde_json::to_value(&artifact).unwrap();
    assert!(encoded.get("thread_id").is_none());
    assert_eq!(
        serde_json::from_value::<ArtifactEnvelope>(encoded.clone()).unwrap(),
        artifact
    );
    for value in [serde_json::Value::Null, json!("retired-thread")] {
        let mut old = encoded.clone();
        old["thread_id"] = value;
        assert!(serde_json::from_value::<ArtifactEnvelope>(old).is_err());
    }
    assert!(serde_json::from_value::<ArtifactKind>(json!("discord_interaction")).is_err());
    for (field, value) in [
        ("version", json!(2)),
        ("id", json!("artifact-foreign")),
        ("checksum", json!("foreign-checksum")),
        ("payload", json!({"status":"forged"})),
    ] {
        let mut invalid = encoded.clone();
        invalid[field] = value;
        assert!(
            serde_json::from_value::<ArtifactEnvelope>(invalid).is_err(),
            "{field}"
        );
    }
}
