//! Infrastructure-selected node identity and persistent roots. Parsing performs no filesystem I/O.
use crate::factory::{StorageRoots, StorageRootsData};
use ironloom_core::{NodeId, validation::ValidationErrors};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Stable enrolled service-node identity; never derived from an ephemeral pod/container ID.
pub const NODE_ID_ENV: &str = "IRONLOOM_NODE_ID";
/// Infrastructure-controlled complete projects/Git persistence root.
pub const PROJECTS_ROOT_ENV: &str = "IRONLOOM_PROJECTS_ROOT";
/// Infrastructure-controlled model persistence root, independent from project cleanup.
pub const MODELS_ROOT_ENV: &str = "IRONLOOM_MODELS_ROOT";
/// Optional designated managed PostgreSQL persistence root; unused with an external server.
pub const MANAGED_DATABASE_ROOT_ENV: &str = "IRONLOOM_MANAGED_DATABASE_ROOT";

/// Infrastructure-controlled immutable packaged Flutter web assets, never a worker filesystem root.
pub const OPERATOR_ASSETS_ROOT_ENV: &str = "IRONLOOM_OPERATOR_ASSETS_ROOT";

/// Parses an optional absolute packaged-assets root without creating directories or reading assets.
/// Explicit empty/relative values fail; absence leaves the API available without an asset router.
pub fn operator_assets_root(
    values: &BTreeMap<String, String>,
) -> Result<Option<PathBuf>, ValidationErrors> {
    let Some(value) = values.get(OPERATOR_ASSETS_ROOT_ENV) else {
        return Ok(None);
    };
    if value.trim().is_empty() || !Path::new(value).is_absolute() {
        return Err(ValidationErrors::field(
            OPERATOR_ASSETS_ROOT_ENV,
            "absolute_path_required",
        ));
    }
    Ok(Some(PathBuf::from(value)))
}

/// Optional narrowly delegated cgroup v2 root for command scopes, never a worker-selected path.
pub const COMMAND_CGROUP_ROOT_ENV: &str = "IRONLOOM_COMMAND_CGROUP_ROOT";

/// Parses the optional infrastructure-owned Linux command delegation without filesystem access.
/// Invalid values cannot select a fallback; the runtime keeps command admission unavailable.
pub fn command_cgroup_root(
    values: &BTreeMap<String, String>,
) -> Result<Option<PathBuf>, ValidationErrors> {
    let Some(value) = values.get(COMMAND_CGROUP_ROOT_ENV) else {
        return Ok(None);
    };
    if value.trim().is_empty() || !Path::new(value).is_absolute() {
        return Err(ValidationErrors::field(
            COMMAND_CGROUP_ROOT_ENV,
            "absolute_path_required",
        ));
    }
    Ok(Some(PathBuf::from(value)))
}

/// Native system service whose manager owns command cleanup after service-process death.
pub const COMMAND_SYSTEMD_UNIT_ENV: &str = "IRONLOOM_COMMAND_SYSTEMD_UNIT";

/// Parses an optional literal system service name; it never discovers or starts a unit.
/// Both this name and the delegated root must be present before Linux command qualification.
pub fn command_systemd_unit(
    values: &BTreeMap<String, String>,
) -> Result<Option<String>, ValidationErrors> {
    let Some(value) = values.get(COMMAND_SYSTEMD_UNIT_ENV) else {
        return Ok(None);
    };
    let valid = value.strip_suffix(".service").is_some_and(|name| {
        !name.is_empty()
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:@".contains(&byte))
    });
    if !valid {
        return Err(ValidationErrors::field(
            COMMAND_SYSTEMD_UNIT_ENV,
            "literal_service_unit_required",
        ));
    }
    Ok(Some(value.clone()))
}

/// Trusted node configuration; browser requests cannot select host filesystem roots.
pub struct NodeConfiguration {
    /// Stable identity whose enrollment is independently checked in PostgreSQL.
    pub node_id: NodeId,
    /// Explicit independent persistence roots; parsing never creates missing directories.
    pub roots: StorageRoots,
}
/// Parses required identity/absolute roots without inspecting hardware, creating files or resetting state.
pub fn node_configuration(
    values: &BTreeMap<String, String>,
) -> Result<NodeConfiguration, ValidationErrors> {
    let required = |name: &str| {
        values
            .get(name)
            .filter(|value| !value.trim().is_empty())
            .cloned()
            .ok_or_else(|| ValidationErrors::field(name, "required"))
    };
    let node_id = NodeId::new(required(NODE_ID_ENV)?)
        .map_err(|_| ValidationErrors::field(NODE_ID_ENV, "invalid_identity"))?;
    let roots = StorageRoots::new(StorageRootsData {
        projects: required(PROJECTS_ROOT_ENV)?,
        models: required(MODELS_ROOT_ENV)?,
        managed_database: values.get(MANAGED_DATABASE_ROOT_ENV).cloned(),
    })?;
    for (field, path) in [
        ("projects", Some(&roots.projects)),
        ("models", Some(&roots.models)),
        ("managed_database", roots.managed_database.as_ref()),
    ] {
        if path.is_some_and(|path| !Path::new(path).is_absolute()) {
            return Err(ValidationErrors::field(field, "absolute_path_required"));
        }
    }
    Ok(NodeConfiguration { node_id, roots })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_supervisor_unit_is_optional_literal_and_not_a_pattern_or_option() {
        let mut values = BTreeMap::new();
        assert_eq!(command_systemd_unit(&values).unwrap(), None);
        for value in [
            "",
            ".service",
            "*.service",
            "--all.service",
            "ironloom",
            "other/service.service",
        ] {
            values.insert(COMMAND_SYSTEMD_UNIT_ENV.into(), value.into());
            assert!(command_systemd_unit(&values).is_err());
        }
        values.insert(COMMAND_SYSTEMD_UNIT_ENV.into(), "ironloom.service".into());
        assert_eq!(
            command_systemd_unit(&values).unwrap(),
            Some("ironloom.service".into())
        );
    }
    #[test]
    fn command_delegation_is_optional_absolute_and_never_discovered_by_parsing() {
        let mut values = BTreeMap::new();
        assert_eq!(command_cgroup_root(&values).unwrap(), None);
        for value in ["", " ", "relative/cgroup"] {
            values.insert(COMMAND_CGROUP_ROOT_ENV.into(), value.into());
            assert_eq!(
                command_cgroup_root(&values).unwrap_err(),
                ValidationErrors::field(COMMAND_CGROUP_ROOT_ENV, "absolute_path_required")
            );
        }
        values.insert(
            COMMAND_CGROUP_ROOT_ENV.into(),
            "/not-created/delegated".into(),
        );
        assert_eq!(
            command_cgroup_root(&values).unwrap(),
            Some(PathBuf::from("/not-created/delegated"))
        );
    }
    #[test]
    fn packaged_asset_root_is_optional_but_explicit_values_are_absolute() {
        let mut values = BTreeMap::new();
        assert!(operator_assets_root(&values).unwrap().is_none());
        for value in ["", " ", "relative/operator"] {
            values.insert(OPERATOR_ASSETS_ROOT_ENV.into(), value.into());
            assert_eq!(
                operator_assets_root(&values).unwrap_err(),
                ValidationErrors::field(OPERATOR_ASSETS_ROOT_ENV, "absolute_path_required")
            );
        }
        values.insert(
            OPERATOR_ASSETS_ROOT_ENV.into(),
            "/not-created/operator".into(),
        );
        assert_eq!(
            operator_assets_root(&values).unwrap(),
            Some(PathBuf::from("/not-created/operator"))
        );
    }
    #[test]
    fn identity_and_independent_absolute_roots_are_explicit_without_filesystem_mutation() {
        let mut values = BTreeMap::from([
            (NODE_ID_ENV.into(), "persistent-node".into()),
            (PROJECTS_ROOT_ENV.into(), "/not-created/projects".into()),
            (MODELS_ROOT_ENV.into(), "/not-created/models".into()),
        ]);
        assert_eq!(
            node_configuration(&values).unwrap().node_id.as_str(),
            "persistent-node"
        );
        values.insert(PROJECTS_ROOT_ENV.into(), "relative/private-path".into());
        let error = node_configuration(&values).err().unwrap();
        assert_eq!(
            error,
            ValidationErrors::field("projects", "absolute_path_required")
        );
        assert!(!error.to_string().contains("private-path"));
        values.insert(PROJECTS_ROOT_ENV.into(), "/not-created/models".into());
        assert!(node_configuration(&values).is_err());
        values.remove(NODE_ID_ENV);
        assert_eq!(
            node_configuration(&values).err().unwrap(),
            ValidationErrors::field(NODE_ID_ENV, "required")
        );
    }
}

/// Explicit selected dependency endpoints and trusted native process locations.
/// Secrets have no Debug implementation; parsing performs no I/O or service discovery.
pub struct DependencyConfiguration {
    /// A configured URL selects external PostgreSQL exclusively; failure never selects local storage.
    pub database_url: Option<String>,
    /// A configured URL selects external OpenFGA exclusively.
    pub openfga_url: Option<String>,
    /// Optional selected external OpenFGA service authentication, never inference authority.
    pub openfga_token: Option<String>,
    /// Separately owned OpenFGA database or schema when managed against external PostgreSQL.
    pub openfga_database_url: Option<String>,
    /// Explicit metadata-only connection to the selected OpenFGA database; never an API token.
    pub openfga_grant_reader_url: Option<String>,
    /// Explicit PostgreSQL persistence root, required only for a managed PostgreSQL service.
    pub managed_root: Option<PathBuf>,
    /// Existing private service-state location, required if either dependency is managed.
    pub state_root: Option<PathBuf>,
    /// Optional absolute directory containing postgres/initdb/pg_ctl; absence uses trusted PATH.
    pub postgres_bin: Option<PathBuf>,
    /// Trusted OpenFGA executable; absent override uses the installed `openfga` PATH command.
    pub openfga_bin: PathBuf,
    /// Existing installation encryption key; managed state requires it, external initialization does not.
    pub config_key: Option<[u8; 32]>,
}

/// Parses dependency selection without opening storage, starting processes or initializing schemas.
/// Explicit empty endpoints fail rather than selecting a managed replacement. Fully external fresh
/// initialization introduces no node identity, local-state, executable or encryption-key requirement.
pub fn dependency_configuration(
    values: &BTreeMap<String, String>,
) -> Result<DependencyConfiguration, ValidationErrors> {
    selected_dependencies(values, true)
}
/// Selects only the database for explicit fresh initialization, preserving external initializer inputs.
/// Missing OpenFGA configuration never selects a managed service in this database-only operation.
pub fn database_initialization_configuration(
    values: &BTreeMap<String, String>,
) -> Result<DependencyConfiguration, ValidationErrors> {
    selected_dependencies(values, false)
}
fn selected_dependencies(
    values: &BTreeMap<String, String>,
    include_openfga: bool,
) -> Result<DependencyConfiguration, ValidationErrors> {
    use base64::Engine;
    use ironloom_core::{
        DATABASE_URL_ENV as DATABASE, OPENFGA_DATABASE_URL_ENV as OPENFGA_DATABASE,
        OPENFGA_GRANT_READER_URL_ENV as GRANT_READER, OPENFGA_TOKEN_ENV as OPENFGA_TOKEN,
        OPENFGA_URL_ENV as OPENFGA,
    };
    const POSTGRES_BIN: &str = "IRONLOOM_POSTGRES_BIN_DIR";
    const OPENFGA_BIN: &str = "IRONLOOM_OPENFGA_BIN";
    let optional = |name: &str| -> Result<Option<String>, ValidationErrors> {
        values
            .get(name)
            .map(|value| {
                if value.trim().is_empty() {
                    Err(ValidationErrors::field(name, "nonblank_value_required"))
                } else {
                    Ok(value.clone())
                }
            })
            .transpose()
    };
    let absolute = |name: &str| -> Result<Option<PathBuf>, ValidationErrors> {
        optional(name)?
            .map(|value| {
                if !Path::new(&value).is_absolute() {
                    Err(ValidationErrors::field(name, "absolute_path_required"))
                } else {
                    Ok(PathBuf::from(value))
                }
            })
            .transpose()
    };
    let endpoint = |name: &str,
                    schemes: &[&str],
                    host_required: bool|
     -> Result<Option<String>, ValidationErrors> {
        optional(name)?
            .map(|value| {
                let parsed = url::Url::parse(&value)
                    .map_err(|_| ValidationErrors::field(name, "invalid_endpoint"))?;
                if !schemes.contains(&parsed.scheme())
                    || host_required && parsed.host_str().is_none()
                {
                    return Err(ValidationErrors::field(name, "invalid_endpoint"));
                }
                Ok(value)
            })
            .transpose()
    };
    let database_url = endpoint(DATABASE, &["postgres", "postgresql"], false)?;
    let openfga_url = if include_openfga {
        endpoint(OPENFGA, &["http", "https"], true)?
    } else {
        None
    };
    let openfga_database_url = if include_openfga {
        endpoint(OPENFGA_DATABASE, &["postgres", "postgresql"], false)?
    } else {
        None
    };
    let managed = database_url.is_none() || include_openfga && openfga_url.is_none();
    if !include_openfga && database_url.is_some() {
        return Ok(DependencyConfiguration {
            database_url,
            openfga_url: None,
            openfga_token: None,
            openfga_database_url: None,
            openfga_grant_reader_url: None,
            managed_root: None,
            state_root: None,
            postgres_bin: None,
            openfga_bin: PathBuf::from("openfga"),
            config_key: None,
        });
    }
    let managed_root = absolute(MANAGED_DATABASE_ROOT_ENV)?;
    let state_root = absolute(crate::IRONLOOM_STATE_ROOT_ENV)?;
    let postgres_bin = absolute(POSTGRES_BIN)?;
    let openfga_bin = absolute(OPENFGA_BIN)?.unwrap_or_else(|| PathBuf::from("openfga"));
    let config_key = optional(crate::IRONLOOM_CONFIG_KEY_ENV)?
        .map(|encoded| {
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| {
                    ValidationErrors::field(
                        crate::IRONLOOM_CONFIG_KEY_ENV,
                        "base64_32_byte_key_required",
                    )
                })
        })
        .transpose()?;
    if database_url.is_none() && managed_root.is_none() {
        return Err(ValidationErrors::field(
            MANAGED_DATABASE_ROOT_ENV,
            "managed_database_root_required",
        ));
    }
    if managed && state_root.is_none() {
        return Err(ValidationErrors::field(
            crate::IRONLOOM_STATE_ROOT_ENV,
            "managed_state_root_required",
        ));
    }
    if managed && config_key.is_none() {
        return Err(ValidationErrors::field(
            crate::IRONLOOM_CONFIG_KEY_ENV,
            "managed_state_key_required",
        ));
    }
    if include_openfga
        && openfga_url.is_none()
        && database_url.is_some()
        && openfga_database_url.is_none()
    {
        return Err(ValidationErrors::field(
            OPENFGA_DATABASE,
            "separate_openfga_database_required",
        ));
    }
    Ok(DependencyConfiguration {
        database_url,
        openfga_url,
        openfga_token: if include_openfga {
            optional(OPENFGA_TOKEN)?
        } else {
            None
        },
        openfga_database_url,
        openfga_grant_reader_url: if include_openfga {
            endpoint(GRANT_READER, &["postgres", "postgresql"], false)?
        } else {
            None
        },
        managed_root,
        state_root,
        postgres_bin,
        openfga_bin,
        config_key,
    })
}

#[cfg(test)]
mod dependency_tests {
    use super::*;
    use base64::Engine;
    #[test]
    fn grant_reader_is_explicit_redacted_and_unused_by_database_only_initializer() {
        use ironloom_core::{DATABASE_URL_ENV, OPENFGA_GRANT_READER_URL_ENV, OPENFGA_URL_ENV};
        let mut values = BTreeMap::from([
            (
                DATABASE_URL_ENV.into(),
                "postgres://app@localhost/application".into(),
            ),
            (OPENFGA_URL_ENV.into(), "http://localhost:8080".into()),
            (
                OPENFGA_GRANT_READER_URL_ENV.into(),
                "postgres://reader:private@localhost/grants".into(),
            ),
        ]);
        assert_eq!(
            dependency_configuration(&values)
                .unwrap()
                .openfga_grant_reader_url
                .as_deref(),
            Some("postgres://reader:private@localhost/grants")
        );
        assert!(
            database_initialization_configuration(&values)
                .unwrap()
                .openfga_grant_reader_url
                .is_none()
        );
        values.insert(
            OPENFGA_GRANT_READER_URL_ENV.into(),
            "https://reader:private@localhost/grants".into(),
        );
        let error = dependency_configuration(&values).err().unwrap();
        assert!(!error.to_string().contains("private"));
        assert!(database_initialization_configuration(&values).is_ok());
    }
    fn managed() -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                MANAGED_DATABASE_ROOT_ENV.into(),
                "/private/ironloom/database".into(),
            ),
            (
                crate::IRONLOOM_STATE_ROOT_ENV.into(),
                "/private/ironloom/.ironloom".into(),
            ),
            (
                crate::IRONLOOM_CONFIG_KEY_ENV.into(),
                base64::engine::general_purpose::STANDARD.encode([7; 32]),
            ),
        ])
    }
    #[test]
    fn external_initialization_does_not_require_managed_paths_key_binaries_or_node() {
        let values = BTreeMap::from([
            (
                "IRONLOOM_DATABASE_URL".into(),
                "postgresql://selected/ironloom".into(),
            ),
            (
                "IRONLOOM_OPENFGA_URL".into(),
                "https://selected-fga.example".into(),
            ),
        ]);
        let selected = dependency_configuration(&values).unwrap();
        assert_eq!(
            selected.database_url.as_deref(),
            Some("postgresql://selected/ironloom")
        );
        assert!(selected.state_root.is_none());
        assert!(selected.managed_root.is_none());
        assert!(selected.config_key.is_none());
    }
    #[test]
    fn existing_chart_database_initializer_does_not_select_missing_openfga_or_read_unused_keys() {
        let values = BTreeMap::from([
            (
                "IRONLOOM_DATABASE_URL".into(),
                "postgresql://selected/ironloom".into(),
            ),
            (
                crate::IRONLOOM_INSTALLER_TOKEN_ENV.into(),
                "fresh-only-token".into(),
            ),
            (
                crate::IRONLOOM_CONFIG_KEY_ENV.into(),
                "unused-invalid-key".into(),
            ),
        ]);
        let selected = database_initialization_configuration(&values).unwrap();
        assert_eq!(
            selected.database_url.as_deref(),
            Some("postgresql://selected/ironloom")
        );
        assert!(selected.openfga_url.is_none());
        assert!(selected.state_root.is_none());
        assert!(selected.config_key.is_none());
        assert!(dependency_configuration(&values).is_err());
    }
    #[test]
    fn missing_endpoint_selects_only_explicit_managed_state_and_never_reuses_ironloom_database() {
        let values = managed();
        let selected = dependency_configuration(&values).unwrap();
        assert!(selected.database_url.is_none());
        assert!(selected.openfga_url.is_none());
        assert_eq!(selected.openfga_bin, PathBuf::from("openfga"));
        for missing in [
            MANAGED_DATABASE_ROOT_ENV,
            crate::IRONLOOM_STATE_ROOT_ENV,
            crate::IRONLOOM_CONFIG_KEY_ENV,
        ] {
            let mut changed = values.clone();
            changed.remove(missing);
            assert!(dependency_configuration(&changed).is_err(), "{missing}");
        }
        let mut external_pg = values;
        external_pg.insert(
            "IRONLOOM_DATABASE_URL".into(),
            "postgresql://selected/ironloom".into(),
        );
        assert_eq!(
            dependency_configuration(&external_pg).err().unwrap().fields[0].code,
            "separate_openfga_database_required"
        );
        external_pg.insert(
            "IRONLOOM_OPENFGA_DATABASE_URL".into(),
            "postgresql://fga-role/authorization".into(),
        );
        assert!(dependency_configuration(&external_pg).is_ok());
    }
    #[test]
    fn blank_endpoints_relative_binary_overrides_and_invalid_keys_never_fall_back() {
        for (name, value) in [
            ("IRONLOOM_DATABASE_URL", " "),
            ("IRONLOOM_OPENFGA_URL", ""),
            ("IRONLOOM_DATABASE_URL", "not-a-postgres-url"),
            ("IRONLOOM_DATABASE_URL", "https://wrong-database.example"),
            ("IRONLOOM_OPENFGA_URL", "not-an-http-url"),
            (
                "IRONLOOM_OPENFGA_DATABASE_URL",
                "https://wrong-database.example",
            ),
            ("IRONLOOM_POSTGRES_BIN_DIR", "relative/bin"),
            ("IRONLOOM_OPENFGA_BIN", "openfga"),
            (crate::IRONLOOM_CONFIG_KEY_ENV, "not-a-key"),
        ] {
            let mut values = managed();
            values.insert(name.into(), value.into());
            assert!(dependency_configuration(&values).is_err(), "{name}");
        }
    }
}
