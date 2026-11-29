#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Environment variable containing the public runtime URL.
pub const IRONLOOM_PUBLIC_URL_ENV: &str = "IRONLOOM_PUBLIC_URL";
/// Environment variable containing the runtime state root.
pub const IRONLOOM_STATE_ROOT_ENV: &str = "IRONLOOM_STATE_ROOT";
/// Environment variable containing the setup encryption key.
pub const IRONLOOM_CONFIG_KEY_ENV: &str = "IRONLOOM_CONFIG_KEY";
/// Environment variable containing the first-run installer token.
pub const IRONLOOM_INSTALLER_TOKEN_ENV: &str = "IRONLOOM_INSTALLER_TOKEN";
/// Environment variable containing the GitHub token.
pub const IRONLOOM_GITHUB_TOKEN_ENV: &str = "IRONLOOM_GITHUB_TOKEN";
/// Environment variable containing the SonarCloud token.
pub const IRONLOOM_SONARCLOUD_TOKEN_ENV: &str = "IRONLOOM_SONARCLOUD_TOKEN";
/// Environment variable containing the SonarCloud organization.
pub const IRONLOOM_SONARCLOUD_ORGANIZATION_ENV: &str = "IRONLOOM_SONARCLOUD_ORGANIZATION";
/// Environment variable containing the SonarCloud project key.
pub const IRONLOOM_SONARCLOUD_PROJECT_KEY_ENV: &str = "IRONLOOM_SONARCLOUD_PROJECT_KEY";

/// Configuration for explicit GitHub and SonarCloud external-service probes.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    /// GitHub credential secret reference.
    pub github_token_ref: String,
    /// SonarCloud credential secret reference.
    pub sonarcloud_token_ref: String,
    /// SonarCloud organization.
    pub sonarcloud_organization: String,
    /// SonarCloud project key.
    pub sonarcloud_project_key: String,
}

/// External-service probe configuration validation error.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum ConfigError {
    /// A required environment variable was missing.
    #[error("{name} must be set")]
    MissingEnvironment {
        /// Missing environment variable name.
        name: &'static str,
    },
    /// A required value was empty.
    #[error("{field} must not be empty")]
    EmptySecretRef {
        /// Empty field name, without its submitted value.
        field: &'static str,
    },
}

impl RuntimeConfig {
    /// Loads explicit external-service probe settings from process environment.
    pub fn from_environment() -> Result<Self, ConfigError> {
        Self::from_reader(|name| std::env::var(name).ok())
    }

    /// Loads explicit external-service probe settings from deterministic input.
    pub fn from_environment_pairs<'a>(
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, ConfigError> {
        let values: BTreeMap<_, _> = pairs.into_iter().collect();
        Self::from_reader(|name| values.get(name).map(|value| (*value).to_owned()))
    }

    fn from_reader(mut read: impl FnMut(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let configuration = Self {
            github_token_ref: read(IRONLOOM_GITHUB_TOKEN_ENV).ok_or(
                ConfigError::MissingEnvironment {
                    name: IRONLOOM_GITHUB_TOKEN_ENV,
                },
            )?,
            sonarcloud_token_ref: read(IRONLOOM_SONARCLOUD_TOKEN_ENV).ok_or(
                ConfigError::MissingEnvironment {
                    name: IRONLOOM_SONARCLOUD_TOKEN_ENV,
                },
            )?,
            sonarcloud_organization: read(IRONLOOM_SONARCLOUD_ORGANIZATION_ENV).ok_or(
                ConfigError::MissingEnvironment {
                    name: IRONLOOM_SONARCLOUD_ORGANIZATION_ENV,
                },
            )?,
            sonarcloud_project_key: read(IRONLOOM_SONARCLOUD_PROJECT_KEY_ENV).ok_or(
                ConfigError::MissingEnvironment {
                    name: IRONLOOM_SONARCLOUD_PROJECT_KEY_ENV,
                },
            )?,
        };
        configuration.validate()?;
        Ok(configuration)
    }

    /// Rejects empty probe settings without exposing submitted credentials.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.github_token_ref.trim().is_empty() {
            return Err(ConfigError::EmptySecretRef {
                field: "github_token_ref",
            });
        }
        if self.sonarcloud_token_ref.trim().is_empty() {
            return Err(ConfigError::EmptySecretRef {
                field: "sonarcloud_token_ref",
            });
        }
        if self.sonarcloud_organization.trim().is_empty() {
            return Err(ConfigError::EmptySecretRef {
                field: "sonarcloud_organization",
            });
        }
        if self.sonarcloud_project_key.trim().is_empty() {
            return Err(ConfigError::EmptySecretRef {
                field: "sonarcloud_project_key",
            });
        }
        Ok(())
    }
}

/// Software factory contracts for the unreleased application.
pub mod factory;

/// Infrastructure byte ceiling for each downloaded file, independent of source-provided length.
pub const DOWNLOAD_MAX_FILE_BYTES_ENV: &str = "IRONLOOM_DOWNLOAD_MAX_FILE_BYTES";
/// Infrastructure byte ceiling for each complete model transfer across its files.
pub const DOWNLOAD_MAX_TRANSFER_BYTES_ENV: &str = "IRONLOOM_DOWNLOAD_MAX_TRANSFER_BYTES";
/// Parses required infrastructure transfer ceilings without defaults or submitted-value errors.
pub fn download_limits(
    environment: &BTreeMap<String, String>,
) -> Result<factory::DownloadLimits, ironloom_core::validation::ValidationErrors> {
    use ironloom_core::{Counter, validation::ValidationErrors};
    let parse = |name: &str, field: &str| {
        let raw = environment
            .get(name)
            .ok_or_else(|| ValidationErrors::field(field, "configuration_required"))?;
        let bytes = raw
            .parse::<u64>()
            .map_err(|_| ValidationErrors::field(field, "invalid_counter"))?;
        if raw != &bytes.to_string() {
            return Err(ValidationErrors::field(field, "invalid_counter"));
        }
        Ok(Counter::new(bytes))
    };
    factory::DownloadLimits::new(factory::DownloadLimitsData {
        per_file_bytes: parse(DOWNLOAD_MAX_FILE_BYTES_ENV, "per_file_bytes")?,
        per_transfer_bytes: parse(DOWNLOAD_MAX_TRANSFER_BYTES_ENV, "per_transfer_bytes")?,
    })
}
#[cfg(test)]
mod transfer_limit_tests {
    use super::*;
    #[test]
    fn limits_require_both_positive_exact_counters_and_never_expose_input() {
        let mut environment = BTreeMap::new();
        assert!(download_limits(&environment).is_err());
        environment.insert(DOWNLOAD_MAX_FILE_BYTES_ENV.into(), "100".into());
        assert!(download_limits(&environment).is_err());
        environment.insert(DOWNLOAD_MAX_TRANSFER_BYTES_ENV.into(), "200".into());
        assert_eq!(
            download_limits(&environment).unwrap().per_file_bytes.get(),
            100
        );
        for invalid in ["0", "-1", "18446744073709551616", "01", "secret-invalid"] {
            environment.insert(DOWNLOAD_MAX_FILE_BYTES_ENV.into(), invalid.into());
            let error = download_limits(&environment).unwrap_err();
            assert!(
                !error.to_string().contains(invalid),
                "error must not include submitted configuration"
            );
        }
    }
}

/// Trusted service node identity and separate persistence roots.
pub mod infrastructure;
/// Editable standard team instructions and pure execution-readiness evaluation.
pub mod team;
