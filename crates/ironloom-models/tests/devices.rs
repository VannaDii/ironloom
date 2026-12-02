use ironloom_core::{ActorId, BoxFuture, Counter, HostId};
use ironloom_models::{
    devices::{
        Devices,
        native::{NativeDevices, Probe, ProbeRunner},
    },
    providers::AdapterError,
};
use std::sync::Arc;
struct Script;
impl ProbeRunner for Script {
    fn configuration_binding(&self, _: Probe) -> ActorId {
        ActorId::new("scripted-device-fixture").unwrap()
    }
    fn read(&self, probe: Probe) -> BoxFuture<'_, Result<Vec<u8>, AdapterError>> {
        assert_eq!(probe, Probe::Nvidia);
        Box::pin(async { Ok(b"GPU-physical, 100, 20\nMIG-partition, N/A, N/A\n".to_vec()) })
    }
}
#[tokio::test]
async fn scripted_platform_views_preserve_host_identity_and_never_claim_reconciliation() {
    let devices = NativeDevices::new(
        HostId::new("physical-host").unwrap(),
        Probe::Nvidia,
        Arc::new(Script),
    );
    let views = devices.discover().await.unwrap();
    assert_eq!(views.len(), 2);
    assert!(views.iter().all(|v| !v.reconciled));
    assert_eq!(views[0].hardware_key.as_str(), "nvidia:GPU-physical");
    let reversed = devices
        .decode(
            b"MIG-partition, N/A, N/A\nGPU-physical, 100, 20\n",
            Counter::new(1),
        )
        .unwrap();
    assert_eq!(views[0].device_id, reversed[1].identity.device_id);
    assert!(reversed[0].resources.total_bytes.is_none());
    assert!(reversed[0].identity.parent_id.is_none());
    assert_eq!(
        reversed[1].resources.total_bytes.unwrap().get(),
        100 * 1024 * 1024
    );
    assert!(reversed[1].resources.external_used_bytes.is_none());
    let another = NativeDevices::new(
        HostId::new("other-host").unwrap(),
        Probe::Nvidia,
        Arc::new(Script),
    );
    assert_ne!(
        views[0].device_id,
        another
            .decode(b"GPU-physical, 100, 20", Counter::new(1))
            .unwrap()[0]
            .identity
            .device_id
    );
}
#[test]
fn malformed_or_duplicate_views_do_not_create_capacity() {
    let devices = NativeDevices::new(
        HostId::new("host").unwrap(),
        Probe::Nvidia,
        Arc::new(Script),
    );
    for raw in [
        "GPU-a, 1, 2",
        "GPU-a, 18446744073709551615, 0",
        "N/A, 100, 20",
        "GPU-a, 100, 20\nGPU-a, 100, 20",
    ] {
        assert!(devices.decode(raw.as_bytes(), Counter::new(1)).is_err());
    }
}
#[test]
fn metal_registry_strings_stay_exact_without_hardware_execution_or_memory_claims() {
    let devices = NativeDevices::new(HostId::new("host").unwrap(), Probe::Metal, Arc::new(Script));
    let views=devices.decode(br#"{"devices":[{"registry_id":"18446744073709551615","ordinal":"0","system_default":true,"has_unified_memory":false}],"host_memory":null}"#,Counter::new(1)).unwrap();
    assert_eq!(
        views[0].identity.hardware_key.as_str(),
        "metal-registry:18446744073709551615"
    );
    assert!(!views[0].identity.reconciled);
    assert!(views[0].resources.total_bytes.is_none() && views[0].resources.used_bytes.is_none());
    assert!(
        devices
            .decode(br#"{"devices":[{"registry_id":42,"has_unified_memory":false}],"host_memory":null}"#, Counter::new(1))
            .is_err()
    );
}

#[test]
fn inconsistent_metal_handles_cannot_select_a_different_registry_device() {
    let devices = NativeDevices::new(HostId::new("host").unwrap(), Probe::Metal, Arc::new(Script));
    for raw in [
        r#"{"devices":[{"registry_id":"1","ordinal":"0","system_default":true,"has_unified_memory":false},{"registry_id":"2","ordinal":"0","system_default":false,"has_unified_memory":false}],"host_memory":null}"#,
        r#"{"devices":[{"registry_id":"1","ordinal":"0","system_default":true,"has_unified_memory":false},{"registry_id":"2","ordinal":"1","system_default":true,"has_unified_memory":false}],"host_memory":null}"#,
    ] {
        assert!(devices.decode(raw.as_bytes(), Counter::new(1)).is_err());
    }
}

#[test]
fn selected_runner_descriptor_is_inert_and_does_not_bind_an_unselected_executable() {
    use ironloom_models::devices::native::ProcessRunner;
    let original = ProcessRunner::new(
        Some("/selected/nvidia".into()),
        Some("/unused/metal".into()),
    )
    .unwrap();
    let unrelated =
        ProcessRunner::new(Some("/selected/nvidia".into()), Some("/other/metal".into())).unwrap();
    let changed =
        ProcessRunner::new(Some("/changed/nvidia".into()), Some("/unused/metal".into())).unwrap();
    assert_eq!(
        original.configuration_binding(Probe::Nvidia),
        unrelated.configuration_binding(Probe::Nvidia)
    );
    assert_ne!(
        original.configuration_binding(Probe::Nvidia),
        changed.configuration_binding(Probe::Nvidia)
    );
    assert_ne!(
        original.configuration_binding(Probe::Nvidia),
        original.configuration_binding(Probe::Metal)
    );
    let selected = NativeDevices::new(
        HostId::new("original-host").unwrap(),
        Probe::Nvidia,
        Arc::new(original),
    );
    assert_eq!(selected.descriptor().host.as_str(), "original-host");
    assert_eq!(selected.descriptor().probe, Probe::Nvidia);
    assert_eq!(
        selected.descriptor().runner_binding,
        unrelated.configuration_binding(Probe::Nvidia)
    );
}

#[test]
fn unified_memory_has_one_host_root_and_distinct_execution_leaves() {
    use ironloom_models::devices::native::{NativeAddress, host_memory_device_id};
    let host = HostId::new("host").unwrap();
    let devices = NativeDevices::new(host.clone(), Probe::Metal, Arc::new(Script));
    let raw = br#"{"devices":[{"registry_id":"17","ordinal":"0","system_default":true,"has_unified_memory":true},{"registry_id":"18","ordinal":"1","system_default":false,"has_unified_memory":true},{"registry_id":"19","ordinal":"2","system_default":false,"has_unified_memory":false}],"host_memory":{"total_bytes":"1000","free_bytes":"400"}}"#;
    let views = devices.decode(raw, Counter::new(7)).unwrap();
    assert_eq!(views.len(), 4);
    let root = &views[0];
    assert_eq!(root.address, NativeAddress::HostMemory);
    assert_eq!(
        root.identity.device_id,
        host_memory_device_id(&host).unwrap()
    );
    assert!(root.identity.parent_id.is_none());
    assert_eq!(root.resources.total_bytes.unwrap().get(), 1000);
    assert_eq!(root.resources.used_bytes.unwrap().get(), 600);
    assert!(root.resources.external_used_bytes.is_none());
    for leaf in &views[1..3] {
        assert_eq!(
            leaf.identity.parent_id.as_ref(),
            Some(&root.identity.device_id)
        );
        assert!(matches!(leaf.address, NativeAddress::Metal { .. }));
        assert!(leaf.resources.total_bytes.is_none() && leaf.resources.used_bytes.is_none());
    }
    assert_ne!(views[1].identity.device_id, views[2].identity.device_id);
    assert!(views[3].identity.parent_id.is_none());
    assert!(views[3].resources.total_bytes.is_none() && views[3].resources.used_bytes.is_none());
    let other = NativeDevices::new(
        HostId::new("other").unwrap(),
        Probe::Metal,
        Arc::new(Script),
    );
    assert_ne!(
        other.decode(raw, Counter::new(7)).unwrap()[0]
            .identity
            .device_id,
        root.identity.device_id
    );
}
#[test]
fn missing_host_measurement_stays_unknown_and_incoherent_reports_fail_closed() {
    let devices = NativeDevices::new(HostId::new("host").unwrap(), Probe::Metal, Arc::new(Script));
    let mut report = serde_json::json!({"devices":[{"registry_id":"17","ordinal":"0","system_default":true,"has_unified_memory":true}],"host_memory":null});
    let views = devices
        .decode(&serde_json::to_vec(&report).unwrap(), Counter::new(1))
        .unwrap();
    assert_eq!(views.len(), 2);
    assert!(views[0].resources.total_bytes.is_none() && views[0].resources.used_bytes.is_none());
    for memory in [
        serde_json::json!({"total_bytes":"0","free_bytes":"0"}),
        serde_json::json!({"total_bytes":"1","free_bytes":"2"}),
        serde_json::json!({"total_bytes":"18446744073709551616","free_bytes":"0"}),
    ] {
        report["host_memory"] = memory;
        assert!(
            devices
                .decode(&serde_json::to_vec(&report).unwrap(), Counter::new(1))
                .is_err()
        );
    }
    report["devices"][0]["has_unified_memory"] = false.into();
    report["host_memory"] = serde_json::json!({"total_bytes":"10","free_bytes":"2"});
    assert!(
        devices
            .decode(&serde_json::to_vec(&report).unwrap(), Counter::new(1))
            .is_err()
    );
    assert!(
        devices
            .decode(
                br#"[{"registry_id":"17","ordinal":"0","system_default":true}]"#,
                Counter::new(1)
            )
            .is_err(),
        "retired array format is not accepted"
    );
}
