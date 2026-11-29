//! Exact-template metadata contracts remain validated without executing a template or model.
use ironloom_core::{ActorId, validation::decode};
use ironloom_models::factory::{
    ModelCard, SourcePage, TemplateCapabilities, TemplateCapabilitiesData,
};
use serde_json::{Value, json};

fn facts() -> Value {
    json!({"template_sha256":"aB".repeat(32),"engine":{"name":"scripted","version":"pinned","backend":"cpu","configuration_hash":"fixture"},"interpreter":"jinja-build","tools":"supported","reasoning_efforts":null})
}

#[test]
fn constructors_and_direct_serde_enforce_digest_and_unique_efforts() {
    let original: TemplateCapabilities = serde_json::from_value(facts()).unwrap();
    assert!(original.reasoning_efforts.is_none());
    let mut draft = (*original).clone();
    draft.template_sha256 = ActorId::new("not-a-digest").unwrap();
    assert_eq!(
        TemplateCapabilities::new(draft).unwrap_err().fields[0].code,
        "invalid_sha256"
    );
    let mut draft = (*original).clone();
    draft.reasoning_efforts = Some(vec![ActorId::new("high").unwrap(); 2]);
    assert_eq!(
        TemplateCapabilities::new(draft).unwrap_err().fields[0].code,
        "duplicate_effort"
    );
    for field in ["template_sha256", "reasoning_efforts"] {
        let mut invalid = facts();
        invalid[field] = if field == "template_sha256" {
            json!("not-a-digest")
        } else {
            json!(["high", "high"])
        };
        assert!(serde_json::from_value::<TemplateCapabilities>(invalid.clone()).is_err());
        let data: TemplateCapabilitiesData = serde_json::from_value(invalid).unwrap();
        assert!(TemplateCapabilities::new(data).is_err());
    }
    let mut known_none = (*original).clone();
    known_none.reasoning_efforts = Some(vec![]);
    let known_none = TemplateCapabilities::new(known_none).unwrap();
    assert_ne!(known_none, original);
    assert_eq!(
        serde_json::to_value(&known_none).unwrap()["reasoning_efforts"],
        json!([])
    );
}

#[test]
fn nested_card_and_source_decoding_reject_invalid_facts_without_echoing_content() {
    let card = json!({"repository_id":"publisher/model","model_id":"model","source":{"publisher":"publisher","host":"huggingface","repository_url":"https://huggingface.co/publisher/model","revision":"pinned","access":"accessible"},"template_capabilities":facts()});
    let valid: ModelCard = serde_json::from_value(card.clone()).unwrap();
    assert_eq!(
        valid
            .template_capabilities
            .as_ref()
            .unwrap()
            .engine
            .version
            .as_str(),
        "pinned"
    );
    let mut invalid = card;
    invalid["template_capabilities"]["template_sha256"] = json!("private-submitted-content");
    assert!(serde_json::from_value::<ModelCard>(invalid.clone()).is_err());
    let page = json!({"models":[invalid],"next_after":null});
    let error = decode::<SourcePage>(&serde_json::to_vec(&page).unwrap()).unwrap_err();
    assert_eq!(
        error.fields[0].field,
        "models.0.template_capabilities.template_sha256"
    );
    assert!(!error.to_string().contains("private-submitted-content"));
}
