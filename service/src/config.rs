//! The operator's YAML configuration: service settings and one rule per
//! package. `config.example.yaml` shows every field.
//!
//! Loading validates everything, so the service refuses to start on a rule it
//! could not enforce. Unknown fields are errors, because a misspelled security
//! setting must never be ignored silently.

use std::collections::HashSet;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::{Deserialize, Deserializer};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub service: ServiceConfig,
    pub packages: Vec<PackageRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    /// The address the pin API listens on, such as `0.0.0.0:8443`.
    pub listen: SocketAddr,
    /// The certificate the pin API serves HTTPS with. Without it the service
    /// speaks plain HTTP, for use behind a TLS proxy.
    pub tls: Option<TlsConfig>,
    /// The OIDC audience the Action requests and the service requires.
    pub audience: String,
    /// The installer URL prefix; `%2Fipfs%2F<CID>` is appended to it.
    pub installer_base: String,
    /// Absolute directory for bounded download staging.
    pub staging_dir: PathBuf,
    /// Free disk space that pins must never use.
    pub free_space_reserve_bytes: u64,
    /// The most pins in progress at once.
    pub max_concurrent_pins: usize,
    /// Kubo's RPC API on the internal Docker network.
    pub kubo_api_url: String,
    /// Absolute path of the SQLite database that holds pin records.
    pub database_path: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// PEM certificate chain, leaf first.
    pub certificate_path: PathBuf,
    /// PEM private key of the leaf certificate.
    pub private_key_path: PathBuf,
}

/// Who may pin a package, and what a valid release of it contains.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageRule {
    /// The Dappnode package name, as in the release's manifest.
    pub name: String,
    /// The immutable GitHub repository ID, not its renameable `owner/name`.
    pub repository_id: u64,
    /// The approved workflow file, such as `.github/workflows/release.yml`.
    pub workflow: String,
    /// The refs the workflow may run from, such as `refs/tags/v.*`.
    pub ref_pattern: Pattern,
    /// The protected GitHub environment the job must run in.
    pub environment: String,
    /// The workflow events that may request a pin.
    pub events: Vec<Event>,
    /// The release tags that may be pinned.
    pub tag_pattern: Pattern,
    /// Architectures as Dappnode names them, such as `linux/amd64`.
    pub architectures: Vec<String>,
    /// The exact release file set. `{version}` becomes the manifest version
    /// and `{architecture}` the architecture with `/` replaced by `-`.
    pub files: Vec<String>,
    pub limits: Limits,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_file_bytes: u64,
    pub max_bundle_bytes: u64,
    /// The total size of all pinned releases of this package.
    pub max_package_bytes: u64,
}

/// Workflow events that may request a pin. Pull request events are not
/// representable, so no configuration can allow them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Release,
    Push,
    WorkflowDispatch,
}

/// A regular expression that must match the whole value.
#[derive(Debug, Clone)]
pub struct Pattern(Regex);

impl Pattern {
    pub fn is_match(&self, value: &str) -> bool {
        self.0.is_match(value)
    }
}

impl<'de> Deserialize<'de> for Pattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let source = String::deserialize(deserializer)?;
        Regex::new(&format!("^(?:{source})$"))
            .map(Pattern)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug)]
pub struct ConfigError(String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ConfigError(format!("cannot read {}: {e}", path.display())))?;
        Self::from_yaml(&text)
    }

    pub fn from_yaml(text: &str) -> Result<Self, ConfigError> {
        let config: Config =
            serde_yaml_ng::from_str(text).map_err(|e| ConfigError(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn package(&self, name: &str) -> Option<&PackageRule> {
        self.packages.iter().find(|p| p.name == name)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        self.service
            .validate()
            .map_err(|e| ConfigError(format!("service: {e}")))?;
        if self.packages.is_empty() {
            return Err(ConfigError(
                "packages: add at least one package rule".into(),
            ));
        }
        let mut names = HashSet::new();
        for (i, rule) in self.packages.iter().enumerate() {
            let at = format!("packages[{i}] ({})", rule.name);
            if !names.insert(rule.name.as_str()) {
                return Err(ConfigError(format!("{at}: duplicate package name")));
            }
            rule.validate()
                .map_err(|e| ConfigError(format!("{at}: {e}")))?;
        }
        Ok(())
    }
}

impl ServiceConfig {
    fn validate(&self) -> Result<(), String> {
        if self.audience.trim().is_empty() {
            return Err("audience is empty".into());
        }
        if !(self.installer_base.starts_with("http://")
            || self.installer_base.starts_with("https://"))
        {
            return Err("installer_base must be an http:// or https:// URL".into());
        }
        if !self.staging_dir.is_absolute() {
            return Err("staging_dir must be an absolute path".into());
        }
        if self.max_concurrent_pins == 0 {
            return Err("max_concurrent_pins must be at least 1".into());
        }
        if !(self.kubo_api_url.starts_with("http://") || self.kubo_api_url.starts_with("https://"))
        {
            return Err("kubo_api_url must be an http:// or https:// URL".into());
        }
        if !self.database_path.is_absolute() {
            return Err("database_path must be an absolute path".into());
        }
        if let Some(tls) = &self.tls
            && !(tls.certificate_path.is_absolute() && tls.private_key_path.is_absolute())
        {
            return Err("tls paths must be absolute".into());
        }
        Ok(())
    }
}

impl PackageRule {
    /// The file names a release of this version and architecture must contain.
    pub fn expected_files(&self, version: &str, architecture: &str) -> Vec<String> {
        let architecture = architecture.replace('/', "-");
        self.files
            .iter()
            .map(|f| {
                f.replace("{version}", version)
                    .replace("{architecture}", &architecture)
            })
            .collect()
    }

    fn validate(&self) -> Result<(), String> {
        if !is_safe_name(&self.name) {
            return Err("name may only contain letters, digits, '.', '_' and '-'".into());
        }
        if self.repository_id == 0 {
            return Err("repository_id must be the numeric GitHub repository ID".into());
        }
        let workflow_file = self
            .workflow
            .strip_prefix(".github/workflows/")
            .unwrap_or("");
        if !is_safe_name(workflow_file)
            || !(workflow_file.ends_with(".yml") || workflow_file.ends_with(".yaml"))
        {
            return Err("workflow must be a file in .github/workflows/".into());
        }
        if self.environment.trim().is_empty() {
            return Err("environment is empty; pins must come from a protected environment".into());
        }
        if self.events.is_empty() {
            return Err("events is empty".into());
        }
        if self.architectures.is_empty() {
            return Err("architectures is empty".into());
        }
        let mut seen = HashSet::new();
        for arch in &self.architectures {
            let valid = arch.split('/').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            });
            if !valid || !seen.insert(arch) {
                return Err(format!("architecture {arch:?} is invalid or repeated"));
            }
        }
        if !self.files.iter().any(|f| f == crate::fetch::MANIFEST) {
            return Err(format!(
                "files must include {}, which is checked against the request",
                crate::fetch::MANIFEST
            ));
        }
        // Check names as they will appear, so placeholders cannot hide an
        // unsafe or colliding name.
        for arch in &self.architectures {
            let mut seen = HashSet::new();
            for name in self.expected_files("1.0.0", arch) {
                if !is_safe_name(&name) {
                    return Err(format!("file {name:?} is not a safe file name"));
                }
                if !seen.insert(name.clone()) {
                    return Err(format!("file {name:?} is listed twice"));
                }
            }
        }
        let l = &self.limits;
        if l.max_file_bytes == 0
            || l.max_file_bytes > l.max_bundle_bytes
            || l.max_bundle_bytes > l.max_package_bytes
        {
            return Err(
                "limits must satisfy 0 < max_file_bytes <= max_bundle_bytes <= max_package_bytes"
                    .into(),
            );
        }
        Ok(())
    }
}

/// A single path segment of letters, digits, `.`, `_` and `-` that does not
/// start with a dot. Braces are not allowed, so unknown placeholders fail.
pub(crate) fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../config.example.yaml");

    fn with(from: &str, to: &str) -> Result<Config, ConfigError> {
        assert!(EXAMPLE.contains(from), "example does not contain {from:?}");
        Config::from_yaml(&EXAMPLE.replacen(from, to, 1))
    }

    fn error(from: &str, to: &str) -> String {
        with(from, to)
            .expect_err("config should be rejected")
            .to_string()
    }

    #[test]
    fn example_config_is_valid() {
        let config = Config::from_yaml(EXAMPLE).unwrap();
        let rule = config.package("example.public.dappnode.eth").unwrap();
        assert_eq!(
            rule.expected_files("0.6.1", "linux/amd64"),
            [
                "dappnode_package.json",
                "docker-compose.yml",
                "avatar.png",
                "example.public.dappnode.eth_0.6.1_linux-amd64.txz",
            ]
        );
    }

    #[test]
    fn patterns_match_the_whole_value() {
        let config = with("tag_pattern: 'v\\d+\\.\\d+\\.\\d+'", "tag_pattern: 'v1|v2'").unwrap();
        let tags = &config.packages[0].tag_pattern;
        assert!(tags.is_match("v1") && tags.is_match("v2"));
        assert!(!tags.is_match("v1-evil") && !tags.is_match("xv2") && !tags.is_match("v12"));
    }

    #[test]
    fn unknown_fields_are_rejected() {
        assert!(error("environment: ipfs-pin", "enviroment: ipfs-pin").contains("enviroment"));
    }

    #[test]
    fn pull_request_events_cannot_be_allowed() {
        assert!(
            error(
                "[release, workflow_dispatch]",
                "[release, pull_request_target]"
            )
            .contains("pull_request_target")
        );
    }

    #[test]
    fn unsafe_or_colliding_file_names_are_rejected() {
        assert!(error("- avatar.png", "- ../avatar.png").contains("safe"));
        assert!(error("- avatar.png", "- .env").contains("safe"));
        assert!(error("- avatar.png", "- avatar_{tag}.png").contains("safe"));
        assert!(error("- avatar.png", "- docker-compose.yml").contains("twice"));
        assert!(
            error("- dappnode_package.json", "- dappnode_package.yml")
                .contains("dappnode_package.json")
        );
    }

    #[test]
    fn limits_must_be_ordered() {
        assert!(error("max_bundle_bytes: 2684354560", "max_bundle_bytes: 1").contains("limits"));
    }

    #[test]
    fn duplicate_packages_are_rejected() {
        let start = EXAMPLE.find("  - name:").unwrap();
        let doubled = format!("{EXAMPLE}{}", &EXAMPLE[start..]);
        assert!(
            Config::from_yaml(&doubled)
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );
    }
}
