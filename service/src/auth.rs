//! Verifies GitHub OIDC tokens and authorizes them against package rules (Task 3).
//!
//! A request is allowed only when its token was signed by GitHub for this
//! service's audience, has not expired and has not been used before, and its
//! claims match the package rule exactly: repository ID, workflow and ref,
//! protected environment and event. Network access alone grants nothing.
//!
//! Each token authorizes one request. The service records every accepted
//! token ID in SQLite until the token expires, so a captured token cannot be
//! replayed, even across restarts.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::jwk::{AlgorithmParameters, JwkSet};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use rusqlite::Connection;
use serde::Deserialize;

use crate::api::{ErrorResponse, Step};
use crate::config::{Config, Event, PackageRule};

/// The issuer of GitHub Actions OIDC tokens.
pub const GITHUB_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// Where GitHub publishes the keys that sign its OIDC tokens. [`KeySource`]
/// loads them at startup and again on [`AuthError::UnknownKey`].
pub const GITHUB_JWKS_URL: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";

/// Allowed clock skew, in seconds, for `exp` and `nbf`.
const LEEWAY_SECS: u64 = 60;

/// Why a request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// The token names a signing key the service does not have. GitHub may
    /// have rotated its keys: reload them from [`GITHUB_JWKS_URL`] and check
    /// the token once more.
    UnknownKey(String),
    /// The token is missing, malformed, wrongly signed, expired or replayed.
    Authenticate(String),
    /// The token is valid, but its workflow may not make this request.
    Authorize(String),
}

impl AuthError {
    pub fn step(&self) -> Step {
        match self {
            AuthError::UnknownKey(_) | AuthError::Authenticate(_) => Step::Authenticate,
            AuthError::Authorize(_) => Step::Authorize,
        }
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthError::UnknownKey(kid) => write!(f, "token is signed with unknown key {kid:?}"),
            AuthError::Authenticate(message) | AuthError::Authorize(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for AuthError {}

impl From<AuthError> for ErrorResponse {
    fn from(error: AuthError) -> Self {
        ErrorResponse::new(error.step(), error.to_string())
    }
}

/// The workflow a request comes from, once it is authorized.
#[derive(Debug)]
pub struct Caller<'c> {
    /// The immutable repository ID. Key records by this, not by name.
    pub repository_id: u64,
    /// `owner/name` when the token was issued, for logs and messages.
    pub repository: String,
    pub rule: &'c PackageRule,
}

/// The GitHub OIDC claims the service relies on. Missing claims make the
/// token invalid.
#[derive(Debug, Deserialize)]
struct Claims {
    jti: String,
    exp: u64,
    repository: String,
    /// GitHub sends the ID as a string.
    repository_id: String,
    #[serde(rename = "ref")]
    git_ref: String,
    /// `owner/name/.github/workflows/file.yml@ref` of the top-level workflow.
    workflow_ref: String,
    event_name: String,
    environment: Option<String>,
    /// Set only for pull request events.
    head_ref: Option<String>,
}

/// Checks tokens and remembers which ones were used.
pub struct Authenticator {
    keys: RwLock<HashMap<String, DecodingKey>>,
    used: UsedTokens,
}

impl Authenticator {
    /// `jwks` is the JSON document at [`GITHUB_JWKS_URL`].
    pub fn new(jwks: &str, used: UsedTokens) -> Result<Self, String> {
        Ok(Self {
            keys: RwLock::new(parse_keys(jwks)?),
            used,
        })
    }

    /// Replaces the signing keys, such as after GitHub rotates them.
    pub fn set_keys(&self, jwks: &str) -> Result<(), String> {
        let keys = parse_keys(jwks)?;
        *self.keys.write().unwrap_or_else(|e| e.into_inner()) = keys;
        Ok(())
    }

    /// Authenticates `token` and authorizes it to pin, or read the status of,
    /// `package` at `tag` for `architecture`. An authenticated token is used
    /// up even when authorization then fails, so every request needs a fresh
    /// token.
    pub fn authorize<'c>(
        &self,
        config: &'c Config,
        token: &str,
        package: &str,
        tag: &str,
        architecture: &str,
    ) -> Result<Caller<'c>, AuthError> {
        let claims = self.authenticate(&config.service.audience, token)?;
        authorize(config, &claims, package, tag, architecture)
    }

    fn authenticate(&self, audience: &str, token: &str) -> Result<Claims, AuthError> {
        let invalid = |message: String| AuthError::Authenticate(message);
        let header = jsonwebtoken::decode_header(token)
            .map_err(|e| invalid(format!("token is malformed: {e}")))?;
        let kid = header
            .kid
            .ok_or_else(|| invalid("token header has no key ID".into()))?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[GITHUB_ISSUER]);
        validation.set_audience(&[audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.validate_nbf = true;
        validation.leeway = LEEWAY_SECS;

        let claims = {
            let keys = self.keys.read().unwrap_or_else(|e| e.into_inner());
            let key = keys.get(&kid).ok_or(AuthError::UnknownKey(kid))?;
            jsonwebtoken::decode::<Claims>(token, key, &validation)
                .map_err(|e| {
                    invalid(match e.kind() {
                        ErrorKind::InvalidSignature => "token signature is invalid".into(),
                        ErrorKind::InvalidAlgorithm => "token must be signed with RS256".into(),
                        ErrorKind::ExpiredSignature => "token has expired".into(),
                        ErrorKind::ImmatureSignature => "token is not valid yet".into(),
                        ErrorKind::InvalidIssuer => {
                            format!("token was not issued by {GITHUB_ISSUER}")
                        }
                        ErrorKind::InvalidAudience => {
                            format!("token audience must be {audience}")
                        }
                        _ => format!("token is invalid: {e}"),
                    })
                })?
                .claims
        };

        if !self
            .used
            .record(&claims.jti, claims.exp + LEEWAY_SECS, now())
            .map_err(|e| invalid(format!("cannot record token use: {e}")))?
        {
            return Err(invalid("token was already used".into()));
        }
        Ok(claims)
    }
}

/// Downloads GitHub's signing keys: at startup, and again when a token names
/// a key the service does not have. Reloads at most once a minute, so tokens
/// with made-up key IDs cannot make the service flood GitHub.
pub struct KeySource {
    client: reqwest::Client,
    url: String,
    last_reload: tokio::sync::Mutex<Option<Instant>>,
}

impl KeySource {
    pub fn new(url: &str) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            url: url.to_owned(),
            last_reload: tokio::sync::Mutex::new(None),
        })
    }

    /// The JWKS document.
    pub async fn fetch(&self) -> Result<String, String> {
        let failed = |e: String| format!("cannot load signing keys from {}: {e}", self.url);
        let response = self
            .client
            .get(&self.url)
            .send()
            .await
            .map_err(|e| failed(e.to_string()))?;
        if !response.status().is_success() {
            return Err(failed(format!("answered {}", response.status())));
        }
        let body = crate::fetch::read_limited(response, MAX_JWKS_BYTES)
            .await
            .map_err(failed)?;
        String::from_utf8(body).map_err(|e| failed(e.to_string()))
    }

    /// Replaces `auth`'s keys with the current ones, unless they were
    /// reloaded less than [`MIN_KEY_RELOAD`] ago.
    pub async fn reload(&self, auth: &Authenticator) {
        let mut last = self.last_reload.lock().await;
        if last.is_some_and(|at| at.elapsed() < MIN_KEY_RELOAD) {
            return;
        }
        *last = Some(Instant::now());
        if let Err(error) = self.fetch().await.and_then(|jwks| auth.set_keys(&jwks)) {
            eprintln!("{error}");
        }
    }
}

const MAX_JWKS_BYTES: u64 = 1 << 20;
/// The shortest time between two key reloads.
pub const MIN_KEY_RELOAD: Duration = Duration::from_secs(60);

fn parse_keys(jwks: &str) -> Result<HashMap<String, DecodingKey>, String> {
    let set: JwkSet = serde_json::from_str(jwks).map_err(|e| format!("invalid JWKS: {e}"))?;
    let mut keys = HashMap::new();
    for jwk in &set.keys {
        if let (Some(kid), AlgorithmParameters::RSA(_)) = (&jwk.common.key_id, &jwk.algorithm) {
            let key = DecodingKey::from_jwk(jwk).map_err(|e| format!("JWKS key {kid}: {e}"))?;
            keys.insert(kid.clone(), key);
        }
    }
    if keys.is_empty() {
        return Err("JWKS has no RSA keys with a key ID".into());
    }
    Ok(keys)
}

fn authorize<'c>(
    config: &'c Config,
    claims: &Claims,
    package: &str,
    tag: &str,
    architecture: &str,
) -> Result<Caller<'c>, AuthError> {
    let deny = |message: String| Err(AuthError::Authorize(message));
    let repository = &claims.repository;

    // Pull request events are never configurable, but reject them by name so
    // the message is clear, and catch PR refs under any event.
    if claims.event_name.starts_with("pull_request")
        || claims.git_ref.starts_with("refs/pull/")
        || claims.head_ref.as_deref().is_some_and(|r| !r.is_empty())
    {
        return deny(format!("{repository}: pull request jobs may not pin"));
    }

    let Some(rule) = config.package(package) else {
        return deny(format!("package {package} is not configured"));
    };
    let Some(rule_repository_id) = rule.repository_id else {
        return deny(format!(
            "package {package}'s repository {} was not resolved to an ID when the service \
             started, so it may not pin; see the service log",
            rule.repository.as_deref().unwrap_or_default()
        ));
    };
    if claims.repository_id.parse::<u64>().ok() != Some(rule_repository_id) {
        return deny(format!(
            "repository {repository} (ID {}) may not pin package {package}",
            claims.repository_id
        ));
    }
    let approved = format!("{repository}/{}@{}", rule.workflow, claims.git_ref);
    if claims.workflow_ref != approved {
        return deny(format!(
            "workflow {} is not the approved workflow {}",
            claims.workflow_ref, rule.workflow
        ));
    }
    if !rule.ref_pattern.is_match(&claims.git_ref) {
        return deny(format!("ref {} may not pin {package}", claims.git_ref));
    }
    if claims.environment.as_deref() != Some(rule.environment.as_str()) {
        return deny(format!(
            "the job must run in environment {}, not {}",
            rule.environment,
            claims.environment.as_deref().unwrap_or("none")
        ));
    }
    if !rule
        .events
        .iter()
        .any(|e| event_name(*e) == claims.event_name)
    {
        return deny(format!("event {} may not pin {package}", claims.event_name));
    }
    if !rule.tag_pattern.is_match(tag) {
        return deny(format!("tag {tag} may not be pinned for {package}"));
    }
    // A job running for a tag may pin only that tag.
    if let Some(ref_tag) = claims.git_ref.strip_prefix("refs/tags/")
        && ref_tag != tag
    {
        return deny(format!("a job for tag {ref_tag} may not pin tag {tag}"));
    }
    if !rule.architectures.iter().any(|a| a == architecture) {
        return deny(format!(
            "architecture {architecture} may not be pinned for {package}"
        ));
    }

    Ok(Caller {
        repository_id: rule_repository_id,
        repository: repository.clone(),
        rule,
    })
}

/// The `event_name` claim GitHub sends for each allowed event.
fn event_name(event: Event) -> &'static str {
    match event {
        Event::Release => "release",
        Event::Push => "push",
        Event::WorkflowDispatch => "workflow_dispatch",
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The IDs of accepted tokens, kept in SQLite until the tokens expire.
pub struct UsedTokens(Mutex<Connection>);

impl UsedTokens {
    /// Opens or creates the store in the service's SQLite database.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        Self::init(Connection::open(path)?)
    }

    /// A store that forgets everything when dropped, for tests.
    pub fn in_memory() -> rusqlite::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(connection: Connection) -> rusqlite::Result<Self> {
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS used_tokens (
                jti TEXT PRIMARY KEY NOT NULL,
                expires_at INTEGER NOT NULL
            ) STRICT",
        )?;
        Ok(Self(Mutex::new(connection)))
    }

    /// Records `jti` as used until `expires_at` and forgets tokens that
    /// expired before `now`. Returns false if `jti` was already used.
    fn record(&self, jti: &str, expires_at: u64, now: u64) -> rusqlite::Result<bool> {
        let connection = self.0.lock().unwrap_or_else(|e| e.into_inner());
        connection.execute(
            "DELETE FROM used_tokens WHERE expires_at < ?1",
            [now as i64],
        )?;
        let inserted = connection.execute(
            "INSERT OR IGNORE INTO used_tokens (jti, expires_at) VALUES (?1, ?2)",
            (jti, expires_at as i64),
        )?;
        Ok(inserted == 1)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::{Value, json};

    use super::*;

    const EXPLICIT: &str = include_str!("../testdata/explicit-config.yaml");
    pub(crate) const JWKS: &str = include_str!("../testdata/oidc-test-jwks.json");
    /// A throwaway key that signs test tokens. It has no other use.
    const PRIVATE_KEY: &[u8] = include_bytes!("../testdata/oidc-test-key.pem");
    const AUDIENCE: &str = "https://pinner.example.invalid";
    const PACKAGE: &str = "example.public.dappnode.eth";
    const OTHER_PACKAGE: &str = "other.public.dappnode.eth";
    const ARCH: &str = "linux/amd64";

    /// The explicit rules plus a second package owned by another repository.
    fn config() -> Config {
        let start = EXPLICIT.find("  - name:").unwrap();
        let other = EXPLICIT[start..]
            .replace(PACKAGE, OTHER_PACKAGE)
            .replace("repository_id: 123456789", "repository_id: 555");
        Config::from_yaml(&format!("{EXPLICIT}{other}")).unwrap()
    }

    fn authenticator() -> Authenticator {
        Authenticator::new(JWKS, UsedTokens::in_memory().unwrap()).unwrap()
    }

    /// Claims as GitHub sends them for a release job in the approved
    /// workflow and environment.
    pub(crate) fn claims() -> Value {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = now();
        json!({
            "jti": format!("jti-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
            "iss": GITHUB_ISSUER,
            "aud": AUDIENCE,
            "iat": now,
            "nbf": now,
            "exp": now + 300,
            "sub": "repo:owner/example:environment:ipfs-pin",
            "repository": "owner/example",
            "repository_id": "123456789",
            "repository_owner": "owner",
            "ref": "refs/tags/v0.6.1",
            "ref_type": "tag",
            "workflow_ref": "owner/example/.github/workflows/release.yml@refs/tags/v0.6.1",
            "job_workflow_ref": "owner/example/.github/workflows/release.yml@refs/tags/v0.6.1",
            "event_name": "release",
            "environment": "ipfs-pin",
            "head_ref": "",
            "base_ref": "",
        })
    }

    pub(crate) fn with(changes: Value) -> Value {
        let mut claims = claims();
        for (key, value) in changes.as_object().unwrap() {
            if value.is_null() {
                claims.as_object_mut().unwrap().remove(key);
            } else {
                claims[key] = value.clone();
            }
        }
        claims
    }

    fn sign_with(header: &Header, key: &EncodingKey, claims: &Value) -> String {
        jsonwebtoken::encode(header, claims, key).unwrap()
    }

    pub(crate) fn sign(claims: &Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("test-key".into());
        sign_with(
            &header,
            &EncodingKey::from_rsa_pem(PRIVATE_KEY).unwrap(),
            claims,
        )
    }

    fn check(
        auth: &Authenticator,
        token: &str,
        package: &str,
        tag: &str,
    ) -> Result<u64, AuthError> {
        auth.authorize(&config(), token, package, tag, ARCH)
            .map(|caller| caller.repository_id)
    }

    fn authenticate_error(token: &str) -> String {
        match check(&authenticator(), token, PACKAGE, "v0.6.1") {
            Err(AuthError::Authenticate(message)) => message,
            other => panic!("expected an authentication error, got {other:?}"),
        }
    }

    fn authorize_error(claims: Value, package: &str, tag: &str, arch: &str) -> String {
        match authenticator().authorize(&config(), &sign(&claims), package, tag, arch) {
            Err(AuthError::Authorize(message)) => message,
            other => panic!("expected an authorization error, got {other:?}"),
        }
    }

    #[test]
    fn approved_release_job_is_authorized() {
        let config = config();
        let caller = authenticator()
            .authorize(&config, &sign(&claims()), PACKAGE, "v0.6.1", ARCH)
            .unwrap();
        assert_eq!(caller.repository_id, 123456789);
        assert_eq!(caller.repository, "owner/example");
        assert_eq!(caller.rule.name, PACKAGE);
    }

    #[test]
    fn approved_manual_rerun_from_main_is_authorized() {
        let rerun = with(json!({
            "ref": "refs/heads/main",
            "workflow_ref": "owner/example/.github/workflows/release.yml@refs/heads/main",
            "event_name": "workflow_dispatch",
        }));
        assert!(check(&authenticator(), &sign(&rerun), PACKAGE, "v0.6.0").is_ok());
    }

    #[test]
    fn forged_signature_is_rejected() {
        let genuine = sign(&claims());
        let forged = sign(&with(json!({ "repository_id": "555" })));
        let (head_and_claims, _) = forged.rsplit_once('.').unwrap();
        let (_, signature) = genuine.rsplit_once('.').unwrap();
        let spliced = format!("{head_and_claims}.{signature}");
        assert!(authenticate_error(&spliced).contains("signature"));
    }

    #[test]
    fn symmetric_or_unsigned_tokens_are_rejected() {
        // An attacker who signs with the public key as an HMAC secret.
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some("test-key".into());
        let hmac = sign_with(
            &header,
            &EncodingKey::from_secret(JWKS.as_bytes()).unwrap(),
            &claims(),
        );
        assert!(authenticate_error(&hmac).contains("RS256"));

        let genuine = sign(&claims());
        let (_, rest) = genuine.split_once('.').unwrap();
        let (payload, _) = rest.split_once('.').unwrap();
        // {"alg":"none","kid":"test-key"}
        let unsigned = format!("eyJhbGciOiJub25lIiwia2lkIjoidGVzdC1rZXkifQ.{payload}.");
        authenticate_error(&unsigned);
        authenticate_error("not a token");
    }

    #[test]
    fn unknown_key_is_reported_until_keys_are_reloaded() {
        let auth = Authenticator::new(
            &JWKS.replace("\"test-key\"", "\"old-key\""),
            UsedTokens::in_memory().unwrap(),
        )
        .unwrap();
        let token = sign(&claims());
        assert_eq!(
            check(&auth, &token, PACKAGE, "v0.6.1"),
            Err(AuthError::UnknownKey("test-key".into()))
        );
        auth.set_keys(JWKS).unwrap();
        assert!(check(&auth, &token, PACKAGE, "v0.6.1").is_ok());
    }

    #[test]
    fn wrong_issuer_audience_or_time_is_rejected() {
        let other_issuer = with(json!({ "iss": "https://token.actions.example.invalid" }));
        assert!(authenticate_error(&sign(&other_issuer)).contains("issued"));
        let other_audience = with(json!({ "aud": "https://other.example.invalid" }));
        assert!(authenticate_error(&sign(&other_audience)).contains("audience"));
        let expired = with(json!({ "exp": now() - LEEWAY_SECS - 1 }));
        assert!(authenticate_error(&sign(&expired)).contains("expired"));
        let future = with(json!({ "nbf": now() + LEEWAY_SECS + 60 }));
        assert!(authenticate_error(&sign(&future)).contains("not valid yet"));
        for claim in ["iss", "aud", "exp", "jti", "repository_id", "workflow_ref"] {
            let missing = with(json!({ claim: null }));
            authenticate_error(&sign(&missing));
        }
    }

    #[test]
    fn replayed_token_is_rejected() {
        let auth = authenticator();
        let token = sign(&claims());
        assert!(check(&auth, &token, PACKAGE, "v0.6.1").is_ok());
        assert_eq!(
            check(&auth, &token, PACKAGE, "v0.6.1"),
            Err(AuthError::Authenticate("token was already used".into()))
        );
    }

    #[test]
    fn a_token_refused_authorization_is_still_used_up() {
        let auth = authenticator();
        let token = sign(&claims());
        assert!(matches!(
            check(&auth, &token, OTHER_PACKAGE, "v0.6.1"),
            Err(AuthError::Authorize(_))
        ));
        assert!(matches!(
            check(&auth, &token, PACKAGE, "v0.6.1"),
            Err(AuthError::Authenticate(_))
        ));
    }

    #[test]
    fn used_tokens_survive_a_restart_until_they_expire() {
        let path = std::env::temp_dir().join(format!(
            "release-pinner-used-tokens-{}-{}.sqlite",
            std::process::id(),
            now()
        ));
        let token = sign(&claims());
        {
            let auth = Authenticator::new(JWKS, UsedTokens::open(&path).unwrap()).unwrap();
            assert!(check(&auth, &token, PACKAGE, "v0.6.1").is_ok());
        }
        let used = UsedTokens::open(&path).unwrap();
        let auth = Authenticator::new(JWKS, used).unwrap();
        assert!(matches!(
            check(&auth, &token, PACKAGE, "v0.6.1"),
            Err(AuthError::Authenticate(m)) if m.contains("already used")
        ));

        // Once a token has expired, its ID is forgotten.
        let used = UsedTokens::open(&path).unwrap();
        assert!(used.record("old", 100, 50).unwrap());
        assert!(!used.record("old", 100, 100).unwrap());
        assert!(used.record("other", 1000, 101).unwrap());
        assert!(used.record("old", 2000, 101).unwrap());
        drop((auth, used));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pull_request_jobs_are_rejected() {
        let pr = with(json!({
            "event_name": "pull_request",
            "ref": "refs/pull/7/merge",
            "workflow_ref": "owner/example/.github/workflows/release.yml@refs/pull/7/merge",
            "head_ref": "feature",
        }));
        assert!(authorize_error(pr, PACKAGE, "v0.6.1", ARCH).contains("pull request"));
        // pull_request_target runs on the base branch but for untrusted code.
        let target = with(json!({
            "event_name": "pull_request_target",
            "ref": "refs/heads/main",
            "workflow_ref": "owner/example/.github/workflows/release.yml@refs/heads/main",
            "head_ref": "feature",
        }));
        assert!(authorize_error(target, PACKAGE, "v0.6.1", ARCH).contains("pull request"));
    }

    #[test]
    fn cross_package_requests_are_rejected() {
        let other = authorize_error(claims(), OTHER_PACKAGE, "v0.6.1", ARCH);
        assert!(
            other.contains("may not pin package other.public.dappnode.eth"),
            "{other}"
        );
        let unknown = authorize_error(claims(), "unknown.dappnode.eth", "v0.6.1", ARCH);
        assert!(unknown.contains("not configured"), "{unknown}");
    }

    #[test]
    fn a_renamed_or_different_repository_is_identified_by_id() {
        // Same name, different repository: a deleted and recreated repo.
        let recreated = with(json!({ "repository_id": "999" }));
        assert!(authorize_error(recreated, PACKAGE, "v0.6.1", ARCH).contains("ID 999"));
        // Renamed repository: same ID, new name, still allowed.
        let renamed = with(json!({
            "repository": "owner/renamed",
            "workflow_ref": "owner/renamed/.github/workflows/release.yml@refs/tags/v0.6.1",
        }));
        assert!(check(&authenticator(), &sign(&renamed), PACKAGE, "v0.6.1").is_ok());
    }

    #[test]
    fn a_repository_name_that_was_not_resolved_never_pins() {
        let config = Config::from_yaml(
            &EXPLICIT.replace("repository_id: 123456789", "repository: owner/example"),
        )
        .unwrap();
        let caller = authenticator().authorize(&config, &sign(&claims()), PACKAGE, "v0.6.1", ARCH);
        assert!(
            matches!(&caller, Err(AuthError::Authorize(m)) if m.contains("not resolved")),
            "{caller:?}"
        );
    }

    #[test]
    fn unapproved_workflow_is_rejected() {
        let other_file = with(json!({
            "workflow_ref": "owner/example/.github/workflows/ci.yml@refs/tags/v0.6.1",
        }));
        assert!(authorize_error(other_file, PACKAGE, "v0.6.1", ARCH).contains("ci.yml"));
        // A workflow in another repository that calls into this one.
        let foreign = with(json!({
            "workflow_ref": "attacker/repo/.github/workflows/release.yml@refs/tags/v0.6.1",
        }));
        assert!(authorize_error(foreign, PACKAGE, "v0.6.1", ARCH).contains("approved workflow"));
    }

    #[test]
    fn unapproved_ref_is_rejected() {
        let branch = with(json!({
            "ref": "refs/heads/feature",
            "workflow_ref": "owner/example/.github/workflows/release.yml@refs/heads/feature",
            "event_name": "workflow_dispatch",
        }));
        assert!(authorize_error(branch, PACKAGE, "v0.6.1", ARCH).contains("refs/heads/feature"));
    }

    #[test]
    fn job_outside_the_protected_environment_is_rejected() {
        let none = with(json!({ "environment": null }));
        assert!(authorize_error(none, PACKAGE, "v0.6.1", ARCH).contains("environment ipfs-pin"));
        let other = with(json!({ "environment": "staging" }));
        assert!(authorize_error(other, PACKAGE, "v0.6.1", ARCH).contains("staging"));
    }

    #[test]
    fn disallowed_event_is_rejected() {
        let push = with(json!({ "event_name": "push" }));
        assert!(authorize_error(push, PACKAGE, "v0.6.1", ARCH).contains("event push"));
        let schedule = with(json!({ "event_name": "schedule" }));
        assert!(authorize_error(schedule, PACKAGE, "v0.6.1", ARCH).contains("schedule"));
    }

    #[test]
    fn disallowed_tag_or_architecture_is_rejected() {
        assert!(authorize_error(claims(), PACKAGE, "latest", ARCH).contains("tag latest"));
        // A job for one tag may not pin another.
        assert!(authorize_error(claims(), PACKAGE, "v0.6.0", ARCH).contains("v0.6.0"));
        let arm = authorize_error(claims(), PACKAGE, "v0.6.1", "linux/arm64");
        assert!(arm.contains("linux/arm64"), "{arm}");
    }

    #[test]
    fn errors_map_to_api_steps() {
        let unknown = ErrorResponse::from(AuthError::UnknownKey("k".into()));
        assert_eq!(
            (unknown.step, unknown.operator_action),
            (Step::Authenticate, false)
        );
        let denied = ErrorResponse::from(AuthError::Authorize("no".into()));
        assert_eq!(
            (denied.step, denied.operator_action),
            (Step::Authorize, true)
        );
    }
}
