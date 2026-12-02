//! Pure effective-configuration composition. Runtime supplies current authorized adapter/storage facts.
use crate::factory::{ConfigurationChange, ConfigurationSnapshot, ConfigurationSnapshotData};
use ironloom_config::{
    factory::RoleConfiguration,
    team::{ReadinessFacts, standard_team, unmet_prerequisites},
};
use ironloom_core::{Counter, ProjectId, validation::ValidationErrors};
use ironloom_models::factory::DeviceIdentity;

/// Current configuration CAS revision and installation-wide attribution provenance.
#[derive(Clone, Copy, Debug)]
pub struct ConfigurationRevision {
    /// Current scope's configuration CAS revision.
    pub current: Counter,
    /// Installation CAS revision at its last actual selected Git identity change.
    pub git_identity: Option<Counter>,
}

/// Builds the effective snapshot without mutating templates, copied instructions or active selections.
/// Project changes inherit unmodified installation fields; the setup choice remains installation-wide.
pub fn effective_snapshot(
    project: Option<ProjectId>,
    revision: ConfigurationRevision,
    validation_revision: Option<Counter>,
    base: Option<&ConfigurationSnapshot>,
    changes: Option<&ConfigurationChange>,
    devices: Vec<DeviceIdentity>,
    facts: &ReadinessFacts<'_>,
) -> Result<ConfigurationSnapshot, ValidationErrors> {
    let ConfigurationRevision {
        current: revision,
        git_identity: git_identity_revision,
    } = revision;
    let publication = changes
        .and_then(|change| change.publication.clone())
        .or_else(|| {
            base.filter(|base| project.is_some() && base.project_id == project)
                .and_then(|base| base.publication.clone())
        });
    let validation = changes
        .and_then(|change| change.validation.clone())
        .or_else(|| {
            base.filter(|base| project.is_some() && base.project_id == project)
                .and_then(|base| base.validation.clone())
        });
    let setup = changes
        .and_then(|change| change.setup.clone())
        .or_else(|| base.and_then(|base| base.setup.clone()));
    let roles = changes
        .and_then(|change| change.roles.clone())
        .or_else(|| base.map(|base| base.roles.clone()))
        .unwrap_or_else(|| {
            standard_team()
                .iter()
                .map(|role| role.unconfigured())
                .collect::<Vec<RoleConfiguration>>()
        });
    let models = changes
        .and_then(|change| change.models.clone())
        .or_else(|| base.map(|base| base.models.clone()))
        .unwrap_or_default();
    let device_preferences = changes
        .and_then(|change| change.device_preferences.clone())
        .or_else(|| base.map(|base| base.device_preferences.clone()))
        .unwrap_or_default();
    let blockers = unmet_prerequisites(
        setup.as_ref(),
        &roles,
        &models,
        &device_preferences,
        &devices,
        facts,
    );
    let endpoints = changes
        .and_then(|change| change.endpoints.clone())
        .or_else(|| base.map(|base| base.endpoints.clone()))
        .unwrap_or_default();
    let source_accounts = changes
        .and_then(|change| change.source_accounts.clone())
        .or_else(|| base.map(|base| base.source_accounts.clone()))
        .unwrap_or_default();
    let pool_policies = if project.is_some() {
        base.map(|base| base.pool_policies.clone())
            .unwrap_or_default()
    } else {
        changes
            .and_then(|change| change.pool_policies.clone())
            .or_else(|| base.map(|base| base.pool_policies.clone()))
            .unwrap_or_default()
    };
    ConfigurationSnapshot::new(ConfigurationSnapshotData {
        pool_policies,
        publication,
        git_identity_revision: git_identity_revision
            .or_else(|| base.and_then(|base| base.git_identity_revision)),
        validation,
        validation_revision,
        project_id: project,
        revision,
        setup,
        roles,
        models,
        device_preferences,
        endpoints,
        source_accounts,
        discovered_devices: devices,
        execution_ready: blockers.is_empty(),
        unmet_prerequisites: blockers,
    })
}
/// Combines only explicitly changed override fields. Missing project fields keep inheritance live.
pub fn merge_overrides(
    previous: Option<&ConfigurationChange>,
    change: &ConfigurationChange,
) -> Result<ConfigurationChange, ValidationErrors> {
    use crate::factory::ConfigurationChangeData;
    ConfigurationChange::new(ConfigurationChangeData {
        pool_policies: change
            .pool_policies
            .clone()
            .or_else(|| previous.and_then(|value| value.pool_policies.clone())),
        publication: change
            .publication
            .clone()
            .or_else(|| previous.and_then(|value| value.publication.clone())),
        validation: change
            .validation
            .clone()
            .or_else(|| previous.and_then(|value| value.validation.clone())),
        setup: change
            .setup
            .clone()
            .or_else(|| previous.and_then(|value| value.setup.clone())),
        roles: change
            .roles
            .clone()
            .or_else(|| previous.and_then(|value| value.roles.clone())),
        models: change
            .models
            .clone()
            .or_else(|| previous.and_then(|value| value.models.clone())),
        device_preferences: change
            .device_preferences
            .clone()
            .or_else(|| previous.and_then(|value| value.device_preferences.clone())),
        endpoints: change
            .endpoints
            .clone()
            .or_else(|| previous.and_then(|value| value.endpoints.clone())),
        source_accounts: change
            .source_accounts
            .clone()
            .or_else(|| previous.and_then(|value| value.source_accounts.clone())),
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::{ConfigurationChangeData, ConfigurationSnapshot};
    use ironloom_core::ModelProfileId;
    use std::collections::BTreeSet;
    #[test]
    fn remote_only_explicit_team_is_ready_without_any_gpu() {
        let profile = ModelProfileId::new("remote-profile").unwrap();
        let available = BTreeSet::from([profile]);
        let facts = ReadinessFacts {
            usable_profiles: &available,
            workspace_available: true,
            sandbox_available: true,
            node_enrolled: true,
        };
        let base:ConfigurationSnapshot=serde_json::from_value(serde_json::json!({
            "project_id":null,"revision":"1","setup":{"lesson_handling":"project_only","git_identity":{"name":"Fixture Author","email":"fixture@example.invalid"},"delivery_confirmed":true,"publish_branch":true,"merge":false,"deploy":false},
            "roles":[{"name":"Fixture worker","role_id":"planner","enabled":true,"model_profile_id":"remote-profile","reasoning_applicable":true,"reasoning_effort":"medium","device_bindings":[],"instructions_id":"planner"}],
            "models":[{"profile_id":"remote-profile","provider":"fixture-provider","model_id":"explicit-model","generation_controls":{"max_output_tokens":"100","max_duration_ms":"1000","repetition_window":"20"},"credential_id":null,"billing":"api_key","engine":null,"device_bindings":[]}],
            "device_preferences":[],"endpoints":[],"source_accounts":[],"pool_policies":[],"discovered_devices":[],"execution_ready":true,"unmet_prerequisites":[]
        })).unwrap();
        let change = ConfigurationChange::new(ConfigurationChangeData {
            pool_policies: None,
            publication: None,
            validation: None,
            setup: None,
            roles: None,
            models: None,
            device_preferences: Some(vec![]),
            endpoints: None,
            source_accounts: None,
        })
        .unwrap();
        let project = effective_snapshot(
            Some(ProjectId::new("project").unwrap()),
            ConfigurationRevision {
                current: Counter::new(2),
                git_identity: None,
            },
            None,
            Some(&base),
            Some(&change),
            vec![],
            &facts,
        )
        .unwrap();
        assert!(
            project.pool_policies.is_empty(),
            "remote readiness does not invent pool policy"
        );
        assert!(project.execution_ready);
        assert!(project.discovered_devices.is_empty());
        assert_eq!(project.roles, base.roles);
        assert_eq!(project.models, base.models);
        let policies = serde_json::json!([{"pool_id":"shared","headroom_bytes":"0","concurrency":"2","observation_max_age_ms":"900"}]);
        let mut installed_json = serde_json::to_value(&base).unwrap();
        installed_json["pool_policies"] = policies.clone();
        let installed: ConfigurationSnapshot = serde_json::from_value(installed_json).unwrap();
        let inherited = effective_snapshot(
            project.project_id.clone(),
            ConfigurationRevision {
                current: Counter::new(2),
                git_identity: None,
            },
            None,
            Some(&installed),
            Some(&change),
            vec![],
            &facts,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&inherited.pool_policies).unwrap(),
            policies
        );
        assert!(serde_json::from_value::<crate::factory::ConfigurationCommand>(serde_json::json!({"command_id":"project-policy","project_id":"project","expected_revision":"2","changes":{"pool_policies":policies}})).is_err());
        let merged = merge_overrides(None, &change).unwrap();
        assert!(merged.roles.is_none());
        assert!(merged.models.is_none());
        assert!(project.validation.is_none());
        assert!(project.validation_revision.is_none());
        let policy:ConfigurationChange=serde_json::from_value(serde_json::json!({"validation":{"required_gates":[{"gate_id":"tests","argv":["check"],"timeout_ms":"1"}],"reviewer_role_id":"planner"}})).unwrap();
        let configured = effective_snapshot(
            Some(ProjectId::new("project").unwrap()),
            ConfigurationRevision {
                current: Counter::new(4),
                git_identity: None,
            },
            Some(Counter::new(3)),
            Some(&base),
            Some(&policy),
            vec![],
            &facts,
        )
        .unwrap();
        assert_eq!(configured.validation, policy.validation);
        assert_eq!(configured.validation_revision, Some(Counter::new(3)));
        let recomposed = effective_snapshot(
            configured.project_id.clone(),
            ConfigurationRevision {
                current: Counter::new(5),
                git_identity: None,
            },
            configured.validation_revision,
            Some(&configured),
            None,
            vec![],
            &facts,
        )
        .unwrap();
        assert_eq!(recomposed.validation, configured.validation);
        assert_eq!(
            recomposed.validation_revision,
            configured.validation_revision
        );
        for project in [None, Some(ProjectId::new("other").unwrap())] {
            let other = effective_snapshot(
                project,
                ConfigurationRevision {
                    current: Counter::new(5),
                    git_identity: None,
                },
                None,
                Some(&configured),
                None,
                vec![],
                &facts,
            )
            .unwrap();
            assert!(other.validation.is_none());
            assert!(other.validation_revision.is_none());
        }
        for (revision, epoch) in [(4, None), (4, Some(0)), (4, Some(5))] {
            assert!(
                effective_snapshot(
                    Some(ProjectId::new("project").unwrap()),
                    ConfigurationRevision {
                        current: Counter::new(revision),
                        git_identity: None
                    },
                    epoch.map(Counter::new),
                    Some(&base),
                    Some(&policy),
                    vec![],
                    &facts
                )
                .is_err()
            );
        }
        let retained = merge_overrides(Some(&policy), &change).unwrap();
        assert_eq!(retained.validation, policy.validation);
        let mut wrong = (*configured).clone();
        wrong.validation_revision = None;
        assert!(ConfigurationSnapshot::new(wrong).is_err());
        let mut unknown = (*configured).clone();
        unknown.validation = None;
        assert!(ConfigurationSnapshot::new(unknown).is_err());
    }
    #[test]
    fn missing_enforcement_blocks_execution_without_blocking_setup_snapshot() {
        let available = BTreeSet::new();
        let snapshot = effective_snapshot(
            None,
            ConfigurationRevision {
                current: Counter::new(1),
                git_identity: None,
            },
            None,
            None,
            None,
            vec![],
            &ReadinessFacts {
                usable_profiles: &available,
                workspace_available: true,
                sandbox_available: false,
                node_enrolled: false,
            },
        )
        .unwrap();
        assert!(!snapshot.execution_ready);
        assert_eq!(snapshot.roles.len(), 7);
        assert!(
            snapshot
                .unmet_prerequisites
                .iter()
                .any(|reason| reason.as_str() == "sandbox_unavailable")
        );
        assert!(snapshot.setup.is_none());
    }
    #[test]
    fn local_readiness_obeys_effective_profile_role_and_device_restrictions() {
        let base:ConfigurationSnapshot=serde_json::from_value(serde_json::json!({
            "project_id":null,"revision":"1","setup":{"lesson_handling":"project_only","git_identity":{"name":"Fixture Author","email":"fixture@example.invalid"},"delivery_confirmed":true,"publish_branch":true,"merge":false,"deploy":false},
            "roles":[{"name":"Fixture worker","role_id":"planner","enabled":true,"model_profile_id":"local-profile","reasoning_applicable":false,"reasoning_effort":null,"device_bindings":[],"instructions_id":"planner"}],
            "models":[{"profile_id":"local-profile","provider":"local","model_id":"verified-fixture","generation_controls":{"max_output_tokens":"100","max_duration_ms":"1000","repetition_window":"20"},"credential_id":null,"billing":"local_estimate","engine":{"name":"fixture","version":"1","backend":"simulated","configuration_hash":"fixture"},"device_bindings":["device-a"]}],
            "device_preferences":[],"endpoints":[],"source_accounts":[],"pool_policies":[],"discovered_devices":[],"execution_ready":true,"unmet_prerequisites":[]
        })).unwrap();
        let devices=vec![serde_json::from_value(serde_json::json!({"device_id":"device-a","host_id":"fixture-host","parent_id":null,"hardware_key":"fixture-a","reconciled":true})).unwrap()];
        let available = BTreeSet::from([ModelProfileId::new("local-profile").unwrap()]);
        let facts = ReadinessFacts {
            usable_profiles: &available,
            workspace_available: true,
            sandbox_available: true,
            node_enrolled: true,
        };
        assert!(
            effective_snapshot(
                None,
                ConfigurationRevision {
                    current: base.revision,
                    git_identity: None
                },
                None,
                Some(&base),
                None,
                devices.clone(),
                &facts
            )
            .unwrap()
            .execution_ready
        );
        for (name, field, changed) in [
            (
                "disabled device",
                "device_preferences",
                serde_json::json!([{"device_id":"device-a","enabled":false}]),
            ),
            ("empty profile placement", "models", {
                let mut values = serde_json::to_value(&base.models).unwrap();
                values[0]["device_bindings"] = serde_json::json!([]);
                values
            }),
            ("disjoint role placement", "roles", {
                let mut values = serde_json::to_value(&base.roles).unwrap();
                values[0]["device_bindings"] = serde_json::json!(["device-b"]);
                values
            }),
        ] {
            let change: ConfigurationChange =
                serde_json::from_value(serde_json::json!({field:changed})).unwrap();
            let state = effective_snapshot(
                None,
                ConfigurationRevision {
                    current: base.revision,
                    git_identity: None,
                },
                None,
                Some(&base),
                Some(&change),
                devices.clone(),
                &facts,
            )
            .unwrap();
            assert!(!state.execution_ready, "{name}");
            assert!(
                state
                    .unmet_prerequisites
                    .iter()
                    .any(|reason| reason.as_str() == "role:planner:placement_unavailable"),
                "{name}"
            );
            assert!(
                ironloom_config::team::permitted_devices(
                    &state.models[0],
                    Some(&state.roles[0]),
                    &state.device_preferences,
                    &devices
                )
                .is_empty(),
                "{name}"
            );
        }
    }
}
