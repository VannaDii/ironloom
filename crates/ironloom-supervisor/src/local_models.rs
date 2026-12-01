//! Pure exact local-model selection; service authority supplies verified inventory and placement.
use ironloom_config::factory::{ModelProfileConfiguration, RoleConfiguration};
use ironloom_core::{ActorId, validation::ValidationErrors};
use ironloom_models::factory::{
    DeviceIdentity, EngineLoadRequest, EngineLoadRequestData, ModelCard, ModelSelection,
    ModelSelectionData,
};

/// Copies one explicit role/profile binding into an exact local load request.
/// The service must first establish current inventory/manifest integrity, source access and canonical
/// device facts. This function grants no authority, chooses no device and performs no I/O.
/// Both profile placement and optional role restrictions apply to every supplied device; missing
/// configuration fails rather than selecting another model, engine, inventory, placement or option.
pub fn selection(
    role: &RoleConfiguration,
    profile: &ModelProfileConfiguration,
    inventory_id: &ActorId,
    model: &ModelCard,
    manifest_hash: &ActorId,
    devices: &[DeviceIdentity],
) -> Result<EngineLoadRequest, ValidationErrors> {
    if !role.enabled || role.model_profile_id.as_ref() != Some(&profile.profile_id) {
        return Err(ValidationErrors::field(
            "model_profile_id",
            "configured_profile_required",
        ));
    }
    let engine = profile
        .engine
        .as_ref()
        .ok_or_else(|| ValidationErrors::field("engine", "local_engine_required"))?;
    let binding = profile
        .local_binding
        .as_ref()
        .ok_or_else(|| ValidationErrors::field("local_binding", "explicit_binding_required"))?;
    if &binding.inventory_id != inventory_id {
        return Err(ValidationErrors::field(
            "local_binding.inventory_id",
            "exact_inventory_required",
        ));
    }
    if profile.model_id != model.model_id {
        return Err(ValidationErrors::field(
            "model_id",
            "exact_inventory_model_required",
        ));
    }
    if profile.device_bindings.is_empty() || devices.is_empty() {
        return Err(ValidationErrors::field(
            "devices",
            "explicit_placement_required",
        ));
    }
    let permitted = ironloom_config::team::permitted_devices(profile, Some(role), &[], devices);
    if devices
        .iter()
        .any(|device| !permitted.contains(&device.device_id))
    {
        return Err(ValidationErrors::field(
            "devices",
            "configured_placement_required",
        ));
    }
    let selection = ModelSelection::new(ModelSelectionData {
        profile_id: profile.profile_id.clone(),
        provider: profile.provider.clone(),
        billing: profile.billing.clone(),
        model_id: profile.model_id.clone(),
        revision: Some(model.source.revision.clone()),
        quantization: model.quantization.clone(),
        checkpoint_hash: Some(manifest_hash.clone()),
        engine: Some(engine.clone()),
        credential_id: profile.credential_id.clone(),
        reasoning_effort: role.reasoning_effort.clone(),
        devices: devices.to_vec(),
    })?;
    EngineLoadRequest::new(EngineLoadRequestData {
        selection,
        options: binding.options.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::{DeviceId, validation::decode};
    use serde_json::{Value, json};
    fn fixture() -> (
        RoleConfiguration,
        ModelProfileConfiguration,
        ModelCard,
        Vec<DeviceIdentity>,
    ) {
        let role = decode(&serde_json::to_vec(&json!({"name":"Fixture worker","role_id":"implementor","enabled":true,"model_profile_id":"profile","reasoning_applicable":true,"reasoning_effort":"high","device_bindings":["selected"],"instructions_id":"instructions"})).unwrap()).unwrap();
        let profile = decode(&serde_json::to_vec(&json!({"profile_id":"profile","provider":"explicit-provider","model_id":"model","generation_controls":{"max_output_tokens":"100","max_duration_ms":"1000","repetition_window":"10"},"credential_id":"explicit-credential","billing":"local_estimate","engine":{"name":"explicit-engine","version":"pinned","backend":"explicit-backend","configuration_hash":"configured"},"device_bindings":["selected","other"],"local_binding":{"inventory_id":"inventory","weights":["one shard","two\nshard"],"tokenizer":"tokenizer","template":"template","options":{"context_tokens":"8192","concurrency":"2","accelerators":["explicit-accelerator"],"draft":{"model_id":"draft","revision":"draft-rev","checkpoint_hash":"draft-hash","weight_bytes":"123"},"cache":{"cache_id":"cache","conversation_id":"conversation","owner":"operator","capacity_bytes":"456"}}}})).unwrap()).unwrap();
        let model = decode(&serde_json::to_vec(&json!({"repository_id":"repository","model_id":"model","source":{"publisher":"publisher","host":"host","repository_url":"https://example.com/model","revision":"exact-revision","access":"accessible"},"quantization":"q4"})).unwrap()).unwrap();
        let devices = vec![decode(&serde_json::to_vec(&json!({"device_id":"selected","host_id":"physical-host","hardware_key":"physical-identity","reconciled":true})).unwrap()).unwrap()];
        (role, profile, model, devices)
    }
    fn selected(
        role: &RoleConfiguration,
        profile: &ModelProfileConfiguration,
        model: &ModelCard,
        devices: &[DeviceIdentity],
    ) -> Result<EngineLoadRequest, ValidationErrors> {
        selection(
            role,
            profile,
            &ActorId::new("inventory").unwrap(),
            model,
            &ActorId::new("verified-manifest").unwrap(),
            devices,
        )
    }
    #[test]
    fn exact_binding_controls_and_provenance_are_preserved_without_substitution() {
        let (role, profile, model, devices) = fixture();
        let result = selected(&role, &profile, &model, &devices).unwrap();
        assert_eq!(
            result.options,
            profile.local_binding.as_ref().unwrap().options
        );
        assert_eq!(result.selection.engine, profile.engine);
        assert_eq!(result.selection.profile_id, profile.profile_id);
        assert_eq!(result.selection.provider, profile.provider);
        assert_eq!(result.selection.billing, profile.billing);
        assert_eq!(result.selection.credential_id, profile.credential_id);
        assert_eq!(result.selection.reasoning_effort, role.reasoning_effort);
        assert_eq!(result.selection.devices, devices);
        assert_eq!(
            result.selection.revision.as_ref(),
            Some(&model.source.revision)
        );
        assert_eq!(result.selection.quantization, model.quantization);
        assert_eq!(
            result.selection.checkpoint_hash.as_ref().unwrap().as_str(),
            "verified-manifest"
        );
    }
    #[test]
    fn missing_or_foreign_configuration_never_borrows_another_profile_or_inventory() {
        let (role, profile, model, devices) = fixture();
        for field in ["enabled", "model_profile_id"] {
            let mut value = serde_json::to_value(&role).unwrap();
            value[field] = if field == "enabled" {
                json!(false)
            } else {
                json!("other")
            };
            let changed = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(
                selected(&changed, &profile, &model, &devices).is_err(),
                "{field}"
            );
        }
        for field in ["local_binding", "model_id"] {
            let mut value = serde_json::to_value(&profile).unwrap();
            value[field] = if field == "local_binding" {
                Value::Null
            } else {
                json!("other")
            };
            let changed = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(
                selected(&role, &changed, &model, &devices).is_err(),
                "{field}"
            );
        }
        let mut remote = serde_json::to_value(&profile).unwrap();
        remote["engine"] = Value::Null;
        remote["local_binding"] = Value::Null;
        remote["device_bindings"] = json!([]);
        remote["billing"] = json!("api_key");
        let remote = decode(&serde_json::to_vec(&remote).unwrap()).unwrap();
        assert!(selected(&role, &remote, &model, &devices).is_err());
        assert!(
            selection(
                &role,
                &profile,
                &ActorId::new("foreign").unwrap(),
                &model,
                &ActorId::new("manifest").unwrap(),
                &devices
            )
            .is_err()
        );
    }
    #[test]
    fn both_role_and_profile_placement_constraints_apply_without_defaulting() {
        let (role, profile, model, devices) = fixture();
        let mut restricted = (*role).clone();
        restricted.device_bindings = vec![DeviceId::new("other").unwrap()];
        assert!(
            selected(
                &RoleConfiguration::new(restricted.clone()).unwrap(),
                &profile,
                &model,
                &devices
            )
            .is_err()
        );
        restricted.device_bindings.clear();
        assert!(
            selected(
                &RoleConfiguration::new(restricted).unwrap(),
                &profile,
                &model,
                &devices
            )
            .is_ok()
        );
        let mut changed = (*profile).clone();
        changed.device_bindings = vec![DeviceId::new("other").unwrap()];
        assert!(
            selected(
                &role,
                &ModelProfileConfiguration::new(changed.clone()).unwrap(),
                &model,
                &devices
            )
            .is_err()
        );
        changed.device_bindings.clear();
        assert!(
            selected(
                &role,
                &ModelProfileConfiguration::new(changed).unwrap(),
                &model,
                &devices
            )
            .is_err()
        );
        assert!(selected(&role, &profile, &model, &[]).is_err());
    }
    #[test]
    fn unresolved_duplicate_or_parent_overlapping_devices_cannot_become_a_selection() {
        let (mut role, mut profile, model, devices) = fixture();
        let mut unresolved = (*devices[0]).clone();
        unresolved.reconciled = false;
        assert!(
            selected(
                &role,
                &profile,
                &model,
                &[DeviceIdentity::new(unresolved).unwrap()]
            )
            .is_err()
        );
        assert!(
            selected(
                &role,
                &profile,
                &model,
                &[devices[0].clone(), devices[0].clone()]
            )
            .is_err()
        );
        let mut child = (*devices[0]).clone();
        child.device_id = DeviceId::new("partition").unwrap();
        child.parent_id = Some(devices[0].device_id.clone());
        let mut role_data = (*role).clone();
        role_data.device_bindings.push(child.device_id.clone());
        role = RoleConfiguration::new(role_data).unwrap();
        let mut profile_data = (*profile).clone();
        profile_data.device_bindings.push(child.device_id.clone());
        profile = ModelProfileConfiguration::new(profile_data).unwrap();
        assert!(
            selected(
                &role,
                &profile,
                &model,
                &[devices[0].clone(), DeviceIdentity::new(child).unwrap()]
            )
            .is_err()
        );
    }
}
