use super::*;
use ironloom_core::{Counter, validation::decode};
use serde_json::json;

fn query() -> ModelFilesQuery {
    decode(
        &serde_json::to_vec(&json!({
            "project_id":"project", "inventory_id":"inventory", "host":null,
            "repository_id":null,"revision":null,"after":null,"limit":"1"
        }))
        .unwrap(),
    )
    .unwrap()
}
fn metadata(path: &str) -> ModelFileMetadata {
    decode(
        &serde_json::to_vec(&json!({
            "path":path,"bytes":"42","sha256":"a".repeat(64),"checksum_provenance":"computed"
        }))
        .unwrap(),
    )
    .unwrap()
}
fn selection() -> ModelFilesSelection {
    ModelFilesSelection {
        source: decode(
            &serde_json::to_vec(&json!({
                "publisher":"publisher","host":"huggingface",
                "repository_url":"https://huggingface.co/publisher/model",
                "revision":"exact-revision","checksum":null,"access":"accessible","license":null
            }))
            .unwrap(),
        )
        .unwrap(),
        repository_id: ActorId::new("huggingface:publisher/model").unwrap(),
        inventory_id: Some(ActorId::new("inventory").unwrap()),
        binding: ActorId::new("current-human-account-revision").unwrap(),
        origin: ModelFilesOrigin::Inventory(vec![
            metadata("a weights.gguf"),
            metadata("b\nweights.gguf"),
        ]),
    }
}
fn files() -> Vec<ModelFileMetadata> {
    vec![metadata("b\nweights.gguf"), metadata("a weights.gguf")]
}
#[test]
fn sorted_pages_keep_individual_exact_paths_and_exhaust_only_after_last_file() {
    let first = page(selection(), &query(), files()).unwrap();
    assert_eq!(first.files[0].path, "a weights.gguf");
    let mut next = (*query()).clone();
    next.after = first.next_after.clone();
    let last = page(selection(), &ModelFilesQuery::new(next).unwrap(), files()).unwrap();
    assert_eq!(last.files[0].path, "b\nweights.gguf");
    assert!(last.next_after.is_none());
}
#[test]
fn continuations_reject_changed_scope_limit_and_metadata_instead_of_skipping_files() {
    let first = page(selection(), &query(), files()).unwrap();
    let mut next = (*query()).clone();
    next.after = first.next_after.clone();
    let next = ModelFilesQuery::new(next).unwrap();
    let mut scope = selection();
    scope.binding = ActorId::new("replaced-credential-revision").unwrap();
    assert!(page(scope, &next, files()).is_err());
    let mut changed_limit = (*next).clone();
    changed_limit.limit = Counter::new(2);
    assert!(
        page(
            selection(),
            &ModelFilesQuery::new(changed_limit).unwrap(),
            files()
        )
        .is_err()
    );
    let mut changed_project = (*next).clone();
    changed_project.project_id = Some(ironloom_core::ProjectId::new("other-project").unwrap());
    assert!(
        page(
            selection(),
            &ModelFilesQuery::new(changed_project).unwrap(),
            files()
        )
        .is_err()
    );
    assert!(
        page(
            selection(),
            &next,
            vec![metadata("0-added.gguf"), metadata("a weights.gguf")]
        )
        .is_err()
    );
}
#[test]
fn empty_inventory_has_no_cursor_and_duplicate_manifest_paths_fail_closed() {
    let empty = page(selection(), &query(), Vec::new()).unwrap();
    assert!(empty.files.is_empty());
    assert!(empty.next_after.is_none());
    assert_eq!(
        page(
            selection(),
            &query(),
            vec![metadata("same.gguf"), metadata("same.gguf")]
        ),
        Err(ServiceError::Unavailable)
    );
}
#[test]
fn malformed_or_out_of_range_cursors_are_rejected() {
    for after in [
        "not-a-cursor".to_owned(),
        URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&Cursor {
                binding: "unrelated".into(),
                offset: usize::MAX,
            })
            .unwrap(),
        ),
    ] {
        let mut request = (*query()).clone();
        request.after = Some(ActorId::new(after).unwrap());
        assert!(
            page(
                selection(),
                &ModelFilesQuery::new(request).unwrap(),
                files()
            )
            .is_err()
        );
    }
}
#[test]
fn remote_metadata_cannot_claim_verified_local_checksum_provenance() {
    let mut selected = selection();
    selected.inventory_id = None;
    selected.origin = ModelFilesOrigin::Source {
        hub: Hub::HuggingFace,
        credentials: Arc::new(ironloom_models::sources::hubs::Anonymous),
    };
    assert!(page(selected, &query(), files()).is_err());
}
