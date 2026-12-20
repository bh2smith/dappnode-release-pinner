//! The operator's YAML configuration: service settings and one rule per
//! package. `config.example.yaml` shows every field and its default.
//!
//! Loading validates everything, so the service refuses to start on a rule it
//! could not enforce. Unknown fields are errors, because a misspelled security
//! setting must never be ignored silently. Defaults are the Dappnode package's
//! settings and a standard Dappnode release, and never allow branch refs.

use std::collections::HashSet;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::{Deserialize, Deserializer};

const GIB: u64 = 1 << 30;
/// The `v1.2.3` tags a rule allows unless it sets `tag_pattern`.
const DEFAULT_TAG_PATTERN: &str = r"v\d+\.\d+\.\d+";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub service: ServiceConfig,
    pub packages: Vec<PackageRule>,
}

/// Every field but `audience` defaults to the Dappnode package's value.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServiceConfig {
    /// The address the pin API listens on, such as `0.0.0.0:8443`.
    pub listen: SocketAddr,
    /// Without a token digest the Dappnode UI is read-only.
    pub operator_token_sha256: Option<String>,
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

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([0, 0, 0, 0], 8080)),
            operator_token_sha256: None,
            tls: None,
            // Required: an empty audience fails validation.
            audience: String::new(),
            installer_base: "http://my.dappnode/installer/public/".into(),
            staging_dir: "/var/lib/release-pinner/staging".into(),
            free_space_reserve_bytes: 10 * GIB,
            max_concurrent_pins: 1,
            kubo_api_url: "http://ipfs.dappnode:5001".into(),
            database_path: "/var/lib/release-pinner/pins.sqlite".into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// PEM certificate chain, leaf first.
    pub certificate_path: PathBuf,
    /// PEM private key of the leaf certificate.
    pub private_key_path: PathBuf,
}

/// Who may pin a package, and what a valid release of it contains. Only
/// `name`, the repository, `workflow` and `environment` are required.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageRule {
    /// The Dappnode package name, as in the release's manifest.
    pub name: String,
    /// The repository as `owner/name`, instead of `repository_id`. The
    /// service resolves it to its ID at startup and keeps the first ID it
    /// saw, so a repository that later takes over the name cannot pin.
    pub repository: Option<String>,
    /// The immutable GitHub repository ID. Requests are authorized against
    /// it; it is unset only while `repository` is unresolved.
    pub repository_id: Option<u64>,
    /// The approved workflow file, such as `.github/workflows/release.yml`.
    pub workflow: String,
    /// The refs the workflow may run from. Defaults to `v1.2.3` tag refs only.
    #[serde(default = "default_ref_pattern")]
    pub ref_pattern: Pattern,
    /// The protected GitHub environment the job must run in.
    pub environment: String,
    /// The workflow events that may request a pin.
    #[serde(default = "default_events")]
    pub events: Vec<Event>,
    /// The release tags that may be pinned.
    #[serde(default = "default_tag_pattern")]
    pub tag_pattern: Pattern,
    /// Architectures as Dappnode names them, such as `linux/amd64`.
    #[serde(default = "default_architectures")]
    pub architectures: Vec<String>,
    /// The exact release file set. `{name}` becomes the package name,
    /// `{version}` the manifest version and `{architecture}` the
    /// architecture with `/` replaced by `-`.
    #[serde(default = "default_files")]
    pub files: Vec<String>,
    #[serde(default)]
    pub limits: Limits,
}

fn default_ref_pattern() -> Pattern {
    Pattern::new(&format!("refs/tags/(?:{DEFAULT_TAG_PATTERN})")).expect("valid default")
}

fn default_events() -> Vec<Event> {
    vec![Event::Push, Event::Release, Event::WorkflowDispatch]
}

fn default_tag_pattern() -> Pattern {
    Pattern::new(DEFAULT_TAG_PATTERN).expect("valid default")
}

fn default_architectures() -> Vec<String> {
    vec!["linux/amd64".into()]
}

fn default_files() -> Vec<String> {
    [
        crate::fetch::MANIFEST,
        "docker-compose.yml",
        "avatar.png",
        "{name}_{version}_{architecture}.txz",
    ]
    .map(String::from)
    .to_vec()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub max_file_bytes: u64,
    pub max_bundle_bytes: u64,
    /// The total size of all pinned releases of this package.
    pub max_package_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: GIB,
            max_bundle_bytes: GIB,
            max_package_bytes: 10 * GIB,
        }
    }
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
    fn new(source: &str) -> Result<Self, regex::Error> {
        Regex::new(&format!("^(?:{source})$")).map(Pattern)
    }

    pub fn is_match(&self, value: &str) -> bool {
        self.0.is_match(value)
    }
}

impl<'de> Deserialize<'de> for Pattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let source = String::deserialize(deserializer)?;
        Pattern::new(&source).map_err(serde::de::Error::custom)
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
            return Err("audience is required; use the Action's audience input".into());
        }
        if let Some(hash) = &self.operator_token_sha256
            && (hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("operator_token_sha256 must be a SHA-256 digest in hex".into());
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
                f.replace("{name}", &self.name)
                    .replace("{version}", version)
                    .replace("{architecture}", &architecture)
            })
            .collect()
    }

    fn validate(&self) -> Result<(), String> {
        if !is_safe_name(&self.name) {
            return Err("name may only contain letters, digits, '.', '_' and '-'".into());
        }
        match (&self.repository, self.repository_id) {
            (Some(_), Some(_)) | (None, None) => {
                return Err("set either repository (owner/name) or repository_id".into());
            }
            (Some(repository), None) => {
                let parts: Vec<&str> = repository.split('/').collect();
                if parts.len() != 2 || !parts.iter().all(|p| is_safe_name(p)) {
                    return Err(format!(
                        "repository {repository:?} must be a GitHub owner/name"
                    ));
                }
            }
            (None, Some(0)) => {
                return Err("repository_id must be the numeric GitHub repository ID".into());
            }
            (None, Some(_)) => {}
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
    const EXPLICIT: &str = include_str!("../testdata/explicit-config.yaml");

    /// The explicit configuration with one replacement.
    fn with(from: &str, to: &str) -> Result<Config, ConfigError> {
        assert!(EXPLICIT.contains(from), "config does not contain {from:?}");
        Config::from_yaml(&EXPLICIT.replacen(from, to, 1))
    }

    fn error(from: &str, to: &str) -> String {
        with(from, to)
            .expect_err("config should be rejected")
            .to_string()
    }

    /// A configuration with only an audience and `rule`.
    fn rule(rule: &str) -> Result<Config, ConfigError> {
        Config::from_yaml(&format!(
            "service:\n  audience: https://pinner.example.invalid\npackages:\n{rule}"
        ))
    }

    /// Ben's production rule as it was written before defaults existed. A
    /// flow list `[...]` cannot hold the unquoted `{version}` name, so files
    /// is a block list.
    const WORD_CIRCLES: &str = r"
  - name: word-circles.public.dappnode.eth
    repository_id: 1244865827 # bh2smith/word-circles
    workflow: .github/workflows/docker-publish.yml
    ref_pattern: 'refs/tags/v\d+\.\d+\.\d+|refs/heads/main'
    environment: ipfs-pin
    events: [push, workflow_dispatch]
    tag_pattern: 'v\d+\.\d+\.\d+'
    architectures: [linux/amd64]
    files:
      - dappnode_package.json
      - docker-compose.yml
      - avatar.png
      - word-circles.public.dappnode.eth_{version}_{architecture}.txz
    limits: {max_file_bytes: 1073741824, max_bundle_bytes: 1073741824, max_package_bytes: 10737418240}
";

    /// The same rule with defaults.
    const WORD_CIRCLES_SHORT: &str = r"
  - name: word-circles.public.dappnode.eth
    repository: bh2smith/word-circles
    workflow: .github/workflows/docker-publish.yml
    environment: ipfs-pin
    ref_pattern: 'refs/tags/v\d+\.\d+\.\d+|refs/heads/main'
";

    #[test]
    fn the_short_example_gets_the_dappnode_defaults() {
        let config = Config::from_yaml(EXAMPLE).unwrap();
        let s = &config.service;
        assert_eq!(s.listen, "0.0.0.0:8080".parse().unwrap());
        assert!(s.tls.is_none());
        assert_eq!(s.installer_base, "http://my.dappnode/installer/public/");
        assert_eq!(s.kubo_api_url, "http://ipfs.dappnode:5001");
        assert_eq!(s.staging_dir, Path::new("/var/lib/release-pinner/staging"));
        assert_eq!(
            s.database_path,
            Path::new("/var/lib/release-pinner/pins.sqlite")
        );
        assert_eq!(s.free_space_reserve_bytes, 10_737_418_240);
        assert_eq!(s.max_concurrent_pins, 1);

        let rule = config.package("example.public.dappnode.eth").unwrap();
        assert_eq!(rule.repository.as_deref(), Some("owner/example"));
        assert_eq!(rule.repository_id, None);
        assert_eq!(
            rule.expected_files("0.6.1", "linux/amd64"),
            [
                "dappnode_package.json",
                "docker-compose.yml",
                "avatar.png",
                "example.public.dappnode.eth_0.6.1_linux-amd64.txz",
            ]
        );
        assert_eq!(
            rule.events,
            [Event::Push, Event::Release, Event::WorkflowDispatch]
        );
        assert_eq!(rule.architectures, ["linux/amd64"]);
        let l = &rule.limits;
        assert_eq!(
            (l.max_file_bytes, l.max_bundle_bytes, l.max_package_bytes),
            (1 << 30, 1 << 30, 10 << 30)
        );
        assert!(rule.tag_pattern.is_match("v1.2.3") && rule.tag_pattern.is_match("v10.0.42"));
        for tag in ["1.2.3", "v1.2", "v1.2.3-rc1", "latest"] {
            assert!(!rule.tag_pattern.is_match(tag), "{tag}");
        }
        assert!(rule.ref_pattern.is_match("refs/heads/main"));

        // Only tag refs by default: no branch may pin.
        let minimal = WORD_CIRCLES_SHORT.replace(
            "    ref_pattern: 'refs/tags/v\\d+\\.\\d+\\.\\d+|refs/heads/main'\n",
            "",
        );
        assert!(!minimal.contains("ref_pattern"));
        let config = self::rule(&minimal).unwrap();
        let rule = &config.packages[0];
        assert!(rule.ref_pattern.is_match("refs/tags/v1.2.3"));
        for git_ref in [
            "refs/heads/main",
            "refs/tags/v1.2.3-rc1",
            "refs/heads/v1.2.3",
            "refs/tags/v1.2.3|refs/heads/main",
        ] {
            assert!(!rule.ref_pattern.is_match(git_ref), "{git_ref}");
        }
    }

    #[test]
    fn the_service_section_needs_only_an_audience() {
        let error = Config::from_yaml(&EXAMPLE.replace(
            "audience: https://pinner.example.invalid",
            "listen: 127.0.0.1:9000",
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("audience is required"), "{error}");
    }

    #[test]
    fn explicit_rules_keep_their_values() {
        let config = rule(WORD_CIRCLES).unwrap();
        let rule = &config.packages[0];
        assert_eq!(rule.repository_id, Some(1244865827));
        assert_eq!(rule.repository, None);
        assert_eq!(rule.events, [Event::Push, Event::WorkflowDispatch]);
        assert!(rule.ref_pattern.is_match("refs/heads/main"));

        // Partial limits keep the other defaults.
        let config = Config::from_yaml(&EXAMPLE.replace(
            "    environment: ipfs-pin\n",
            "    environment: ipfs-pin\n    limits: {max_package_bytes: 21474836480}\n",
        ))
        .unwrap();
        let l = &config.packages[0].limits;
        assert_eq!(
            (l.max_file_bytes, l.max_bundle_bytes, l.max_package_bytes),
            (1 << 30, 1 << 30, 20 << 30)
        );
    }

    #[test]
    fn the_short_word_circles_rule_matches_the_explicit_one() {
        let long = rule(WORD_CIRCLES).unwrap();
        let short = rule(WORD_CIRCLES_SHORT).unwrap();
        let (long, short) = (&long.packages[0], &short.packages[0]);
        assert_eq!(short.repository.as_deref(), Some("bh2smith/word-circles"));
        assert_eq!(
            (&short.workflow, &short.environment),
            (&long.workflow, &long.environment)
        );
        assert_eq!(short.architectures, long.architectures);
        for (version, arch) in [("0.1.0", "linux/amd64"), ("2.0.10", "linux/arm64")] {
            assert_eq!(
                short.expected_files(version, arch),
                long.expected_files(version, arch)
            );
        }
        let (s, l) = (&short.limits, &long.limits);
        assert_eq!(
            (s.max_file_bytes, s.max_bundle_bytes, s.max_package_bytes),
            (l.max_file_bytes, l.max_bundle_bytes, l.max_package_bytes)
        );
        for value in [
            "refs/tags/v1.2.3",
            "refs/heads/main",
            "refs/heads/dev",
            "refs/tags/v1.2.3-rc1",
            "v1.2.3",
            "v1.2.3-rc1",
        ] {
            assert_eq!(
                short.ref_pattern.is_match(value),
                long.ref_pattern.is_match(value)
            );
            assert_eq!(
                short.tag_pattern.is_match(value),
                long.tag_pattern.is_match(value)
            );
        }
        // The one difference: the default events also allow release events.
        assert_eq!(
            short.events,
            [Event::Push, Event::Release, Event::WorkflowDispatch]
        );
    }

    #[test]
    fn a_rule_names_its_repository_one_way() {
        let both = WORD_CIRCLES.replace(
            "repository_id: 1244865827",
            "repository_id: 1244865827\n    repository: bh2smith/word-circles",
        );
        let neither = WORD_CIRCLES.replace("repository_id: 1244865827", "");
        for config in [both, neither] {
            let error = rule(&config).unwrap_err().to_string();
            assert!(error.contains("either repository"), "{error}");
        }
        for repository in [
            "word-circles",
            "a/b/c",
            "../word-circles",
            "owner/",
            "o wner/x",
        ] {
            let config =
                WORD_CIRCLES_SHORT.replace("bh2smith/word-circles", &format!("'{repository}'"));
            let error = rule(&config).unwrap_err().to_string();
            assert!(error.contains("owner/name"), "{repository}: {error}");
        }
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
        let start = EXPLICIT.find("  - name:").unwrap();
        let doubled = format!("{EXPLICIT}{}", &EXPLICIT[start..]);
        assert!(
            Config::from_yaml(&doubled)
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );
    }
}
