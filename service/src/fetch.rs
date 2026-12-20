//! Fetches a published release from GitHub and verifies its files in bounded
//! staging (Task 4).
//!
//! Nothing in the release is trusted until it is checked: the release must
//! carry the requested ID and tag, its manifest must name the requested
//! package, version and architecture, its file set must equal the configured
//! one, and every file must match the size and SHA-256 that GitHub reports.
//! Limits are checked against GitHub's sizes before any download and again on
//! every chunk. Staging lives in a private directory that is removed when the
//! [`VerifiedRelease`] or the failed fetch is dropped.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::api::{ErrorResponse, PinRequest, PinnedFile, Step};
use crate::config::{PackageRule, ServiceConfig, is_safe_name};

/// The Dappnode manifest every release must contain.
pub const MANIFEST: &str = "dappnode_package.json";
/// GitHub's REST API.
pub const GITHUB_API: &str = "https://api.github.com";

const MAX_MANIFEST_BYTES: u64 = 1 << 20;
const MAX_RELEASE_JSON_BYTES: u64 = 4 << 20;
/// How often a download re-checks the free-space reserve.
const RESERVE_CHECK_BYTES: u64 = 16 << 20;
const STAGING_PREFIX: &str = "pin-";

/// Downloads releases into staging. One per service: it holds the
/// concurrency cap.
pub struct Fetcher {
    client: reqwest::Client,
    api_base: String,
    staging_dir: PathBuf,
    reserve: u64,
    slots: Arc<Semaphore>,
}

/// A release whose files all passed verification, staged on disk. Dropping
/// it deletes the staged files and frees its concurrency slot.
#[derive(Debug)]
pub struct VerifiedRelease {
    pub release_id: u64,
    pub package: String,
    pub tag: String,
    pub architecture: String,
    pub version: String,
    /// Sorted by name.
    pub files: Vec<PinnedFile>,
    dir: TempDir,
    _slot: OwnedSemaphorePermit,
}

impl VerifiedRelease {
    /// The staging directory holding exactly [`Self::files`].
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

#[derive(Deserialize)]
struct Release {
    id: u64,
    tag_name: String,
    draft: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
    size: u64,
    /// `sha256:<hex>`; null on assets uploaded before GitHub added digests.
    digest: Option<String>,
    state: String,
}

#[derive(Deserialize)]
pub(crate) struct Manifest {
    pub name: String,
    pub version: String,
    /// Dappnode treats a manifest without this field as `linux/amd64` only.
    #[serde(default = "default_architectures")]
    pub architectures: Vec<String>,
}

fn default_architectures() -> Vec<String> {
    vec!["linux/amd64".into()]
}

fn fetch_error(message: impl Into<String>) -> ErrorResponse {
    ErrorResponse::new(Step::Fetch, message)
}

fn verify_error(message: impl Into<String>) -> ErrorResponse {
    ErrorResponse::new(Step::Verify, message)
}

fn capacity_error(message: impl Into<String>) -> ErrorResponse {
    ErrorResponse::new(Step::Capacity, message)
}

impl Fetcher {
    /// Creates the staging directory and removes staging left behind by a
    /// previous run. Only entries this service creates are removed.
    pub fn new(service: &ServiceConfig, api_base: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(&service.staging_dir)?;
        for entry in std::fs::read_dir(&service.staging_dir)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(STAGING_PREFIX)
                && entry.file_type()?.is_dir()
            {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        let client = reqwest::Client::builder()
            .user_agent(concat!(
                "dappnode-release-pinner/",
                env!("CARGO_PKG_VERSION")
            ))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(std::io::Error::other)?;
        Ok(Self {
            client,
            api_base: api_base.trim_end_matches('/').to_owned(),
            staging_dir: service.staging_dir.clone(),
            reserve: service.free_space_reserve_bytes,
            slots: Arc::new(Semaphore::new(service.max_concurrent_pins)),
        })
    }

    /// Fetches and verifies the requested release of `repository_id`, which
    /// must come from the caller's verified token. `package_used_bytes` is
    /// the size of this package's existing pins.
    pub async fn fetch(
        &self,
        repository_id: u64,
        rule: &PackageRule,
        request: &PinRequest,
        package_used_bytes: u64,
    ) -> Result<VerifiedRelease, ErrorResponse> {
        let slot = self.slots.clone().try_acquire_owned().map_err(|_| {
            capacity_error("the service is already running its maximum number of pins")
        })?;
        if !rule.architectures.contains(&request.architecture) {
            return Err(verify_error(format!(
                "architecture {} is not configured for {}",
                request.architecture, rule.name
            )));
        }

        let release = self.checked_release(repository_id, request).await?;
        let assets = index_assets(&release.assets)?;

        let dir = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(&self.staging_dir)
            .map_err(|e| capacity_error(format!("cannot create staging: {e}")))?;

        // The manifest decides the version, and so the expected file names.
        let manifest_asset = *assets
            .get(MANIFEST)
            .ok_or_else(|| verify_error(format!("the release has no {MANIFEST}")))?;
        if manifest_asset.size > MAX_MANIFEST_BYTES.min(rule.limits.max_file_bytes) {
            return Err(capacity_error(format!(
                "{MANIFEST} is {} bytes, over the {MAX_MANIFEST_BYTES}-byte limit",
                manifest_asset.size
            )));
        }
        self.check_free_space(manifest_asset.size)?;
        let manifest_path = self
            .download(repository_id, manifest_asset, dir.path())
            .await?;
        let manifest: Manifest = serde_json::from_slice(
            &tokio::fs::read(&manifest_path)
                .await
                .map_err(|e| capacity_error(format!("staging: {e}")))?,
        )
        .map_err(|e| verify_error(format!("{MANIFEST} is not a valid manifest: {e}")))?;
        if manifest.name != request.package {
            return Err(verify_error(format!(
                "{MANIFEST} names package {}, not {}",
                manifest.name, request.package
            )));
        }
        if request.tag != manifest.version && request.tag != format!("v{}", manifest.version) {
            return Err(verify_error(format!(
                "{MANIFEST} has version {}, which does not match tag {}",
                manifest.version, request.tag
            )));
        }
        if !manifest.architectures.contains(&request.architecture) {
            return Err(verify_error(format!(
                "{MANIFEST} does not list architecture {}",
                request.architecture
            )));
        }

        let expected: BTreeSet<String> = rule
            .expected_files(&manifest.version, &request.architecture)
            .into_iter()
            .collect();
        if let Some(name) = expected.iter().find(|n| !is_safe_name(n)) {
            return Err(verify_error(format!(
                "manifest version {:?} gives the unsafe file name {name:?}",
                manifest.version
            )));
        }
        let missing: Vec<&str> = expected
            .iter()
            .map(String::as_str)
            .filter(|n| !assets.contains_key(n))
            .collect();
        if !missing.is_empty() {
            return Err(verify_error(format!(
                "the release is missing {}",
                missing.join(", ")
            )));
        }
        let extra: Vec<&str> = assets
            .keys()
            .copied()
            .filter(|n| !expected.contains(*n))
            .collect();
        if !extra.is_empty() {
            return Err(verify_error(format!(
                "the release has unexpected files: {}",
                extra.join(", ")
            )));
        }

        // Every check that needs only GitHub's metadata runs before the rest
        // of the transfer starts.
        for asset in assets.values() {
            expected_sha256(asset)?;
        }
        let limits = &rule.limits;
        if let Some(big) = assets.values().find(|a| a.size > limits.max_file_bytes) {
            return Err(capacity_error(format!(
                "{} is {} bytes, over the per-file limit of {}",
                big.name, big.size, limits.max_file_bytes
            )));
        }
        let total: u64 = assets.values().map(|a| a.size).sum();
        if total > limits.max_bundle_bytes {
            return Err(capacity_error(format!(
                "the release is {total} bytes, over the per-bundle limit of {}",
                limits.max_bundle_bytes
            )));
        }
        if package_used_bytes.saturating_add(total) > limits.max_package_bytes {
            return Err(capacity_error(format!(
                "{} already uses {package_used_bytes} bytes; adding {total} would pass its limit of {}",
                rule.name, limits.max_package_bytes
            )));
        }
        self.check_free_space(total - manifest_asset.size)?;

        for asset in assets.values().filter(|a| a.name != MANIFEST) {
            self.download(repository_id, asset, dir.path()).await?;
        }

        let files = assets
            .values()
            .map(|a| PinnedFile {
                name: a.name.clone(),
                size: a.size,
                sha256: expected_sha256(a).expect("checked above"),
            })
            .collect();
        Ok(VerifiedRelease {
            release_id: release.id,
            package: manifest.name,
            tag: release.tag_name,
            architecture: request.architecture.clone(),
            version: manifest.version,
            files,
            dir,
            _slot: slot,
        })
    }

    /// The release's files as GitHub describes them now, sorted by name,
    /// without downloading them. An identical retry compares them with the
    /// record of an earlier pin.
    pub async fn current_files(
        &self,
        repository_id: u64,
        request: &PinRequest,
    ) -> Result<Vec<PinnedFile>, ErrorResponse> {
        let release = self.checked_release(repository_id, request).await?;
        index_assets(&release.assets)?
            .values()
            .map(|a| {
                Ok(PinnedFile {
                    name: a.name.clone(),
                    size: a.size,
                    sha256: expected_sha256(a)?,
                })
            })
            .collect()
    }

    /// The requested release, once it is published under the requested tag.
    async fn checked_release(
        &self,
        repository_id: u64,
        request: &PinRequest,
    ) -> Result<Release, ErrorResponse> {
        let release = self.release(repository_id, request.release_id).await?;
        if release.id != request.release_id {
            return Err(verify_error(format!(
                "GitHub returned release {} for release ID {}",
                release.id, request.release_id
            )));
        }
        if release.tag_name != request.tag {
            return Err(verify_error(format!(
                "release {} has tag {}, not {}",
                release.id, release.tag_name, request.tag
            )));
        }
        if release.draft {
            return Err(verify_error(format!(
                "release {} is not published",
                release.id
            )));
        }
        Ok(release)
    }

    /// The ID of the public repository `owner/name`, or `None` when GitHub
    /// has none by that name. GitHub redirects a renamed repository's old
    /// name, so it resolves to the same ID.
    pub async fn repository_id(&self, repository: &str) -> Result<Option<u64>, String> {
        #[derive(Deserialize)]
        struct Repository {
            id: u64,
        }
        let response = self
            .client
            .get(format!("{}/repos/{repository}", self.api_base))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|e| format!("cannot reach GitHub to look up {repository}: {e}"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(format!(
                "GitHub answered {} for repository {repository}",
                response.status()
            ));
        }
        let body = read_limited(response, MAX_RELEASE_JSON_BYTES).await?;
        serde_json::from_slice::<Repository>(&body)
            .map(|r| Some(r.id))
            .map_err(|e| format!("GitHub sent unexpected JSON for {repository}: {e}"))
    }

    async fn release(&self, repository_id: u64, release_id: u64) -> Result<Release, ErrorResponse> {
        let url = format!(
            "{}/repositories/{repository_id}/releases/{release_id}",
            self.api_base
        );
        let response = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|e| fetch_error(format!("cannot reach GitHub: {e}")))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(fetch_error(format!(
                "GitHub has no published release {release_id} in repository {repository_id}"
            )));
        }
        if !response.status().is_success() {
            return Err(fetch_error(format!(
                "GitHub answered {} for release {release_id}",
                response.status()
            )));
        }
        let body = read_limited(response, MAX_RELEASE_JSON_BYTES)
            .await
            .map_err(fetch_error)?;
        serde_json::from_slice(&body)
            .map_err(|e| fetch_error(format!("GitHub sent unexpected release JSON: {e}")))
    }

    /// Streams one asset into `dir`, stopping as soon as it passes its
    /// reported size or the free-space reserve, and checks its SHA-256.
    async fn download(
        &self,
        repository_id: u64,
        asset: &Asset,
        dir: &Path,
    ) -> Result<PathBuf, ErrorResponse> {
        let name = &asset.name;
        let want = expected_sha256(asset)?;
        let url = format!(
            "{}/repositories/{repository_id}/releases/assets/{}",
            self.api_base, asset.id
        );
        let mut response = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/octet-stream")
            .send()
            .await
            .map_err(|e| fetch_error(format!("{name}: {e}")))?;
        if !response.status().is_success() {
            return Err(fetch_error(format!(
                "{name}: GitHub answered {}",
                response.status()
            )));
        }
        if let Some(length) = response.content_length()
            && length != asset.size
        {
            return Err(verify_error(format!(
                "{name} is {length} bytes, but GitHub reports {}",
                asset.size
            )));
        }

        let path = dir.join(name);
        let staging = |e: std::io::Error| capacity_error(format!("staging {name}: {e}"));
        let mut file = tokio::fs::File::create_new(&path).await.map_err(staging)?;
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        let mut next_check = RESERVE_CHECK_BYTES;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| fetch_error(format!("{name}: {e}")))?
        {
            written += chunk.len() as u64;
            if written > asset.size {
                return Err(verify_error(format!(
                    "{name} is larger than the {} bytes GitHub reports",
                    asset.size
                )));
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(staging)?;
            if written >= next_check {
                self.check_free_space(0)?;
                next_check += RESERVE_CHECK_BYTES;
            }
        }
        file.flush().await.map_err(staging)?;
        if written != asset.size {
            return Err(verify_error(format!(
                "{name} is {written} bytes, but GitHub reports {}",
                asset.size
            )));
        }
        if hex::encode(hasher.finalize()) != want {
            return Err(verify_error(format!(
                "{name}: SHA-256 does not match GitHub"
            )));
        }
        Ok(path)
    }

    /// Fails unless `needed` more bytes fit in staging above the reserve.
    fn check_free_space(&self, needed: u64) -> Result<(), ErrorResponse> {
        let available = fs4::available_space(&self.staging_dir)
            .map_err(|e| capacity_error(format!("cannot read free space: {e}")))?;
        if available < needed.saturating_add(self.reserve) {
            return Err(capacity_error(format!(
                "staging has {available} bytes free; this needs {needed} plus the {}-byte reserve",
                self.reserve
            )));
        }
        Ok(())
    }
}

/// Indexes assets by name, rejecting unsafe, duplicate and unfinished ones.
fn index_assets(assets: &[Asset]) -> Result<BTreeMap<&str, &Asset>, ErrorResponse> {
    let mut by_name = BTreeMap::new();
    for asset in assets {
        if !is_safe_name(&asset.name) {
            return Err(verify_error(format!(
                "the release has an unsafe file name {:?}",
                asset.name
            )));
        }
        if asset.state != "uploaded" {
            return Err(verify_error(format!(
                "{} is not fully uploaded ({})",
                asset.name, asset.state
            )));
        }
        if by_name.insert(asset.name.as_str(), asset).is_some() {
            return Err(verify_error(format!(
                "the release lists {} twice",
                asset.name
            )));
        }
    }
    Ok(by_name)
}

/// The lowercase hex SHA-256 GitHub reports for an asset. Anything else
/// fails closed.
fn expected_sha256(asset: &Asset) -> Result<String, ErrorResponse> {
    asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .map(str::to_owned)
        .ok_or_else(|| verify_error(format!("{} has no SHA-256 digest on GitHub", asset.name)))
}

/// Reads a response body, failing once it passes `limit` bytes.
pub(crate) async fn read_limited(
    mut response: reqwest::Response,
    limit: u64,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if (body.len() + chunk.len()) as u64 > limit {
            return Err(format!("response is larger than {limit} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A fake GitHub release API for tests.
#[cfg(test)]
pub(crate) mod fake_github {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::Router;
    use axum::extract::{Path, State};
    use axum::http::{StatusCode, header};
    use axum::response::{IntoResponse, Redirect, Response};
    use axum::routing::get;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    pub const REPOSITORY_ID: u64 = 7;
    pub const RELEASE_ID: u64 = 42;

    pub struct FakeGitHub {
        pub release: Value,
        pub bodies: HashMap<u64, Vec<u8>>,
        /// Send downloads without a Content-Length, as a chunked stream.
        pub chunked: bool,
        /// How long each download waits before it starts.
        pub delay: Duration,
        /// How many asset downloads were served.
        pub downloads: Arc<AtomicUsize>,
        /// Repository IDs by `owner/name`.
        pub repositories: HashMap<String, u64>,
    }

    /// The release files of `example.public.dappnode.eth` 0.6.1 for
    /// `linux/amd64`, as `testdata/explicit-config.yaml` expects them.
    pub fn good_files() -> Vec<(String, Vec<u8>)> {
        let manifest = json!({
            "name": "example.public.dappnode.eth",
            "version": "0.6.1",
            "architectures": ["linux/amd64"],
            "type": "service"
        });
        // Several 256 KiB import chunks, so chunking affects the CID.
        let image: Vec<u8> = (0..3_000_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        vec![
            (
                "dappnode_package.json".into(),
                manifest.to_string().into_bytes(),
            ),
            ("docker-compose.yml".into(), b"services: {}\n".to_vec()),
            ("avatar.png".into(), vec![0x89, b'P', b'N', b'G', 1, 2, 3]),
            (
                "example.public.dappnode.eth_0.6.1_linux-amd64.txz".into(),
                image,
            ),
        ]
    }

    impl FakeGitHub {
        pub fn new(files: &[(String, Vec<u8>)]) -> Self {
            let mut bodies = HashMap::new();
            let assets: Vec<Value> = files
                .iter()
                .enumerate()
                .map(|(i, (name, bytes))| {
                    let id = 1000 + i as u64;
                    bodies.insert(id, bytes.clone());
                    json!({
                        "id": id,
                        "name": name,
                        "size": bytes.len(),
                        "digest": format!("sha256:{}", hex::encode(Sha256::digest(bytes))),
                        "state": "uploaded",
                    })
                })
                .collect();
            let release = json!({
                "id": RELEASE_ID,
                "tag_name": "v0.6.1",
                "draft": false,
                "prerelease": false,
                "assets": assets,
            });
            Self {
                release,
                bodies,
                chunked: false,
                delay: Duration::ZERO,
                downloads: Arc::default(),
                repositories: HashMap::from([("owner/example".into(), REPOSITORY_ID)]),
            }
        }

        pub fn good() -> Self {
            Self::new(&good_files())
        }

        pub fn asset(&mut self, name: &str) -> &mut Value {
            self.release["assets"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|a| a["name"] == name)
                .unwrap()
        }

        pub fn body(&mut self, name: &str) -> &mut Vec<u8> {
            let id = self.asset(name)["id"].as_u64().unwrap();
            self.bodies.get_mut(&id).unwrap()
        }

        /// Serves the release and returns the API base URL. Asset downloads
        /// redirect to a second path, as GitHub's do.
        pub async fn serve(self) -> String {
            let app = Router::new()
                .route("/repos/{owner}/{name}", get(repository))
                .route("/repositories/{repo}/releases/{id}", get(release))
                .route(
                    "/repositories/{repo}/releases/assets/{id}",
                    get(|Path((repo, id)): Path<(u64, u64)>| async move {
                        if repo != REPOSITORY_ID {
                            return StatusCode::NOT_FOUND.into_response();
                        }
                        Redirect::temporary(&format!("/download/{id}")).into_response()
                    }),
                )
                .route("/download/{id}", get(download))
                .with_state(Arc::new(self));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            base
        }
    }

    async fn repository(
        State(fake): State<Arc<FakeGitHub>>,
        Path((owner, name)): Path<(String, String)>,
    ) -> Response {
        match fake
            .repositories
            .get(&format!("{owner}/{name}").to_lowercase())
        {
            Some(id) => axum::Json(json!({ "id": id, "full_name": format!("{owner}/{name}") }))
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn release(
        State(fake): State<Arc<FakeGitHub>>,
        Path((repo, id)): Path<(u64, u64)>,
    ) -> Response {
        if repo != REPOSITORY_ID || fake.release["id"] != id {
            return StatusCode::NOT_FOUND.into_response();
        }
        axum::Json(fake.release.clone()).into_response()
    }

    async fn download(State(fake): State<Arc<FakeGitHub>>, Path(id): Path<u64>) -> Response {
        fake.downloads.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(fake.delay).await;
        match fake.bodies.get(&id) {
            Some(body) if fake.chunked => {
                let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                    body.chunks(4).map(|c| Ok(c.to_vec())).collect();
                axum::body::Body::from_stream(futures_util::stream::iter(chunks)).into_response()
            }
            Some(body) => (
                [(header::CONTENT_TYPE, "application/octet-stream")],
                body.clone(),
            )
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::fake_github::{FakeGitHub, RELEASE_ID, REPOSITORY_ID};
    use super::*;
    use crate::config::Config;

    pub const PACKAGE: &str = "example.public.dappnode.eth";

    /// The example configuration with staging in `staging` and each
    /// `(from, to)` replacement applied.
    pub fn config(staging: &Path, edits: &[(&str, &str)]) -> Config {
        let mut yaml = include_str!("../testdata/explicit-config.yaml").replace(
            "staging_dir: /var/lib/release-pinner/staging",
            &format!("staging_dir: {}", staging.display()),
        );
        yaml = yaml.replace(
            "free_space_reserve_bytes: 10737418240",
            "free_space_reserve_bytes: 0",
        );
        for (from, to) in edits {
            assert!(yaml.contains(from), "config does not contain {from:?}");
            yaml = yaml.replacen(from, to, 1);
        }
        Config::from_yaml(&yaml).unwrap()
    }

    pub fn request() -> PinRequest {
        PinRequest {
            release_id: RELEASE_ID,
            tag: "v0.6.1".into(),
            package: PACKAGE.into(),
            architecture: "linux/amd64".into(),
        }
    }

    struct Setup {
        staging: TempDir,
        config: Config,
        fetcher: Fetcher,
    }

    async fn setup(fake: FakeGitHub, edits: &[(&str, &str)]) -> Setup {
        let staging = TempDir::new().unwrap();
        let config = config(staging.path(), edits);
        let base = fake.serve().await;
        let fetcher = Fetcher::new(&config.service, &base).unwrap();
        Setup {
            staging,
            config,
            fetcher,
        }
    }

    impl Setup {
        async fn fetch_with(
            &self,
            request: &PinRequest,
            used: u64,
        ) -> Result<VerifiedRelease, ErrorResponse> {
            let rule = self.config.package(PACKAGE).unwrap();
            self.fetcher.fetch(REPOSITORY_ID, rule, request, used).await
        }

        async fn fetch(&self) -> Result<VerifiedRelease, ErrorResponse> {
            self.fetch_with(&request(), 0).await
        }

        /// Fetches, expects a failure at `step` mentioning `text`, and checks
        /// that staging was cleaned.
        async fn rejects(&self, step: Step, text: &str) {
            let error = self.fetch().await.expect_err("fetch should fail");
            assert_eq!(error.step, step, "{error:?}");
            assert!(error.message.contains(text), "{:?}", error.message);
            self.assert_staging_empty();
        }

        fn assert_staging_empty(&self) {
            let left: Vec<_> = std::fs::read_dir(self.staging.path()).unwrap().collect();
            assert!(left.is_empty(), "staging was not cleaned: {left:?}");
        }
    }

    #[tokio::test]
    async fn a_good_release_is_staged_with_verified_files() {
        let files = fake_github::good_files();
        let setup = setup(FakeGitHub::good(), &[]).await;
        let release = setup.fetch().await.unwrap();
        assert_eq!(release.version, "0.6.1");
        let names: Vec<_> = release.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "avatar.png",
                "dappnode_package.json",
                "docker-compose.yml",
                "example.public.dappnode.eth_0.6.1_linux-amd64.txz"
            ]
        );
        for (name, bytes) in &files {
            assert_eq!(&std::fs::read(release.dir().join(name)).unwrap(), bytes);
            let file = release.files.iter().find(|f| &f.name == name).unwrap();
            assert_eq!(file.sha256, hex::encode(Sha256::digest(bytes)));
        }
        drop(release);
        setup.assert_staging_empty();
    }

    #[tokio::test]
    async fn a_modified_file_is_rejected() {
        let mut fake = FakeGitHub::good();
        fake.body("avatar.png")[1] ^= 1;
        setup(fake, &[])
            .await
            .rejects(Step::Verify, "avatar.png: SHA-256 does not match GitHub")
            .await;
    }

    #[tokio::test]
    async fn missing_or_malformed_digests_fail_closed() {
        for digest in [
            serde_json::Value::Null,
            "sha512:00".into(),
            format!("sha256:{}", "A".repeat(64)).into(),
        ] {
            let mut fake = FakeGitHub::good();
            fake.asset("docker-compose.yml")["digest"] = digest;
            setup(fake, &[])
                .await
                .rejects(Step::Verify, "docker-compose.yml has no SHA-256 digest")
                .await;
        }
    }

    #[tokio::test]
    async fn a_body_longer_than_reported_is_cut_off() {
        let mut fake = FakeGitHub::good();
        fake.body("docker-compose.yml")
            .extend_from_slice(b"# more\n");
        setup(fake, &[])
            .await
            .rejects(
                Step::Verify,
                "docker-compose.yml is 20 bytes, but GitHub reports 13",
            )
            .await;

        // Without a Content-Length, the download stops once it passes the size.
        let mut fake = FakeGitHub::good();
        fake.body("docker-compose.yml")
            .extend_from_slice(b"# more\n");
        fake.chunked = true;
        setup(fake, &[])
            .await
            .rejects(
                Step::Verify,
                "docker-compose.yml is larger than the 13 bytes",
            )
            .await;

        let mut fake = FakeGitHub::good();
        fake.body("docker-compose.yml").truncate(5);
        fake.chunked = true;
        setup(fake, &[])
            .await
            .rejects(
                Step::Verify,
                "docker-compose.yml is 5 bytes, but GitHub reports 13",
            )
            .await;
    }

    #[tokio::test]
    async fn the_wrong_architecture_is_rejected() {
        let setup = setup(FakeGitHub::good(), &[]).await;
        let mut arm = request();
        arm.architecture = "linux/arm64".into();
        let error = setup.fetch_with(&arm, 0).await.unwrap_err();
        assert_eq!(error.step, Step::Verify);
        assert!(error.message.contains("linux/arm64 is not configured"));

        // Configured, but the release was built for another architecture.
        let setup = self::setup(
            FakeGitHub::good(),
            &[(
                "architectures: [linux/amd64]",
                "architectures: [linux/amd64, linux/arm64]",
            )],
        )
        .await;
        let error = setup.fetch_with(&arm, 0).await.unwrap_err();
        assert_eq!(error.step, Step::Verify);
        assert!(
            error
                .message
                .contains("does not list architecture linux/arm64")
        );
        setup.assert_staging_empty();
    }

    #[tokio::test]
    async fn the_release_must_match_the_request() {
        let setup = self::setup(FakeGitHub::good(), &[]).await;
        let mut other_tag = request();
        other_tag.tag = "v0.6.2".into();
        let error = setup.fetch_with(&other_tag, 0).await.unwrap_err();
        assert_eq!(error.step, Step::Verify);
        assert!(error.message.contains("has tag v0.6.1, not v0.6.2"));

        let mut other_id = request();
        other_id.release_id = RELEASE_ID + 1;
        assert_eq!(
            setup.fetch_with(&other_id, 0).await.unwrap_err().step,
            Step::Fetch
        );

        let mut fake = FakeGitHub::good();
        fake.release["draft"] = true.into();
        self::setup(fake, &[])
            .await
            .rejects(Step::Verify, "not published")
            .await;
    }

    #[tokio::test]
    async fn the_manifest_must_match_the_request() {
        let cases = [
            (
                r#"{"name":"other.dnp.dappnode.eth","version":"0.6.1"}"#,
                "names package other.dnp.dappnode.eth",
            ),
            (
                r#"{"name":"example.public.dappnode.eth","version":"0.6.2"}"#,
                "version 0.6.2, which does not match tag v0.6.1",
            ),
            ("not json", "not a valid manifest"),
        ];
        for (manifest, text) in cases {
            let mut files = fake_github::good_files();
            files[0].1 = manifest.as_bytes().to_vec();
            setup(FakeGitHub::new(&files), &[])
                .await
                .rejects(Step::Verify, text)
                .await;
        }
    }

    #[tokio::test]
    async fn the_file_set_must_be_exact() {
        let mut files = fake_github::good_files();
        files.retain(|(n, _)| n != "avatar.png");
        setup(FakeGitHub::new(&files), &[])
            .await
            .rejects(Step::Verify, "missing avatar.png")
            .await;

        let mut files = fake_github::good_files();
        files.push(("notes.txt".into(), b"hi".to_vec()));
        setup(FakeGitHub::new(&files), &[])
            .await
            .rejects(Step::Verify, "unexpected files: notes.txt")
            .await;

        let mut files = fake_github::good_files();
        files.push(("avatar.png".into(), b"again".to_vec()));
        setup(FakeGitHub::new(&files), &[])
            .await
            .rejects(Step::Verify, "lists avatar.png twice")
            .await;

        for unsafe_name in ["../avatar.png", ".env", "a/b", ""] {
            let mut files = fake_github::good_files();
            files.push((unsafe_name.into(), b"x".to_vec()));
            setup(FakeGitHub::new(&files), &[])
                .await
                .rejects(Step::Verify, "unsafe file name")
                .await;
        }

        let mut fake = FakeGitHub::good();
        fake.asset("avatar.png")["state"] = "open".into();
        setup(fake, &[])
            .await
            .rejects(Step::Verify, "not fully uploaded")
            .await;
    }

    #[tokio::test]
    async fn an_unsafe_version_cannot_build_a_file_name() {
        let mut files = fake_github::good_files();
        files[0].1 = br#"{"name":"example.public.dappnode.eth","version":"../x"}"#.to_vec();
        let mut fake = FakeGitHub::new(&files);
        fake.release["tag_name"] = "v../x".into();
        let setup = setup(fake, &[]).await;
        let mut request = request();
        request.tag = "v../x".into();
        let error = setup.fetch_with(&request, 0).await.unwrap_err();
        assert_eq!(error.step, Step::Verify);
        assert!(
            error.message.contains("unsafe file name"),
            "{}",
            error.message
        );
        setup.assert_staging_empty();
    }

    #[tokio::test]
    async fn limits_are_enforced_before_transfer() {
        // 3 MB image against a 2 MB file limit.
        setup(
            FakeGitHub::good(),
            &[
                ("max_file_bytes: 2147483648", "max_file_bytes: 2000000"),
                ("max_bundle_bytes: 2684354560", "max_bundle_bytes: 2000000"),
            ],
        )
        .await
        .rejects(Step::Capacity, "over the per-file limit of 2000000")
        .await;

        setup(
            FakeGitHub::good(),
            &[
                ("max_file_bytes: 2147483648", "max_file_bytes: 3000010"),
                ("max_bundle_bytes: 2684354560", "max_bundle_bytes: 3000010"),
            ],
        )
        .await
        .rejects(Step::Capacity, "over the per-bundle limit of 3000010")
        .await;

        let setup = self::setup(FakeGitHub::good(), &[]).await;
        let error = setup
            .fetch_with(&request(), 21474836480 - 1000)
            .await
            .unwrap_err();
        assert_eq!(error.step, Step::Capacity);
        assert!(
            error.message.contains("would pass its limit"),
            "{}",
            error.message
        );
        setup.assert_staging_empty();

        setup_with_reserve(u64::MAX / 2)
            .await
            .rejects(Step::Capacity, "reserve")
            .await;
    }

    async fn setup_with_reserve(reserve: u64) -> Setup {
        let mut setup = setup(FakeGitHub::good(), &[]).await;
        setup.fetcher.reserve = reserve;
        setup
    }

    #[tokio::test]
    async fn the_concurrency_cap_refuses_extra_pins() {
        let setup = setup(FakeGitHub::good(), &[]).await;
        let first = setup.fetch().await.unwrap();
        let error = setup.fetch().await.unwrap_err();
        assert_eq!(error.step, Step::Capacity);
        assert!(error.message.contains("maximum number of pins"));
        drop(first);
        setup.fetch().await.unwrap();
    }

    #[tokio::test]
    async fn stale_staging_is_removed_on_start() {
        let staging = TempDir::new().unwrap();
        std::fs::create_dir(staging.path().join("pin-crashed")).unwrap();
        std::fs::write(staging.path().join("pin-crashed/a"), b"x").unwrap();
        std::fs::write(staging.path().join("keep.txt"), b"x").unwrap();
        let config = config(staging.path(), &[]);
        Fetcher::new(&config.service, GITHUB_API).unwrap();
        assert!(!staging.path().join("pin-crashed").exists());
        assert!(staging.path().join("keep.txt").exists());
    }
}
