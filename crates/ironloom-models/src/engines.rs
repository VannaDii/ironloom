//! Local engine port. Admission, reservations and LRU decisions belong to service policy.
use crate::{
    factory::{
        EngineCapabilities, EngineLoadRequest, EngineObservation, EngineRequirements, Residency,
    },
    providers::{AdapterError, Provider},
};
use ironloom_core::{BoxFuture, Counter, ResidentModelId};
use ironloom_policy::factory::ResourceReservation;
/// Embedded or managed-helper lifecycle; no alternative execution channel.
pub trait Engine: Provider {
    /// Estimates target/draft/cache/context/accelerator requirements from metadata, without loading,
    /// warm-up or inference. Unknown/unsupported features remain explicit in the result.
    fn requirements(
        &self,
        request: EngineLoadRequest,
    ) -> BoxFuture<'_, Result<EngineRequirements, AdapterError>>;
    /// Observes engine/helper generation, requests, residents and canonical device pressure.
    /// Failure or lease expiry alone never frees central reservations.
    fn status(&self) -> BoxFuture<'_, Result<EngineObservation, AdapterError>>;
    /// Requests service-authorized restart only for the expected current generation. Reconcile
    /// existing requests/owned execution before reclaiming capacity; do not kill unrelated work.
    fn restart(
        &self,
        expected_generation: Counter,
    ) -> BoxFuture<'_, Result<EngineObservation, AdapterError>>;
    /// Returns static capabilities without loading, warm-up or inference probing.
    fn capabilities(&self) -> EngineCapabilities;
    /// Loads/reuses exact weights after central atomic reservation, including drafts/caches.
    fn load(
        &self,
        request: EngineLoadRequest,
        reservations: Vec<ResourceReservation>,
    ) -> BoxFuture<'_, Result<Residency, AdapterError>>;
    /// Unloads idle weights only after service authorization; never deletes downloaded files.
    fn unload(&self, resident: ResidentModelId) -> BoxFuture<'_, Result<(), AdapterError>>;
    /// Observes resource use; restart/failure must reconcile active requests before reclaiming.
    fn observe(&self, resident: ResidentModelId) -> BoxFuture<'_, Result<Residency, AdapterError>>;
}

/// Shared embedded/helper lifecycle; central policy remains the only admission/LRU authority.
pub mod runtime;

/// Service-owned private llama.cpp helper integration.
pub mod llama;

/// Embedded mistral.rs integration with an isolated private runner.
#[cfg(feature = "embedded-mistral")]
pub mod mistral;

mod gguf;

mod placement;

const CPU_BACKEND: &str = "cpu";
const METAL_BACKEND: &str = "metal";

/// Metadata-only requirements from exact selected verified inventory files.
pub mod requirements;

/// Exact compiled template-interpreter identities without capability probing.
pub mod templates;

/// Pure pinned llama.cpp properties normalization for an exact verified template source.
pub mod llama_props;

mod llama_connection;
mod llama_output;

/// Returns the pinned embedded revision only when that existing feature was actually compiled.
/// This reads no model metadata, creates no SDK worker and enables no feature.
pub fn compiled_mistral_revision() -> Option<&'static str> {
    #[cfg(feature = "embedded-mistral")]
    {
        Some(mistral::REVISION)
    }
    #[cfg(not(feature = "embedded-mistral"))]
    {
        None
    }
}

/// Constructs the existing inert embedded adapter only when present in this build.
/// Exact capability declarations remain trusted installation input, not operator/browser metadata.
pub fn compiled_mistral_driver(
    capabilities: EngineCapabilities,
) -> Result<std::sync::Arc<dyn runtime::Driver>, AdapterError> {
    #[cfg(feature = "embedded-mistral")]
    {
        Ok(std::sync::Arc::new(mistral::MistralDriver::new(
            capabilities,
        )?))
    }
    #[cfg(not(feature = "embedded-mistral"))]
    {
        let _ = capabilities;
        Err(AdapterError::Unsupported)
    }
}

/// Returns conservative facts of the existing compiled CPU profile, without SDK initialization.
/// Unknown architecture/quantization support stays undeclared; these facts cannot qualify a load.
pub fn compiled_mistral_capabilities() -> Result<Option<EngineCapabilities>, AdapterError> {
    compiled_mistral_profile(CPU_BACKEND)
}

/// Returns the distinct conservative Metal profile only for a compiled macOS SDK backend.
/// This is a build fact, not device discovery, pressure, runtime registration or load qualification.
pub fn compiled_mistral_metal_capabilities() -> Result<Option<EngineCapabilities>, AdapterError> {
    if !cfg!(all(target_os = "macos", feature = "embedded-mistral")) {
        return Ok(None);
    }
    compiled_mistral_profile(METAL_BACKEND)
}

fn compiled_mistral_profile(backend: &str) -> Result<Option<EngineCapabilities>, AdapterError> {
    use crate::factory::{
        CapabilitySupport, EngineCapabilitiesData, EngineIdentity, EngineIdentityData,
    };
    use ironloom_core::ActorId;
    use sha2::{Digest, Sha256};
    let Some(revision) = compiled_mistral_revision() else {
        return Ok(None);
    };
    let id = |text: &str| ActorId::new(text).map_err(|_| AdapterError::Unsupported);
    // Every bit here is fixed by this adapter profile, not environment/model/browser metadata.
    let fingerprint = hex::encode(Sha256::digest(format!(
        "{revision}:{backend}:safetensors:streaming:conservative-v1"
    )));
    let engine = EngineIdentity::new(EngineIdentityData {
        name: id("mistral.rs")?,
        version: id(revision)?,
        backend: id(backend)?,
        configuration_hash: id(&fingerprint)?,
    })
    .map_err(|_| AdapterError::Unsupported)?;
    EngineCapabilities::new(EngineCapabilitiesData {
        engine,
        architectures: vec![],
        formats: vec![id("safetensors")?],
        quantizations: vec![],
        streaming: true,
        tools: false,
        draft_models: CapabilitySupport::Unknown,
        context_cache: CapabilitySupport::Unknown,
        batching: CapabilitySupport::Unknown,
        multi_gpu: CapabilitySupport::Unsupported,
        accelerators: vec![],
        max_context_tokens: None,
    })
    .map(Some)
    .map_err(|_| AdapterError::Unsupported)
}

#[cfg(test)]
mod compiled_tests {
    use super::*;
    #[test]
    fn metal_profile_requires_the_actual_compiled_target_and_stays_conservative() {
        let metal = compiled_mistral_metal_capabilities().unwrap();
        assert_eq!(
            metal.is_some(),
            cfg!(all(target_os = "macos", feature = "embedded-mistral"))
        );
        if let Some(cpu) = compiled_mistral_capabilities().unwrap() {
            // Exercise the same pure profile construction even on a CPU-only test host;
            // the public getter above must still withhold uncompiled Metal availability.
            let profile = compiled_mistral_profile(METAL_BACKEND).unwrap().unwrap();
            assert_eq!(profile.engine.backend.as_str(), METAL_BACKEND);
            assert_ne!(
                profile.engine.configuration_hash,
                cpu.engine.configuration_hash
            );
            assert!(profile.architectures.is_empty() && profile.quantizations.is_empty());
            assert!(profile.max_context_tokens.is_none() && profile.accelerators.is_empty());
            assert_eq!(
                profile.multi_gpu,
                crate::factory::CapabilitySupport::Unsupported
            );
            if let Some(metal) = metal {
                assert_eq!(metal, profile);
                assert_eq!(
                    compiled_mistral_driver(metal.clone())
                        .unwrap()
                        .capabilities(),
                    metal
                );
            }
        }
    }
    #[test]
    fn compiled_profile_is_inert_exact_and_does_not_claim_unknown_support() {
        let capabilities = compiled_mistral_capabilities().unwrap();
        assert_eq!(capabilities.is_some(), cfg!(feature = "embedded-mistral"));
        if let Some(capabilities) = capabilities {
            assert_eq!(
                capabilities.engine.version.as_str(),
                compiled_mistral_revision().unwrap()
            );
            assert_eq!(capabilities.engine.backend.as_str(), "cpu");
            assert_eq!(
                capabilities
                    .formats
                    .iter()
                    .map(|value| value.as_str())
                    .collect::<Vec<_>>(),
                vec!["safetensors"]
            );
            assert!(capabilities.architectures.is_empty());
            assert!(capabilities.quantizations.is_empty());
            assert!(capabilities.max_context_tokens.is_none());
            assert!(!capabilities.tools);
            assert_eq!(
                capabilities,
                compiled_mistral_capabilities().unwrap().unwrap()
            );
            let driver = compiled_mistral_driver(capabilities.clone()).unwrap();
            assert_eq!(driver.capabilities(), capabilities);
        }
    }
}
