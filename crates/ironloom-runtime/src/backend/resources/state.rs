//! Validated current resource catalog and exact original local-load provenance.
use super::*;
use ironloom_core::validation::{Validate, Validated};
use schemars::JsonSchema;

/// Validated current resource payload; direct decoding uses the same construction checks.
pub(super) type ResourceCatalog = Validated<ResourceCatalogData>;
/// Current resource ledger with immutable per-resident selection provenance.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ResourceCatalogData {
    /// Current validated capacity and exact execution ownership.
    pub ledger: ResourceLedger,
    /// Original selection provenance, retained alongside stopped residency tombstones.
    pub loads: Vec<LoadRecord>,
}
/// Original nonsecret local-load provenance needed to reconcile execution after caller loss.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct LoadRecord {
    /// Original centrally issued resident identity.
    pub resident_id: ironloom_core::ResidentModelId,
    /// Original exact load request; later callers receive separate authority bindings.
    pub load: EngineLoadRequest,
    /// Verified inventory selected at admission.
    pub inventory_id: ActorId,
    /// Exact selected installation-relative weight paths.
    pub weights: Vec<String>,
    /// Explicit selected installation-relative tokenizer.
    pub tokenizer: Option<String>,
    /// Explicit selected installation-relative template.
    pub template: Option<String>,
    /// Effective configuration revision namespace at original admission.
    pub configuration_binding: ActorId,
    /// Original human/source-account credential revision namespace.
    pub source_binding: ActorId,
    /// Original authorizing human, distinct from later authorized weight reuse.
    pub operator_id: OperatorId,
    /// Original nonsecret database session reference.
    pub session_id: ActorId,
    /// Actual claimed assignment which admitted this load.
    pub assignment_id: AssignmentId,
    /// Actual originally delegated role worker.
    pub worker_id: WorkerId,
    /// Explicit configured role at original admission.
    pub role_id: ActorId,
    /// Original assignment claim generation, separate from the residency generation.
    pub dispatch_fence: Counter,
}
impl Validate for ResourceCatalogData {
    fn validate(&self) -> Result<(), ValidationErrors> {
        self.ledger.validate()?;
        if self.loads.len() != self.ledger.residents.len() {
            return Err(invalid_catalog());
        }
        let mut ids = BTreeSet::new();
        for load in &self.loads {
            if !ids.insert(&load.resident_id)
                || load.dispatch_fence.get() == 0
                || load.weights.is_empty()
                || load.weights.iter().collect::<BTreeSet<_>>().len() != load.weights.len()
            {
                return Err(invalid_catalog());
            }
            for path in load
                .weights
                .iter()
                .chain(load.tokenizer.iter())
                .chain(load.template.iter())
            {
                ironloom_models::factory::validate_model_file_path("load.files", path)?;
            }
            let resident = self
                .ledger
                .residents
                .iter()
                .find(|resident| resident.resident_id == load.resident_id)
                .ok_or_else(invalid_catalog)?;
            if resident.key != load.key()? {
                return Err(invalid_catalog());
            }
        }
        Ok(())
    }
}
impl LoadRecord {
    /// Returns this original selection's reusable weights identity.
    pub fn key(&self) -> Result<ActorId, ValidationErrors> {
        Self::selection_key(
            &self.load,
            &self.inventory_id,
            &self.weights,
            &self.tokenizer,
            &self.template,
        )
    }
    /// Computes reusable weights identity, independent from separately checked caller authority.
    pub fn selection_key(
        load: &EngineLoadRequest,
        inventory: &ActorId,
        weights: &[String],
        tokenizer: &Option<String>,
        template: &Option<String>,
    ) -> Result<ActorId, ValidationErrors> {
        use sha2::{Digest, Sha256};
        // Request/session/profile/effort are deliberately excluded from reusable weights identity.
        // Exact selected files, options and canonical placement remain part of the key.
        let selection = &load.selection;
        let encoded = serde_json::to_vec(&(
            inventory,
            weights,
            tokenizer,
            template,
            &selection.model_id,
            &selection.revision,
            &selection.quantization,
            &selection.checkpoint_hash,
            &selection.engine,
            &selection.devices,
            &load.options,
        ))
        .map_err(|_| invalid_catalog())?;
        ActorId::new(hex::encode(Sha256::digest(encoded))).map_err(|_| invalid_catalog())
    }
}
fn invalid_catalog() -> ValidationErrors {
    ValidationErrors::field("resources", "invalid_resource_catalog")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::validation::decode;
    use serde_json::json;

    fn request() -> EngineLoadRequest {
        decode(&serde_json::to_vec(&json!({
            "selection": {"profile_id":"profile", "provider":"provider", "billing":"local_estimate",
                "model_id":"model", "revision":"revision", "quantization":"q4", "checkpoint_hash":"manifest",
                "engine":{"name":"engine","version":"pinned","backend":"backend","configuration_hash":"configuration"},
                "credential_id":"credential", "reasoning_effort":"high",
                "devices":[{"device_id":"pool","host_id":"host","hardware_key":"hardware","reconciled":true}]},
            "options":{"context_tokens":"4096","concurrency":"1","accelerators":[]}
        })).unwrap()).unwrap()
    }
    fn key(request: &EngineLoadRequest) -> ActorId {
        LoadRecord::selection_key(
            request,
            &ActorId::new("inventory").unwrap(),
            &["weights".to_owned()],
            &Some("tokenizer".to_owned()),
            &None,
        )
        .unwrap()
    }
    #[test]
    fn reusable_weights_do_not_borrow_profile_authority_or_share_cache_identity() {
        let original = request();
        let expected = key(&original);
        let mut caller = serde_json::to_value(&original).unwrap();
        caller["selection"]["profile_id"] = json!("different-profile");
        caller["selection"]["reasoning_effort"] = json!("low");
        let caller: EngineLoadRequest = decode(&serde_json::to_vec(&caller).unwrap()).unwrap();
        assert_eq!(key(&caller), expected);
        for (field, value) in [
            ("revision", json!("other-revision")),
            ("checkpoint_hash", json!("other-manifest")),
            ("quantization", json!("q8")),
        ] {
            let mut changed = serde_json::to_value(&original).unwrap();
            changed["selection"][field] = value;
            let changed: EngineLoadRequest =
                decode(&serde_json::to_vec(&changed).unwrap()).unwrap();
            assert_ne!(key(&changed), expected, "{field}");
        }
        let mut cache = serde_json::to_value(&original).unwrap();
        cache["options"]["cache"] = json!({"cache_id":"cache","conversation_id":"conversation","owner":"human","capacity_bytes":"100"});
        let first: EngineLoadRequest = decode(&serde_json::to_vec(&cache).unwrap()).unwrap();
        cache["options"]["cache"]["owner"] = json!("another-human");
        let second: EngineLoadRequest = decode(&serde_json::to_vec(&cache).unwrap()).unwrap();
        assert_ne!(key(&first), key(&second));
        assert_ne!(key(&first), expected);
        assert_ne!(
            LoadRecord::selection_key(
                &original,
                &ActorId::new("other-inventory").unwrap(),
                &["weights".to_owned()],
                &Some("tokenizer".to_owned()),
                &None
            )
            .unwrap(),
            expected
        );
        assert_ne!(
            LoadRecord::selection_key(
                &original,
                &ActorId::new("inventory").unwrap(),
                &["other-weights".to_owned()],
                &Some("tokenizer".to_owned()),
                &None
            )
            .unwrap(),
            expected
        );
    }
}
