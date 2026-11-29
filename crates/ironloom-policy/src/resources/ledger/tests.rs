use super::*;
use crate::resources::identity::{DeviceEvidence, HardwareScope, reconcile};
use ironloom_core::HostId;

fn initial() -> ResourceLedger {
    let empty = ResourceLedgerData::empty(ActorId::new("installation").unwrap()).unwrap();
    let mut data = (*empty).clone();
    data.devices = reconcile(
        &[],
        &HostId::new("physical-host").unwrap(),
        &[DeviceEvidence {
            view_id: DeviceId::new("physical").unwrap(),
            host_id: HostId::new("physical-host").unwrap(),
            hardware_key: ActorId::new("vendor-uuid").unwrap(),
            scope: HardwareScope::Global,
            parent_id: None,
        }],
    )
    .unwrap();
    data.pools = vec![PoolRecord {
        device_id: DeviceId::new("physical").unwrap(),
        total_bytes: Some(Counter::new(100)),
        used_bytes: Some(Counter::new(0)),
        external_used_bytes: None,
        observed_at_ms: Counter::new(100),
        max_age_ms: Counter::new(1000),
        headroom_bytes: Counter::new(10),
        concurrency: Counter::new(4),
    }];
    ResourceLedger::new(data).unwrap()
}
fn intent(id: &str, key: &str, bytes: u64) -> LoadIntent {
    LoadIntent {
        resident_id: ResidentModelId::new(id).unwrap(),
        key: ActorId::new(key).unwrap(),
        node_id: NodeId::new("node").unwrap(),
        instance: ActorId::new("original-instance").unwrap(),
        expires_at_ms: Counter::new(200),
        requested: vec![PoolAllocation {
            reservation_id: ReservationId::new(format!("claim-{id}")).unwrap(),
            demand: PoolDemand {
                device_id: DeviceId::new("physical").unwrap(),
                bytes,
                concurrency: 2,
            },
            partition_id: None,
        }],
    }
}
fn loaded() -> (ResourceLedger, ResidentRecord) {
    let state = initial()
        .reserve(
            &intent("resident", "checkpoint-engine-options-placement", 60),
            Counter::new(100),
        )
        .unwrap();
    let record = state.residents[0].clone();
    let state = state
        .loaded(&record.resident_id, &record.owner, Counter::new(100))
        .unwrap();
    (state, record)
}
#[test]
fn expired_and_uncertain_owners_never_free_capacity_or_allow_duplicate_loads() {
    let (state, record) = loaded();
    assert!(
        state
            .reserve(&intent("second", "other-checkpoint", 40), Counter::new(150))
            .is_err()
    );
    assert!(
        state
            .reserve(&intent("second", record.key.as_str(), 1), Counter::new(150))
            .is_err()
    );
    assert!(
        state
            .begin_inference(
                &record.resident_id,
                &record.owner,
                InferenceId::new("request").unwrap(),
                Counter::new(201)
            )
            .is_err()
    );
    assert!(
        state
            .renew(
                &record.resident_id,
                &record.owner,
                Counter::new(500),
                Counter::new(201)
            )
            .is_err()
    );
    let uncertain = state.uncertain(&record.resident_id, &record.owner).unwrap();
    assert_eq!(uncertain.reservations, state.reservations);
    assert!(
        uncertain
            .reserve(&intent("second", "other-checkpoint", 40), Counter::new(150))
            .is_err()
    );
    assert_eq!(state.reservations[0].bytes.get(), 60);
}
#[test]
fn active_inference_protects_unload_and_only_confirmed_stop_releases_capacity() {
    let (state, record) = loaded();
    let inference = InferenceId::new("request").unwrap();
    let active = state
        .begin_inference(
            &record.resident_id,
            &record.owner,
            inference.clone(),
            Counter::new(110),
        )
        .unwrap();
    assert!(
        active
            .unloading(&record.resident_id, &record.owner, Counter::new(120))
            .is_err()
    );
    let idle = active
        .finish_inference(
            &record.resident_id,
            &record.owner,
            &inference,
            Counter::new(120),
        )
        .unwrap();
    let unloading = idle
        .unloading(&record.resident_id, &record.owner, Counter::new(130))
        .unwrap();
    assert_eq!(unloading.reservations.len(), 1);
    assert!(
        unloading
            .reserve(&intent("second", "other-checkpoint", 40), Counter::new(140))
            .is_err()
    );
    let stopped = unloading
        .stopped(&record.resident_id, &record.owner)
        .unwrap();
    assert!(stopped.reservations.is_empty());
    assert!(
        stopped
            .reserve(&intent("resident", "new-key", 40), Counter::new(140))
            .is_err()
    );
    let replacement = stopped
        .reserve(
            &intent("second", record.key.as_str(), 60),
            Counter::new(140),
        )
        .unwrap();
    assert_eq!(replacement.residents.len(), 2);
    assert_eq!(replacement.fence.get(), 2);
}
#[test]
fn replacement_instances_and_fences_cannot_observe_or_stop_original_execution() {
    let (state, record) = loaded();
    let mut replacement = record.owner.clone();
    replacement.instance = ActorId::new("replacement").unwrap();
    assert!(state.uncertain(&record.resident_id, &replacement).is_err());
    assert!(state.stopped(&record.resident_id, &replacement).is_err());
    replacement = record.owner.clone();
    replacement.fence = Counter::new(2);
    assert!(
        state
            .unloading(&record.resident_id, &replacement, Counter::new(100))
            .is_err()
    );
    assert_eq!(state.reservations.len(), 1);
}
#[test]
fn unknown_execution_retains_active_requests_until_actual_confirmation() {
    let (state, record) = loaded();
    let first = InferenceId::new("first").unwrap();
    let second = InferenceId::new("second").unwrap();
    let state = state
        .begin_inference(
            &record.resident_id,
            &record.owner,
            first.clone(),
            Counter::new(110),
        )
        .unwrap();
    let state = state
        .begin_inference(
            &record.resident_id,
            &record.owner,
            second.clone(),
            Counter::new(110),
        )
        .unwrap();
    assert!(
        state
            .begin_inference(
                &record.resident_id,
                &record.owner,
                InferenceId::new("third").unwrap(),
                Counter::new(110)
            )
            .is_err()
    );
    let uncertain = state.uncertain(&record.resident_id, &record.owner).unwrap();
    assert_eq!(
        uncertain.residents[0].active,
        vec![first.clone(), second.clone()]
    );
    let one_finished = uncertain
        .finish_inference(
            &record.resident_id,
            &record.owner,
            &first,
            Counter::new(120),
        )
        .unwrap();
    assert_eq!(one_finished.residents[0].active, vec![second]);
    assert!(
        one_finished
            .unloading(&record.resident_id, &record.owner, Counter::new(120))
            .is_err()
    );
    let stopped = one_finished
        .stopped(&record.resident_id, &record.owner)
        .unwrap();
    assert!(stopped.residents[0].active.is_empty() && stopped.reservations.is_empty());
}
#[test]
fn renewal_updates_exact_claims_but_cannot_revive_an_expired_owner() {
    let (state, record) = loaded();
    let renewed = state
        .renew(
            &record.resident_id,
            &record.owner,
            Counter::new(300),
            Counter::new(150),
        )
        .unwrap();
    assert_eq!(renewed.reservations[0].expires_at_ms.get(), 300);
    // Old deadline metadata is not identity, and cannot override the current stored deadline.
    assert!(
        renewed
            .begin_inference(
                &record.resident_id,
                &record.owner,
                InferenceId::new("request").unwrap(),
                Counter::new(250)
            )
            .is_ok()
    );
    assert!(
        renewed
            .renew(
                &record.resident_id,
                &record.owner,
                Counter::new(500),
                Counter::new(301)
            )
            .is_err()
    );
}
#[test]
fn constructor_direct_serde_and_shared_decode_reject_corrupted_ownership() {
    let (state, _) = loaded();
    let mut raw = serde_json::to_value(&state).unwrap();
    raw["reservations"][0]["node_id"] = serde_json::json!("foreign-node");
    let data: ResourceLedgerData = serde_json::from_value(raw.clone()).unwrap();
    assert!(ResourceLedger::new(data).is_err());
    assert!(serde_json::from_value::<ResourceLedger>(raw.clone()).is_err());
    assert!(
        ironloom_core::validation::decode::<ResourceLedger>(&serde_json::to_vec(&raw).unwrap())
            .is_err()
    );
    let mut raw = serde_json::to_value(&state).unwrap();
    raw["residents"][0]["active"] = serde_json::json!(["same", "same"]);
    assert!(serde_json::from_value::<ResourceLedger>(raw).is_err());
}
#[test]
fn helper_intent_is_immutable_and_cannot_be_replaced_after_startup() {
    let state = initial()
        .reserve(&intent("resident", "key", 60), Counter::new(100))
        .unwrap();
    let record = state.residents[0].clone();
    let helper = ActorId::new("helper").unwrap();
    let bound = state
        .bind_helper(
            &record.resident_id,
            &record.owner,
            helper.clone(),
            Counter::new(100),
        )
        .unwrap();
    assert!(
        bound
            .bind_helper(
                &record.resident_id,
                &record.owner,
                helper,
                Counter::new(100)
            )
            .is_ok()
    );
    assert!(
        bound
            .bind_helper(
                &record.resident_id,
                &record.owner,
                ActorId::new("replacement").unwrap(),
                Counter::new(100)
            )
            .is_err()
    );
    let ready = bound
        .loaded(&record.resident_id, &record.owner, Counter::new(100))
        .unwrap();
    assert!(
        ready
            .bind_helper(
                &record.resident_id,
                &record.owner,
                ActorId::new("helper").unwrap(),
                Counter::new(100)
            )
            .is_err()
    );
}

#[test]
fn typed_capacity_refusal_matches_reservation_without_changing_ownership() {
    let (state, _) = loaded();
    let memory = intent("next", "distinct", 40);
    assert_eq!(
        state.check_capacity(&[memory.requested[0].demand.clone()], Counter::new(150)),
        Err(AdmissionFailure::Memory)
    );
    assert!(state.reserve(&memory, Counter::new(150)).is_err());
    let mut slots = intent("next", "distinct", 1);
    slots.requested[0].demand.concurrency = 3;
    assert_eq!(
        state.check_capacity(&[slots.requested[0].demand.clone()], Counter::new(150)),
        Err(AdmissionFailure::Concurrency)
    );
    assert!(state.reserve(&slots, Counter::new(150)).is_err());
    assert_eq!(
        state.check_capacity(&[slots.requested[0].demand.clone()], Counter::new(1101)),
        Err(AdmissionFailure::Unknown)
    );
    assert_eq!(state.reservations.len(), 1);
    assert_eq!(state.residents.len(), 1);
}
