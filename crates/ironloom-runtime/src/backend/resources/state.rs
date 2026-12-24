//! Validated current resource catalog and exact original local-load provenance.
use super::*;
use ironloom_core::validation::{Validate, Validated};
use schemars::JsonSchema;

/// Validated current resource payload; direct decoding uses the same construction checks.
pub(super) type ResourceCatalog = Validated<ResourceCatalogData>;
/// Current resource ledger with immutable per-resident selection provenance.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ResourceCatalogData {
    /// Current validated capacity and exact execution ownership.
    pub ledger: ResourceLedger,
    /// Original selection provenance, retained alongside stopped residency tombstones.
    pub loads: Vec<LoadRecord>,
}
/// Original nonsecret local-load provenance needed to reconcile execution after caller loss.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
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
    /// Original service process and exact kernel observation domain, captured before load effects.
    pub process_owner: ProcessOwner,
    /// Original private helper lifecycle, retained even if its caller loses authorization.
    pub helper: Option<HelperProcess>,
    /// Once-only physical dispatch identities, retained after completion and stopped residency.
    /// Removing an active-use protection never permits the same invocation to execute again.
    pub dispatched_inferences: Vec<InferenceId>,
}
/// Durable private helper execution phase; uncertainty never proves a process stopped.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum HelperPhase {
    /// Exact launch intent committed before spawn.
    Intent,
    /// Original kernel identity committed before explicit release.
    Running,
    /// Original identity or termination outcome is not confirmed.
    Uncertain,
    /// Original child is reaped and its matching kernel identity is gone.
    Stopped,
}
/// Original kernel identity, independent from service-node identity or PID reuse.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct HelperIdentity {
    /// Original kernel boot identity.
    pub boot: ActorId,
    /// Original process ID.
    pub pid: Counter,
    /// Kernel start ticks within that boot.
    pub start: Counter,
}
/// Exact original process view; a different container's `/proc` cannot establish absence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProcessDomain {
    /// Original kernel boot, distinct from configured service-node identity.
    pub boot: ActorId,
    /// Original PID namespace device and inode, observed through the same mounted proc view.
    pub pid_namespace_device: u64,
    /// Original PID namespace inode.
    pub pid_namespace_inode: u64,
    /// Original namespace-init start ticks, fencing namespace inode reuse. Zero is valid: outside
    /// a container, process 1 starts with the kernel itself.
    pub init_start: Counter,
}
/// Original service process; caller instance identifiers cannot substitute for this observation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[serde(tag = "platform", rename_all = "snake_case")]
pub(super) enum ProcessOwner {
    /// Original Linux process and its exact proc observation view.
    Linux {
        /// Original service PID, boot and start ticks.
        identity: HelperIdentity,
        /// Original namespace and proc observation scope.
        domain: ProcessDomain,
    },
    /// Original macOS service process containing SDK allocations, never a helper or subtree.
    MacSdk {
        /// Kernel boot-session UUID at original admission.
        boot_session: ActorId,
        /// Original service process ID.
        pid: Counter,
        /// Original kernel process birth in absolute clock ticks.
        birth_absolute: Counter,
    },
}
impl ProcessOwner {
    fn valid(&self) -> bool {
        match self {
            Self::Linux { identity, domain } => {
                identity.pid.get() > 0
                    && identity.pid.get() <= i32::MAX as u64
                    && identity.start.get() > 0
                    && identity.start >= domain.init_start
                    && identity.boot == domain.boot
                    && domain.pid_namespace_inode > 0
            }
            Self::MacSdk {
                boot_session,
                pid,
                birth_absolute,
            } => {
                uuid::Uuid::parse_str(boot_session.as_str()).is_ok_and(|id| !id.is_nil())
                    && pid.get() > 0
                    && pid.get() <= i32::MAX as u64
                    && birth_absolute.get() > 0
            }
        }
    }
}
/// Protected current helper record; this is not an operator or transport view.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct HelperProcess {
    /// Immutable helper identity bound by the central residency ledger.
    pub id: ActorId,
    /// Actual original service process which owns the child.
    pub parent: HelperIdentity,
    /// Original child identity, absent only before confirmed spawn observation.
    pub child: Option<HelperIdentity>,
    /// Exact descriptor-bound executable path selected by infrastructure.
    pub executable: PathBuf,
    /// Exact pinned executable content digest.
    pub sha256: ActorId,
    /// Exact nonsecret launch/configuration fingerprint; never replayed as a command.
    pub launch_hash: ActorId,
    /// Original private loopback endpoint, never resolved from browser input.
    pub endpoint: String,
    /// Original owned private credential file; no raw material is stored here.
    pub credential_file: PathBuf,
    /// Current observed lifecycle phase.
    pub phase: HelperPhase,
}
impl Validate for ResourceCatalogData {
    fn validate(&self) -> Result<(), ValidationErrors> {
        self.ledger.validate()?;
        if self.loads.len() != self.ledger.residents.len() {
            return Err(invalid_catalog());
        }
        let mut ids = BTreeSet::new();
        let mut dispatched = BTreeSet::new();
        for load in &self.loads {
            if !ids.insert(&load.resident_id)
                || load.dispatch_fence.get() == 0
                || !load.process_owner.valid()
                || load.weights.is_empty()
                || load.weights.iter().collect::<BTreeSet<_>>().len() != load.weights.len()
            {
                return Err(invalid_catalog());
            }
            if load
                .dispatched_inferences
                .iter()
                .any(|id| !dispatched.insert(id))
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
            if resident
                .active
                .iter()
                .any(|id| !load.dispatched_inferences.contains(id))
            {
                return Err(invalid_catalog());
            }
            if resident.helper_id.as_ref() != load.helper.as_ref().map(|helper| &helper.id) {
                return Err(invalid_catalog());
            }
            if let Some(helper) = &load.helper {
                let ProcessOwner::Linux {
                    identity: parent, ..
                } = &load.process_owner
                else {
                    return Err(invalid_catalog());
                };
                if (helper.phase == HelperPhase::Stopped)
                    != (resident.state
                        == ironloom_policy::resources::ledger::ResidentState::Stopped)
                    || helper.phase == HelperPhase::Intent
                        && resident.state
                            == ironloom_policy::resources::ledger::ResidentState::Ready
                    || helper.phase == HelperPhase::Uncertain
                        && resident.state
                            != ironloom_policy::resources::ledger::ResidentState::Uncertain
                {
                    return Err(invalid_catalog());
                }
                let identities = std::iter::once(&helper.parent).chain(helper.child.iter());
                if &helper.parent != parent
                    || identities.clone().any(|identity| {
                        identity.pid.get() == 0
                            || identity.pid.get() > i32::MAX as u64
                            || identity.start.get() == 0
                    })
                    || !helper.executable.is_absolute()
                    || !helper.credential_file.is_absolute()
                    || helper.sha256.as_str().len() != 64
                    || !helper
                        .sha256
                        .as_str()
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit())
                    || helper.launch_hash.as_str().len() != 64
                    || !helper
                        .launch_hash
                        .as_str()
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit())
                    || helper.phase == HelperPhase::Running && helper.child.is_none()
                    || helper.phase == HelperPhase::Intent && helper.child.is_some()
                    || helper.child.as_ref().is_some_and(|child| {
                        child.boot != helper.parent.boot
                            || child.pid == helper.parent.pid
                            || child.start < helper.parent.start
                    })
                {
                    return Err(invalid_catalog());
                }
                let endpoint = url::Url::parse(&helper.endpoint).map_err(|_| invalid_catalog())?;
                if endpoint.scheme() != "http"
                    || endpoint.host_str() != Some("127.0.0.1")
                    || endpoint.port().is_none()
                    || !endpoint.username().is_empty()
                    || endpoint.password().is_some()
                    || endpoint.query().is_some()
                    || endpoint.fragment().is_some()
                {
                    return Err(invalid_catalog());
                }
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
    fn only_process_one_of_a_linux_owner_may_start_at_zero() {
        let boot = || ActorId::new("original-kernel-boot").unwrap();
        let owner = |start, init_start| ProcessOwner::Linux {
            identity: HelperIdentity {
                boot: boot(),
                pid: Counter::new(42),
                start: Counter::new(start),
            },
            domain: ProcessDomain {
                boot: boot(),
                pid_namespace_device: 4,
                pid_namespace_inode: 123,
                init_start: Counter::new(init_start),
            },
        };
        for (start, init_start, valid) in [
            (900, 100, true),
            (900, 0, true),
            (0, 0, false),
            (99, 100, false),
        ] {
            assert_eq!(
                owner(start, init_start).valid(),
                valid,
                "service start {start}, process 1 start {init_start}"
            );
        }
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
        let mut allowance = serde_json::to_value(&original).unwrap();
        allowance["options"]["memory_allowance_bytes"] = json!("80");
        let first: EngineLoadRequest = decode(&serde_json::to_vec(&allowance).unwrap()).unwrap();
        assert_ne!(key(&first), expected);
        allowance["options"]["memory_allowance_bytes"] = json!("81");
        let second: EngineLoadRequest = decode(&serde_json::to_vec(&allowance).unwrap()).unwrap();
        assert_ne!(key(&first), key(&second));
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
