//! Exact service-resolved device handles. No discovery, reservation or hardware qualification.
use super::runtime::Artifact;
use crate::{devices::native::NativeAddress, factory::EngineLoadRequest, providers::AdapterError};
const UUID_GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
const GPU_LAYERS: &str = "999";
pub(super) struct HelperPlacement {
    pub device: String,
    pub layers: &'static str,
    pub cuda_uuid: Option<String>,
}
pub(super) fn helper(
    request: &EngineLoadRequest,
    artifact: &Artifact,
) -> Result<HelperPlacement, AdapterError> {
    let backend = request
        .selection
        .engine
        .as_ref()
        .ok_or(AdapterError::Unsupported)?
        .backend
        .as_str();
    match (backend, artifact.native_device.as_ref()) {
        ("cpu", None) => Ok(HelperPlacement {
            device: "none".into(),
            layers: "0",
            cuda_uuid: None,
        }),
        ("cuda", Some(placement)) if cfg!(target_os = "linux") => {
            exact(request, placement)?;
            let NativeAddress::Cuda { uuid } = &placement.address else {
                return Err(AdapterError::Unsupported);
            };
            if !cuda_uuid(uuid) {
                return Err(AdapterError::Unsupported);
            }
            Ok(HelperPlacement {
                device: "CUDA0".into(),
                layers: GPU_LAYERS,
                cuda_uuid: Some(uuid.clone()),
            })
        }
        // The pinned helper initializes MTLCreateSystemDefaultDevice instead of enforcing
        // the reserved registry ID. Even a cached system-default flag can become stale.
        ("metal", _) => Err(AdapterError::Unsupported),
        _ => Err(AdapterError::Unsupported),
    }
}
pub(super) fn exact(
    request: &EngineLoadRequest,
    placement: &super::runtime::NativePlacement,
) -> Result<(), AdapterError> {
    if request.selection.devices.len() != 1
        || !placement.device.reconciled
        || request.selection.devices[0] != placement.device
    {
        return Err(AdapterError::Unsupported);
    }
    Ok(())
}
fn cuda_uuid(value: &str) -> bool {
    let Some(value) = value
        .strip_prefix("GPU-")
        .or_else(|| value.strip_prefix("MIG-"))
    else {
        return false;
    };
    let groups = value.split('-').collect::<Vec<_>>();
    groups.len() == UUID_GROUPS.len()
        && groups.iter().zip(UUID_GROUPS).all(|(group, length)| {
            group.len() == length && group.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metal_system_default_hint_never_authorizes_unbound_helper_allocation() {
        use ironloom_core::validation::decode;
        use serde_json::json;
        let request: EngineLoadRequest = decode(&serde_json::to_vec(&json!({
            "selection": {"profile_id":"profile","provider":"local","billing":"local_estimate","model_id":"model","revision":"pinned","checkpoint_hash":"verified",
                "engine":{"name":"llama.cpp","version":super::super::llama::REVISION,"backend":"metal","configuration_hash":"fixture"},
                "devices":[{"device_id":"gpu","host_id":"host","hardware_key":"registry-7","reconciled":true}]},
            "options":{"context_tokens":"512","concurrency":"1","accelerators":[]}
        })).unwrap()).unwrap();
        let artifact = Artifact {
            root: std::path::PathBuf::from("/unused"),
            weights: vec!["fixture.gguf".into()],
            selected_files: vec![],
            tokenizer: None,
            template: None,
            native_device: Some(super::super::runtime::NativePlacement {
                device: request.selection.devices[0].clone(),
                address: NativeAddress::Metal {
                    registry_id: ironloom_core::Counter::new(7),
                    ordinal: ironloom_core::Counter::new(0),
                    system_default: true,
                },
            }),
            requirements: decode(br#"{"compatibility":"supported","reason":"fixture"}"#).unwrap(),
            tools: crate::factory::CapabilitySupport::Unsupported,
            reasoning_efforts: None,
        };
        assert!(matches!(
            helper(&request, &artifact),
            Err(AdapterError::Unsupported)
        ));
    }
    #[test]
    fn cuda_visibility_requires_one_stable_uuid_and_never_ordinal_or_multiple_devices() {
        assert!(cuda_uuid("GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        assert!(cuda_uuid("MIG-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        for bad in [
            "0",
            "GPU-short",
            "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee,1",
            "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeeZ",
        ] {
            assert!(!cuda_uuid(bad));
        }
    }
}
