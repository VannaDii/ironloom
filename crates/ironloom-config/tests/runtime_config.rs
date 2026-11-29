use ironloom_config::{
    ConfigError, IRONLOOM_GITHUB_TOKEN_ENV, IRONLOOM_SONARCLOUD_ORGANIZATION_ENV,
    IRONLOOM_SONARCLOUD_PROJECT_KEY_ENV, IRONLOOM_SONARCLOUD_TOKEN_ENV, RuntimeConfig,
};

const SETTINGS: [(&str, &str); 4] = [
    (IRONLOOM_GITHUB_TOKEN_ENV, "github-reference"),
    (IRONLOOM_SONARCLOUD_TOKEN_ENV, "sonar-reference"),
    (IRONLOOM_SONARCLOUD_ORGANIZATION_ENV, "organization"),
    (IRONLOOM_SONARCLOUD_PROJECT_KEY_ENV, "project"),
];

#[test]
fn probes_need_only_their_explicit_settings() {
    let config = RuntimeConfig::from_environment_pairs(SETTINGS).unwrap();
    assert_eq!(config.github_token_ref, "github-reference");
    assert_eq!(config.sonarcloud_project_key, "project");
    config.validate().unwrap();
}

#[test]
fn every_probe_setting_is_required_without_setup_fallback() {
    for (missing, _) in SETTINGS {
        let result = RuntimeConfig::from_environment_pairs(
            SETTINGS.into_iter().filter(|(name, _)| *name != missing),
        );
        assert_eq!(
            result.unwrap_err(),
            ConfigError::MissingEnvironment { name: missing }
        );
    }
}

#[test]
fn empty_settings_fail_without_exposing_submitted_material() {
    for (empty, _) in SETTINGS {
        let result = RuntimeConfig::from_environment_pairs(
            SETTINGS
                .into_iter()
                .map(|(name, value)| (name, if name == empty { " \t" } else { value })),
        );
        let error = result.unwrap_err();
        assert!(matches!(error, ConfigError::EmptySecretRef { .. }));
        assert!(!error.to_string().contains("reference"));
    }
    let mut direct = RuntimeConfig::from_environment_pairs(SETTINGS).unwrap();
    direct.github_token_ref.clear();
    assert!(direct.validate().is_err());
}

#[test]
fn retired_setup_fields_are_not_part_of_the_fresh_probe_contract() {
    let config = RuntimeConfig::from_environment_pairs(SETTINGS).unwrap();
    let mut encoded = serde_json::to_value(config).unwrap();
    encoded["discord_token_ref"] = "discarded-secret".into();
    assert!(serde_json::from_value::<RuntimeConfig>(encoded).is_err());
}
