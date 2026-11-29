//! Pure metadata requirements; inventory authority and capacity admission remain with the service.
use crate::{factory::*, providers::AdapterError};
use ironloom_core::Counter;
use std::collections::BTreeSet;

/// Builds requirements from the exact selected installation-relative inventory records.
/// The caller must establish current verified inventory/manifest authority and exact file selection.
/// Only locally computed or publisher-verified sizes are measurements; catalog sizes are not.
/// Complete supported static facts establish compatibility only; they never qualify a backend
/// or establish memory fit. Missing static facts remain unknown.
/// No filesystem, engine, device, network or inference operation is performed.
pub fn from_metadata(
    request: &EngineLoadRequest,
    capabilities: &EngineCapabilities,
    model: &ModelCard,
    selected_weights: &[ModelFileMetadata],
) -> Result<EngineRequirements, AdapterError> {
    let mut paths = BTreeSet::new();
    if selected_weights.is_empty()
        || selected_weights
            .iter()
            .any(|file| !paths.insert(&file.path))
    {
        return Err(AdapterError::Unsupported);
    }
    let mut measured = Some(0_u64);
    for file in selected_weights {
        if matches!(
            file.checksum_provenance,
            FileChecksumProvenance::Computed | FileChecksumProvenance::PublisherVerified
        ) {
            if let (Some(total), Some(bytes)) = (measured, file.bytes) {
                measured = Some(
                    total
                        .checked_add(bytes.get())
                        .ok_or(AdapterError::Unsupported)?,
                );
            }
        } else {
            measured = None;
        }
    }
    let mut unsupported = Vec::new();
    let mut complete_static_facts = true;
    if request.selection.engine.as_ref() != Some(&capabilities.engine) {
        unsupported.push("selected engine identity differs from driver");
    }
    if request.selection.model_id != model.model_id
        || request.selection.revision.as_ref() != Some(&model.source.revision)
    {
        unsupported.push("selected model or revision differs from inventory metadata");
    }
    for (fact, supported, reason) in [
        (
            &model.format,
            &capabilities.formats,
            "known weight format is unsupported",
        ),
        (
            &model.architecture,
            &capabilities.architectures,
            "known architecture is unsupported",
        ),
        (
            &request.selection.quantization,
            &capabilities.quantizations,
            "selected quantization is unsupported",
        ),
    ] {
        match fact {
            Some(fact) if !supported.is_empty() => {
                if !supported.contains(fact) {
                    unsupported.push(reason);
                }
            }
            _ => complete_static_facts = false,
        }
    }
    match (&request.selection.quantization, &model.quantization) {
        (Some(selected), Some(actual)) => {
            if selected != actual {
                unsupported.push("selected quantization differs from inventory metadata");
            }
        }
        _ => complete_static_facts = false,
    }
    if model.context_tokens.is_none() || capabilities.max_context_tokens.is_none() {
        complete_static_facts = false;
    }
    if [model.context_tokens, capabilities.max_context_tokens]
        .into_iter()
        .flatten()
        .any(|bound| request.options.context_tokens > bound)
    {
        unsupported.push("requested context exceeds a known bound");
    }
    for (requested, support, reason) in [
        (
            request.options.draft.is_some(),
            &capabilities.draft_models,
            "requested draft is unsupported",
        ),
        (
            request.options.cache.is_some(),
            &capabilities.context_cache,
            "requested cache is unsupported",
        ),
        (
            request.options.concurrency.get() > 1,
            &capabilities.batching,
            "requested concurrency is unsupported",
        ),
        (
            request.selection.devices.len() > 1,
            &capabilities.multi_gpu,
            "requested multi-device placement is unsupported",
        ),
    ] {
        if requested {
            match support {
                CapabilitySupport::Unsupported => unsupported.push(reason),
                CapabilitySupport::Unknown => complete_static_facts = false,
                CapabilitySupport::Supported => {}
            }
        }
    }
    if request
        .options
        .accelerators
        .iter()
        .any(|id| !capabilities.accelerators.contains(id))
    {
        unsupported.push("requested accelerator is unsupported");
    }
    let compatibility = if !unsupported.is_empty() {
        Compatibility::Unsupported
    } else if complete_static_facts {
        Compatibility::Supported
    } else {
        Compatibility::Unknown
    };
    let reason = format!(
        "{}; selected context_tokens={}, concurrency={}; only measured selected weight bytes are known; draft, context/cache, runtime/concurrency and accelerator memory remain unknown; no fit or backend qualification",
        match compatibility {
            Compatibility::Supported =>
                "Static engine/model metadata compatibility is supported".into(),
            Compatibility::Unknown =>
                "Metadata does not establish complete static compatibility".into(),
            Compatibility::Unsupported => unsupported.join("; "),
        },
        request.options.context_tokens.get(),
        request.options.concurrency.get(),
    );
    EngineRequirements::new(EngineRequirementsData {
        compatibility,
        reason,
        target_weight_bytes: measured.map(Counter::new),
        draft_weight_bytes: None,
        cache_bytes: None,
        runtime_overhead_bytes: None,
        accelerator_bytes: None,
    })
    .map_err(|_| AdapterError::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::{ActorId, validation::decode};
    use serde_json::json;

    fn fixture() -> (EngineLoadRequest, EngineCapabilities, ModelCard) {
        let engine = json!({"name":"llama.cpp","version":"pinned","backend":"cpu","configuration_hash":"configured"});
        let capabilities = decode(&serde_json::to_vec(&json!({
            "engine":engine,"architectures":["llama"],"formats":["gguf"],"quantizations":["q4"],
            "streaming":true,"tools":true,"draft_models":"unsupported","context_cache":"unsupported",
            "batching":"unsupported","multi_gpu":"unsupported","accelerators":[],"max_context_tokens":"4096"
        })).unwrap()).unwrap();
        let request = decode(&serde_json::to_vec(&json!({
            "selection":{"profile_id":"profile","provider":"local","billing":"local_estimate","model_id":"model",
            "revision":"revision","checkpoint_hash":"manifest","engine":engine,"quantization":"q4",
            "devices":[{"device_id":"cpu","host_id":"host","hardware_key":"cpu","reconciled":true}]},
            "options":{"context_tokens":"512","concurrency":"1","accelerators":[]}
        })).unwrap()).unwrap();
        let model = decode(&serde_json::to_vec(&json!({
            "repository_id":"repository","model_id":"model",
            "source":{"publisher":"publisher","host":"host","repository_url":"https://example.com/model",
            "revision":"revision","access":"accessible"},"architecture":"llama","format":"gguf",
            "quantization":"q4","weight_bytes":"999999","context_tokens":"2048"
        })).unwrap()).unwrap();
        (request, capabilities, model)
    }
    #[test]
    fn explicit_total_allowance_never_fills_unknown_estimates_or_changes_compatibility() {
        let (request, capabilities, model) = fixture();
        let files = vec![measured("weights", 40)];
        let requirements = from_metadata(&request, &capabilities, &model, &files).unwrap();
        assert_eq!(requirements.total_bytes(), None);
        assert_eq!(requirements.reservation_bytes(None), None);
        assert_eq!(
            requirements.reservation_bytes(Some(Counter::new(80))),
            Some(Counter::new(80))
        );
        assert_eq!(requirements.reservation_bytes(Some(Counter::new(39))), None);
        assert_eq!(requirements.cache_bytes, None);
        assert_eq!(requirements.runtime_overhead_bytes, None);
        let mut selected = serde_json::to_value(&request).unwrap();
        selected["options"]["memory_allowance_bytes"] = json!("80");
        let selected: EngineLoadRequest = decode(&serde_json::to_vec(&selected).unwrap()).unwrap();
        assert_eq!(
            from_metadata(&selected, &capabilities, &model, &files).unwrap(),
            requirements
        );
        let mut invalid = serde_json::to_value(&selected).unwrap();
        invalid["options"]["memory_allowance_bytes"] = json!("0");
        assert!(decode::<EngineLoadRequest>(&serde_json::to_vec(&invalid).unwrap()).is_err());
    }
    fn file(
        path: &str,
        bytes: Option<u64>,
        provenance: FileChecksumProvenance,
    ) -> ModelFileMetadata {
        ModelFileMetadata::new(ModelFileMetadataData {
            path: path.into(),
            bytes: bytes.map(Counter::new),
            sha256: Some(ActorId::new("a".repeat(64)).unwrap()),
            checksum_provenance: provenance,
        })
        .unwrap()
    }
    fn measured(path: &str, bytes: u64) -> ModelFileMetadata {
        file(path, Some(bytes), FileChecksumProvenance::Computed)
    }
    #[test]
    fn sums_only_exact_selected_measured_files_without_inventing_memory_or_fit() {
        let (request, capabilities, model) = fixture();
        let before = request.clone();
        let files = [
            measured("first shard.gguf", 30),
            file(
                "second\nshard.gguf",
                Some(70),
                FileChecksumProvenance::PublisherVerified,
            ),
        ];
        let requirements = from_metadata(&request, &capabilities, &model, &files).unwrap();
        assert_eq!(requirements.target_weight_bytes, Some(Counter::new(100)));
        assert_eq!(requirements.compatibility, Compatibility::Supported);
        assert_eq!(requirements.draft_weight_bytes, None);
        assert_eq!(requirements.cache_bytes, None);
        assert_eq!(requirements.runtime_overhead_bytes, None);
        assert_eq!(requirements.accelerator_bytes, None);
        assert_eq!(requirements.total_bytes(), None);
        assert!(
            requirements
                .reason
                .contains("Static engine/model metadata compatibility is supported")
        );
        assert!(
            requirements
                .reason
                .contains("no fit or backend qualification")
        );
        assert_eq!(request, before);
        assert!(
            requirements
                .reason
                .contains("context_tokens=512, concurrency=1")
        );
    }
    #[test]
    fn catalog_or_missing_sizes_never_become_measured_weights() {
        let (request, capabilities, model) = fixture();
        for unmeasured in [
            file("catalog", Some(900), FileChecksumProvenance::Publisher),
            file("unknown", None, FileChecksumProvenance::Unknown),
        ] {
            for files in [
                vec![measured("checked", 30), unmeasured.clone()],
                vec![unmeasured.clone(), measured("checked", 30)],
            ] {
                let result = from_metadata(&request, &capabilities, &model, &files).unwrap();
                assert_eq!(result.target_weight_bytes, None);
                assert_eq!(result.compatibility, Compatibility::Supported);
                assert_eq!(result.total_bytes(), None);
            }
        }
    }
    #[test]
    fn missing_format_never_gets_inferred_from_extension() {
        let (request, capabilities, model) = fixture();
        let mut data = (*model).clone();
        data.format = None;
        data.architecture = None;
        let result = from_metadata(
            &request,
            &capabilities,
            &ModelCard::new(data).unwrap(),
            &[measured("looks.gguf", 30)],
        )
        .unwrap();
        assert_eq!(result.compatibility, Compatibility::Unknown);
        assert_eq!(result.target_weight_bytes, Some(Counter::new(30)));
    }
    #[test]
    fn known_metadata_mismatches_remain_visible_and_do_not_change_selection() {
        let (request, capabilities, model) = fixture();
        for field in ["format", "architecture", "quantization", "model_id"] {
            let mut value = serde_json::to_value(&model).unwrap();
            value[field] = "different".into();
            let changed = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
            let result =
                from_metadata(&request, &capabilities, &changed, &[measured("weight", 30)])
                    .unwrap();
            assert_eq!(result.compatibility, Compatibility::Unsupported, "{field}");
            assert_eq!(result.target_weight_bytes, Some(Counter::new(30)));
        }
    }
    #[test]
    fn selected_context_concurrency_and_accelerators_are_not_silently_reduced() {
        let (request, capabilities, model) = fixture();
        for (field, value) in [
            ("context_tokens", json!("8192")),
            ("concurrency", json!("2")),
            ("accelerators", json!(["other"])),
        ] {
            let mut changed = serde_json::to_value(&request).unwrap();
            changed["options"][field] = value;
            let changed = decode(&serde_json::to_vec(&changed).unwrap()).unwrap();
            let result =
                from_metadata(&changed, &capabilities, &model, &[measured("weight", 30)]).unwrap();
            assert_eq!(result.compatibility, Compatibility::Unsupported, "{field}");
            assert_eq!(result.total_bytes(), None);
        }
    }
    #[test]
    fn selected_draft_and_cache_never_reuse_declared_sizes_as_measured_overhead() {
        let (request, capabilities, model) = fixture();
        for (field, value) in [
            (
                "draft",
                json!({"model_id":"draft","revision":"rev","checkpoint_hash":"hash","weight_bytes":"123"}),
            ),
            (
                "cache",
                json!({"cache_id":"cache","conversation_id":"conversation","owner":"operator","capacity_bytes":"123"}),
            ),
        ] {
            let mut changed = serde_json::to_value(&request).unwrap();
            changed["options"][field] = value;
            let changed = decode(&serde_json::to_vec(&changed).unwrap()).unwrap();
            let result =
                from_metadata(&changed, &capabilities, &model, &[measured("weight", 30)]).unwrap();
            assert_eq!(result.compatibility, Compatibility::Unsupported, "{field}");
            assert_eq!(result.draft_weight_bytes, None);
            assert_eq!(result.cache_bytes, None);
        }
    }
    #[test]
    fn duplicate_empty_or_overflowing_selection_cannot_create_a_false_size() {
        let (request, capabilities, model) = fixture();
        for files in [
            vec![],
            vec![measured("same", 30), measured("same", 30)],
            vec![measured("first", u64::MAX), measured("second", 1)],
        ] {
            assert!(from_metadata(&request, &capabilities, &model, &files).is_err());
        }
    }
    #[test]
    fn missing_static_facts_remain_unknown_even_with_measured_weights() {
        let (request, capabilities, model) = fixture();
        let files = [measured("weight", 30)];
        for field in ["format", "architecture", "quantization", "context_tokens"] {
            let mut value = serde_json::to_value(&model).unwrap();
            value[field] = serde_json::Value::Null;
            let changed = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
            let result = from_metadata(&request, &capabilities, &changed, &files).unwrap();
            assert_eq!(
                result.compatibility,
                Compatibility::Unknown,
                "model.{field}"
            );
            assert_eq!(result.target_weight_bytes, Some(Counter::new(30)));
            assert_eq!(result.total_bytes(), None);
        }
        for field in [
            "formats",
            "architectures",
            "quantizations",
            "max_context_tokens",
        ] {
            let mut value = serde_json::to_value(&capabilities).unwrap();
            value[field] = if field == "max_context_tokens" {
                serde_json::Value::Null
            } else {
                json!([])
            };
            let changed = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
            let result = from_metadata(&request, &changed, &model, &files).unwrap();
            assert_eq!(
                result.compatibility,
                Compatibility::Unknown,
                "capabilities.{field}"
            );
        }
        let mut value = serde_json::to_value(&request).unwrap();
        value["selection"]["quantization"] = serde_json::Value::Null;
        let changed = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(
            from_metadata(&changed, &capabilities, &model, &files)
                .unwrap()
                .compatibility,
            Compatibility::Unknown
        );
    }
    #[test]
    fn requested_unknown_capability_is_not_promoted_by_known_format_metadata() {
        let (request, capabilities, model) = fixture();
        let mut request_data = (*request).clone();
        let mut options = (*request.options).clone();
        options.concurrency = Counter::new(2);
        request_data.options = EngineLoadOptions::new(options).unwrap();
        let request = EngineLoadRequest::new(request_data).unwrap();
        let mut data = (*capabilities).clone();
        data.batching = CapabilitySupport::Unknown;
        let result = from_metadata(
            &request,
            &EngineCapabilities::new(data).unwrap(),
            &model,
            &[measured("weight", 30)],
        )
        .unwrap();
        assert_eq!(result.compatibility, Compatibility::Unknown);
        assert_eq!(result.runtime_overhead_bytes, None);
        assert_eq!(result.total_bytes(), None);
    }
}
