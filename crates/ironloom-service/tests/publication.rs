use ironloom_service::{
    configuration::merge_overrides,
    factory::{ConfigurationChange, ConfigurationCommand},
};
use serde_json::json;

#[test]
fn publication_is_project_only_and_clear_is_not_omission() {
    let publication = json!({"destination":{"repository":"owner/output","credential_id":"selected","branch":"delivery/task","base_branch":"main"}});
    let selected: ConfigurationChange =
        serde_json::from_value(json!({"publication":publication})).unwrap();
    let omitted: ConfigurationChange = serde_json::from_value(json!({"roles":[]})).unwrap();
    assert_eq!(
        merge_overrides(Some(&selected), &omitted)
            .unwrap()
            .publication,
        selected.publication
    );
    let clear: ConfigurationChange =
        serde_json::from_value(json!({"publication":{"destination":null}})).unwrap();
    assert!(
        merge_overrides(Some(&selected), &clear)
            .unwrap()
            .publication
            .as_ref()
            .unwrap()
            .destination
            .is_none()
    );
    for project in [json!(null), json!("project")] {
        let command = json!({"command_id":"save","project_id":project,"expected_revision":"1","changes":{"publication":publication}});
        assert_eq!(
            serde_json::from_value::<ConfigurationCommand>(command).is_ok(),
            !project.is_null()
        );
    }
}
