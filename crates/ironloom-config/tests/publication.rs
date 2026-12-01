use ironloom_config::factory::PublicationDestination;
use serde_json::{Value, json};

fn target() -> Value {
    json!({"repository":"owner/output","credential_id":"selected-credential","branch":"delivery/task","base_branch":"main"})
}
#[test]
fn publication_requires_exact_repository_credential_and_real_distinct_branch_names() {
    assert!(serde_json::from_value::<PublicationDestination>(target()).is_ok());
    for (field, invalid) in [
        ("repository", "https://github.com/owner/output"),
        ("credential_id", ""),
        ("branch", "main"),
        ("branch", "HEAD:main"),
        ("branch", "HEAD"),
        ("branch", "-delete"),
        ("base_branch", "main@{1}"),
        ("base_branch", ".hidden/main"),
        ("branch", "delivery.lock/task"),
        ("branch", "delivery?task"),
    ] {
        let mut value = target();
        value[field] = invalid.into();
        assert!(
            serde_json::from_value::<PublicationDestination>(value).is_err(),
            "{field}={invalid}"
        );
    }
}
