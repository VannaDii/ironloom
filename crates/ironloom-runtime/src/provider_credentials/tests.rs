use super::*;
use ironloom_models::factory::{InferenceRequestData, ModelSelection, ModelSelectionData};
use serde_json::json;

fn request() -> InferenceRequest {
    serde_json::from_value(json!({
        "inference_id":"inference","assignment_id":"assignment","worker_id":"worker","turn_id":"turn","item_id":"item",
        "selection":{"profile_id":"profile","provider":"provider","billing":"api_key","model_id":"model","revision":null,
            "quantization":null,"checkpoint_hash":null,"engine":null,"credential_id":"selected-secret","reasoning_effort":null,"devices":[]},
        "controls":{"max_output_tokens":"16","max_duration_ms":"1000","repetition_window":"16"},
        "engine_options":null,"messages":[{"role":"user","text":"inert fixture","tool_calls":[],"tool_result":null}],"tools":[]
    })).unwrap()
}
fn endpoint() -> ProviderEndpoint {
    serde_json::from_value(json!({"provider":"provider","base":"https://provider.invalid/v1/","dialect":"responses",
        "billing":"api_key","streaming":true,"tools":false,"stream_usage":true,"reasoning_efforts":[]})).unwrap()
}
#[test]
fn changed_request_cannot_borrow_original_assignment_worker_or_credential_authority() {
    let original = request();
    same_request(&original, &original).unwrap();
    let encoded = serde_json::to_value(&original).unwrap();
    for (pointer, value) in [
        ("/inference_id", json!("another-inference")),
        ("/assignment_id", json!("another-assignment")),
        ("/worker_id", json!("another-worker")),
        ("/selection/credential_id", json!("another-secret")),
        ("/messages/0/text", json!("different instructions")),
    ] {
        let mut altered = encoded.clone();
        *altered.pointer_mut(pointer).unwrap() = value;
        let altered: InferenceRequest = serde_json::from_value(altered).unwrap();
        assert_eq!(
            same_request(&original, &altered),
            Err(AdapterError::Interrupted)
        );
    }
}
#[test]
fn only_explicit_matching_api_key_reference_is_supported_without_fallback() {
    let endpoint = endpoint();
    let request = request();
    validate_binding(&endpoint, &request).unwrap();
    let missing = InferenceRequest::new(InferenceRequestData {
        selection: ModelSelection::new(ModelSelectionData {
            credential_id: None,
            ..(*request.selection).clone()
        })
        .unwrap(),
        ..(*request).clone()
    })
    .unwrap();
    assert_eq!(
        validate_binding(&endpoint, &missing),
        Err(AdapterError::Unavailable)
    );
    let mut other = serde_json::to_value(&endpoint).unwrap();
    other["provider"] = json!("other-provider");
    assert_eq!(
        validate_binding(&serde_json::from_value(other).unwrap(), &request),
        Err(AdapterError::Unsupported)
    );
}
#[test]
fn account_requires_exact_billing_endpoint_and_local_never_borrows_remote_credentials() {
    let request = request();
    let endpoint = endpoint();
    let mut account_endpoint = serde_json::to_value(&endpoint).unwrap();
    account_endpoint["billing"] = json!("account");
    account_endpoint["base"] = json!("https://chatgpt.com/backend-api/codex/");
    let account_endpoint: ProviderEndpoint = serde_json::from_value(account_endpoint).unwrap();
    let account = InferenceRequest::new(InferenceRequestData {
        selection: ModelSelection::new(ModelSelectionData {
            billing: BillingMode::Account,
            ..(*request.selection).clone()
        })
        .unwrap(),
        ..(*request).clone()
    })
    .unwrap();
    validate_binding(&account_endpoint, &account).unwrap();
    assert_eq!(
        validate_binding(&account_endpoint, &request),
        Err(AdapterError::Unsupported)
    );
    for (field, value) in [
        ("base", json!("https://api.openai.com/v1/")),
        ("dialect", json!("chat_completions")),
        ("streaming", json!(false)),
    ] {
        let mut invalid = serde_json::to_value(&account_endpoint).unwrap();
        invalid[field] = value;
        assert!(serde_json::from_value::<ProviderEndpoint>(invalid).is_err());
    }
    assert_eq!(
        validate_binding(&endpoint, &account),
        Err(AdapterError::Unsupported)
    );
    let mut local = serde_json::to_value(&request).unwrap();
    local["selection"]["billing"] = json!("local_estimate");
    local["selection"]["engine"] = json!({"name":"fixture","version":"pinned","backend":"cpu","configuration_hash":"configuration"});
    local["selection"]["revision"] = json!("pinned");
    local["selection"]["checkpoint_hash"] = json!("manifest");
    local["selection"]["devices"] = json!([{"device_id":"fixture-cpu","host_id":"fixture-host","parent_id":null,
        "hardware_key":"fixture-cpu","reconciled":true}]);
    let local: InferenceRequest = serde_json::from_value(local).unwrap();
    assert_eq!(
        validate_binding(&endpoint, &local),
        Err(AdapterError::Unsupported)
    );
}
