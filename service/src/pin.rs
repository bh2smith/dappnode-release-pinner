//! Imports verified files into Kubo, pins the directory and records it
//! (Task 5), one request at a time per release and safe to retry (Task 6).
//!
//! [`Pinner`] serializes requests by repository ID, package, tag and
//! architecture. An identical retry reuses the recorded pin after checking
//! that GitHub still describes the same files; changed assets or a replaced
//! release are refused. Transient failures retry with bounded backoff, and
//! after a failed import the service first checks whether Kubo pinned the
//! expected CID anyway, because a lost or late answer can hide a success.
//!
//! Only the separate operator listener can remove pins or collect garbage.

pub(crate) mod inventory;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::multipart::{Form, Part};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;

use crate::api::{ErrorResponse, PinRequest, PinResponse, PinnedFile, StatusResponse, Step};
use crate::config::PackageRule;
use crate::fetch::{Fetcher, VerifiedRelease, read_limited};

/// Fixed import settings, so the same files give the same CID on any Kubo
/// node whatever its `Import` configuration. They match Kubo's
/// `legacy-cid-v0` profile (IPIP-499), as the Dappnode SDK uses: the Dappnode
/// installer rejects raw-leaf files ("Expected type: file, got: raw"), so the
/// newer `unixfs-v1-2025` profile gives CIDs it cannot install. Kubo ignores
/// options it does not know, so the node must support all of them.
pub const IMPORT_OPTIONS: &[(&str, &str)] = &[
    ("cid-version", "0"),
    ("hash", "sha2-256"),
    ("raw-leaves", "false"),
    ("chunker", "size-262144"),
    ("max-file-links", "174"),
    ("trickle", "false"),
    ("inline", "false"),
    ("wrap-with-directory", "true"),
    // Pin in the same call, so garbage collection cannot remove the blocks
    // between import and pin.
    ("pin", "true"),
    // Progress lines keep the response alive while large files import.
    ("progress", "true"),
];

/// The oldest Kubo release, as (major, minor), that the import settings are
/// tested with. Kubo ignores add options it does not know, so an older node
/// could import with other settings and give CIDs the installer cannot use.
pub const MIN_KUBO_VERSION: (u64, u64) = (0, 43);

/// Whether a Kubo version such as `0.43.1` is at least [`MIN_KUBO_VERSION`].
pub fn is_supported_kubo(version: &str) -> bool {
    let mut parts = version.split(['.', '-']).map(str::parse::<u64>);
    match (parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= MIN_KUBO_VERSION,
        _ => false,
    }
}

/// The waits between attempts at a step that may succeed on retry:
/// fetching, pinning and recording. Other failures are final.
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

const MAX_RPC_RESPONSE_BYTES: u64 = 1 << 20;
const MAX_ADD_LINE_BYTES: usize = 64 << 10;

/// Kubo's RPC API.
pub struct Kubo {
    client: reqwest::Client,
    api: String,
}

fn pin_error(message: impl Into<String>) -> ErrorResponse {
    ErrorResponse::new(Step::Pin, message)
}

fn record_error(message: impl Into<String>) -> ErrorResponse {
    ErrorResponse::new(Step::Record, message)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RepoStat {
    repo_size: u64,
    storage_max: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct KuboVersion {
    version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AddLine {
    name: String,
    hash: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LsOutput {
    objects: Vec<LsObject>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LsObject {
    links: Vec<LsLink>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LsLink {
    name: String,
    hash: String,
    size: u64,
    #[serde(rename = "Type")]
    kind: u8,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PinLs {
    // Kubo returns {} for an empty pin type.
    #[serde(default)]
    keys: BTreeMap<String, PinLsKey>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PinLsKey {
    #[serde(rename = "Type")]
    kind: String,
}

/// UnixFS link type of a file.
const UNIXFS_FILE: u8 = 2;

impl Kubo {
    pub fn new(api_url: &str) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(300))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            api: api_url.trim_end_matches('/').to_owned(),
        })
    }

    fn url(&self, command: &str) -> String {
        format!("{}/api/v0/{command}", self.api)
    }

    /// Calls a command with a small JSON answer.
    async fn rpc<T: for<'de> Deserialize<'de>>(
        &self,
        command: &str,
        args: &[(&str, &str)],
    ) -> Result<T, String> {
        let response = self
            .client
            .post(self.url(command))
            .query(args)
            .send()
            .await
            .map_err(|e| format!("{command}: {e}"))?;
        let status = response.status();
        let body = read_limited(response, MAX_RPC_RESPONSE_BYTES)
            .await
            .map_err(|e| format!("{command}: {e}"))?;
        if !status.is_success() {
            return Err(format!("{command}: {}", kubo_message(&body)));
        }
        serde_json::from_slice(&body).map_err(|e| format!("{command}: unexpected answer: {e}"))
    }

    /// The node's Kubo version, such as `0.43.1`.
    pub async fn version(&self) -> Result<String, String> {
        self.rpc::<KuboVersion>("version", &[])
            .await
            .map(|v| v.version)
    }

    /// Warns when a release takes Kubo's repository past its
    /// `Datastore.StorageMax`. Kubo itself does not enforce that setting;
    /// it only triggers garbage collection. Dappnode nodes routinely sit
    /// above its 10 GB default, so refusing there would block every pin. The
    /// free-space reserve and the per-package limits bound what pins use.
    async fn warn_over_storage_max(&self, bytes: u64) {
        let Ok(stat) = self
            .rpc::<RepoStat>("repo/stat", &[("size-only", "true")])
            .await
        else {
            return;
        };
        if stat.repo_size.saturating_add(bytes) > stat.storage_max {
            eprintln!(
                "warning: the IPFS node holds {} bytes, over its Datastore.StorageMax of {}; \
                 pinning {bytes} more anyway",
                stat.repo_size, stat.storage_max
            );
        }
    }

    /// Imports and pins the release, then checks the pin.
    async fn add(&self, release: &VerifiedRelease) -> Result<String, ErrorResponse> {
        let (cid, file_cids) = self.import(release, false).await?;
        self.check(&cid, release, &file_cids).await?;
        Ok(cid)
    }

    /// Returns the release's CID if Kubo already holds it pinned and
    /// complete, such as after an add whose answer was lost. Computes the
    /// expected CID without storing anything.
    async fn reconcile(&self, release: &VerifiedRelease) -> Result<String, ErrorResponse> {
        let (cid, file_cids) = self.import(release, true).await?;
        self.check(&cid, release, &file_cids).await?;
        Ok(cid)
    }

    /// Whether `cid` is pinned recursively.
    async fn is_pinned(&self, cid: &str) -> Result<bool, ErrorResponse> {
        let response = self
            .client
            .post(self.url("pin/ls"))
            .query(&[("arg", cid), ("type", "recursive")])
            .send()
            .await
            .map_err(|e| pin_error(format!("pin/ls: {e}")))?;
        let status = response.status();
        let body = read_limited(response, MAX_RPC_RESPONSE_BYTES)
            .await
            .map_err(|e| pin_error(format!("pin/ls: {e}")))?;
        if !status.is_success() {
            let message = kubo_message(&body);
            if message.contains("is not pinned") {
                return Ok(false);
            }
            return Err(pin_error(format!("pin/ls: {message}")));
        }
        let pins: PinLs = serde_json::from_slice(&body)
            .map_err(|e| pin_error(format!("pin/ls: unexpected answer: {e}")))?;
        Ok(pins.keys.get(cid).is_some_and(|k| k.kind == "recursive"))
    }

    /// Imports the staged files as one directory and returns the CIDs of the
    /// directory and of each file. Pins the directory recursively unless
    /// `only_hash` is set, which stores nothing.
    async fn import(
        &self,
        release: &VerifiedRelease,
        only_hash: bool,
    ) -> Result<(String, BTreeMap<String, String>), ErrorResponse> {
        let mut options = IMPORT_OPTIONS.to_vec();
        if only_hash {
            for option in &mut options {
                if option.0 == "pin" {
                    option.1 = "false";
                }
            }
            options.push(("only-hash", "true"));
        }
        let mut form = Form::new();
        for file in &release.files {
            let handle = tokio::fs::File::open(release.dir().join(&file.name))
                .await
                .map_err(|e| pin_error(format!("staging {}: {e}", file.name)))?;
            let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(handle));
            let part = Part::stream_with_length(body, file.size)
                .file_name(file.name.clone())
                .mime_str("application/octet-stream")
                .map_err(|e| pin_error(e.to_string()))?;
            form = form.part("file", part);
        }
        let mut response = self
            .client
            .post(self.url("add"))
            .query(&options)
            .multipart(form)
            .send()
            .await
            .map_err(|e| pin_error(format!("add: {e}")))?;
        if !response.status().is_success() {
            let body = read_limited(response, MAX_RPC_RESPONSE_BYTES)
                .await
                .unwrap_or_default();
            return Err(pin_error(format!("add: {}", kubo_message(&body))));
        }

        // One JSON object per line; progress lines carry no hash.
        let mut hashes = BTreeMap::new();
        let mut line = Vec::new();
        let mut handle_line = |line: &[u8]| -> Result<(), ErrorResponse> {
            if line.iter().all(u8::is_ascii_whitespace) {
                return Ok(());
            }
            let entry: AddLine = serde_json::from_slice(line)
                .map_err(|_| pin_error(format!("add: {}", kubo_message(line))))?;
            if let Some(hash) = entry.hash {
                hashes.insert(entry.name, hash);
            }
            Ok(())
        };
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| pin_error(format!("add: {e}")))?
        {
            for &byte in chunk.iter() {
                if byte == b'\n' {
                    handle_line(&line)?;
                    line.clear();
                } else if line.len() < MAX_ADD_LINE_BYTES {
                    line.push(byte);
                } else {
                    return Err(pin_error("add: Kubo sent an overlong line"));
                }
            }
        }
        handle_line(&line)?;

        let root = hashes
            .remove("")
            .ok_or_else(|| pin_error("add: Kubo did not report the directory CID"))?;
        Ok((root, hashes))
    }

    /// Checks that `cid` is pinned recursively and lists exactly the verified
    /// files with the CIDs and sizes the import reported.
    async fn check(
        &self,
        cid: &str,
        release: &VerifiedRelease,
        file_cids: &BTreeMap<String, String>,
    ) -> Result<(), ErrorResponse> {
        if !self.is_pinned(cid).await? {
            return Err(pin_error(format!("{cid} is not pinned recursively")));
        }

        let path = format!("/ipfs/{cid}");
        let ls: LsOutput = self
            .rpc("ls", &[("arg", &path), ("size", "true")])
            .await
            .map_err(pin_error)?;
        let [object] = ls.objects.as_slice() else {
            return Err(pin_error(format!("ls {cid}: expected one directory")));
        };
        let mut links: Vec<&LsLink> = object.links.iter().collect();
        links.sort_by(|a, b| a.name.cmp(&b.name));
        let matches = links.len() == release.files.len()
            && links.iter().zip(&release.files).all(|(link, file)| {
                link.name == file.name
                    && link.size == file.size
                    && link.kind == UNIXFS_FILE
                    && file_cids.get(&file.name) == Some(&link.hash)
            });
        if !matches {
            return Err(pin_error(format!(
                "{cid} does not hold exactly the verified files"
            )));
        }
        Ok(())
    }
}

/// Kubo's error message from an error body, or the body itself.
fn kubo_message(body: &[u8]) -> String {
    #[derive(Deserialize)]
    struct KuboError {
        #[serde(rename = "Message")]
        message: String,
    }
    serde_json::from_slice::<KuboError>(body)
        .map(|e| e.message)
        .unwrap_or_else(|_| String::from_utf8_lossy(body).trim().to_owned())
}

/// Serves pin requests for one service. Requests for the same repository,
/// package, tag and architecture run one at a time, so concurrent retries
/// wait for the first and then reuse its pin.
pub struct Pinner {
    fetcher: Fetcher,
    kubo: Kubo,
    store: Store,
    installer_base: String,
    locks: Locks,
    // CI imports can overlap each other, but never an operator mutation.
    maintenance: tokio::sync::RwLock<()>,
}

impl Pinner {
    pub fn new(fetcher: Fetcher, kubo: Kubo, store: Store, installer_base: &str) -> Self {
        Self {
            fetcher,
            kubo,
            store,
            installer_base: installer_base.to_owned(),
            locks: Locks::default(),
            maintenance: Default::default(),
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Pins the requested release of `repository_id`, which must come from
    /// the caller's verified token, or returns the existing pin of the same
    /// release. Run it to completion even if the caller goes away: a
    /// dropped future can leave a pin without a record until the next retry.
    pub async fn request(
        &self,
        repository_id: u64,
        rule: &PackageRule,
        request: &PinRequest,
    ) -> Result<PinResponse, ErrorResponse> {
        let _turn = self
            .locks
            .lock((
                repository_id,
                request.package.clone(),
                request.tag.clone(),
                request.architecture.clone(),
            ))
            .await;
        let _guard = self.maintenance.read().await;
        let existing = with_retries(|| async {
            self.store
                .get(
                    repository_id,
                    &request.package,
                    &request.tag,
                    &request.architecture,
                )
                .map_err(record_error)
        })
        .await?;
        let mut used =
            with_retries(|| async { self.store.package_bytes(&rule.name).map_err(record_error) })
                .await?;

        if let Some(existing) = existing {
            // Compare GitHub's current metadata with the record instead of
            // downloading the release again.
            let files = with_retries(|| self.fetcher.current_files(repository_id, request)).await?;
            existing.same_release(&PinRecord {
                release_id: request.release_id,
                files,
                ..existing.clone()
            })?;
            if with_retries(|| self.kubo.is_pinned(&existing.cid)).await? {
                return Ok(PinResponse::new(&existing.cid, &self.installer_base));
            }
            // The pin is gone, such as after an operator removed it. Pin the
            // same files again; the record requires the same CID.
            eprintln!(
                "{} {}: recorded pin {} is gone from Kubo; pinning it again",
                request.package, request.tag, existing.cid
            );
            used = used.saturating_sub(existing.total_bytes());
        }

        let release =
            with_retries(|| self.fetcher.fetch(repository_id, rule, request, used)).await?;
        pin(
            &self.kubo,
            &self.store,
            repository_id,
            release,
            &self.installer_base,
        )
        .await
    }
}

/// The repository ID, package, tag and architecture of a release.
type ReleaseKey = (u64, String, String, String);

/// One lock per release that has a request in progress.
#[derive(Default)]
struct Locks(Mutex<HashMap<ReleaseKey, Weak<tokio::sync::Mutex<()>>>>);

impl Locks {
    async fn lock(&self, key: ReleaseKey) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(&key).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(key, Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }
}

/// Whether a failure at `step` may pass on retry. Authentication fails the
/// same way every time, and the rest need an operator.
fn is_transient(step: Step) -> bool {
    matches!(step, Step::Fetch | Step::Pin | Step::Record)
}

/// Runs `attempt` until it succeeds, fails for good, or runs out of
/// [`RETRY_DELAYS`].
async fn with_retries<T, F, Fut>(mut attempt: F) -> Result<T, ErrorResponse>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ErrorResponse>>,
{
    let mut delays = RETRY_DELAYS.iter();
    loop {
        match attempt().await {
            Err(error) if is_transient(error.step) => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                log_retry(&error, *delay);
                tokio::time::sleep(*delay).await;
            }
            result => return result,
        }
    }
}

fn log_retry(error: &ErrorResponse, delay: Duration) {
    eprintln!(
        "retrying in {}s after a {:?} failure: {}",
        delay.as_secs(),
        error.step,
        error.message
    );
}

/// Pins a verified release and records it. Success is returned only after
/// the record is saved. The staged files are deleted when this returns.
pub async fn pin(
    kubo: &Kubo,
    store: &Store,
    repository_id: u64,
    release: VerifiedRelease,
    installer_base: &str,
) -> Result<PinResponse, ErrorResponse> {
    let record = |cid: String| PinRecord {
        repository_id,
        package: release.package.clone(),
        tag: release.tag.clone(),
        architecture: release.architecture.clone(),
        release_id: release.release_id,
        cid,
        files: release.files.clone(),
    };
    // Refuse a changed release before it adds a pin no record will own.
    if let Some(existing) = select(
        &store.connection.lock().unwrap(),
        repository_id,
        &release.package,
        &release.tag,
        &release.architecture,
    )
    .map_err(record_error)?
    {
        existing.same_release(&record(existing.cid.clone()))?;
    }
    kubo.warn_over_storage_max(release.total_bytes()).await;

    let mut delays = RETRY_DELAYS.iter();
    let cid = loop {
        let error = match kubo.add(&release).await {
            Ok(cid) => break cid,
            Err(error) => error,
        };
        let Some(delay) = delays.next().filter(|_| is_transient(error.step)) else {
            return Err(error);
        };
        log_retry(&error, *delay);
        tokio::time::sleep(*delay).await;
        // A timed-out add may have finished, or may still finish, in Kubo.
        // Add again only if the expected CID is not pinned by now.
        if let Ok(cid) = kubo.reconcile(&release).await {
            eprintln!("{cid}: Kubo had pinned it although the add failed");
            break cid;
        }
    };
    with_retries(|| async { store.insert(&record(cid.clone())) }).await?;
    Ok(PinResponse::new(&cid, installer_base))
}

/// A pinned release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinRecord {
    pub repository_id: u64,
    pub package: String,
    pub tag: String,
    pub architecture: String,
    pub release_id: u64,
    pub cid: String,
    /// Sorted by name.
    pub files: Vec<PinnedFile>,
}

impl PinRecord {
    pub fn status(&self, installer_base: &str) -> StatusResponse {
        StatusResponse {
            release_id: self.release_id,
            pin: PinResponse::new(&self.cid, installer_base),
            files: self.files.clone(),
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Fails unless `other` is the same release with the same files and CID.
    fn same_release(&self, other: &PinRecord) -> Result<(), ErrorResponse> {
        if self.release_id != other.release_id {
            return Err(ErrorResponse::new(
                Step::Verify,
                format!(
                    "{} is already pinned from release {}, not {}",
                    self.tag, self.release_id, other.release_id
                ),
            ));
        }
        if self.files != other.files || self.cid != other.cid {
            return Err(ErrorResponse::new(
                Step::Verify,
                format!("the assets of {} changed after it was pinned", self.tag),
            ));
        }
        Ok(())
    }
}

/// Pin records in SQLite. One record per repository, package, tag and
/// architecture; a record is never changed or replaced.
pub struct Store {
    connection: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, String> {
        let connection =
            Connection::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        // The used-token store shares this file through its own connection.
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS pins (
                    repository_id INTEGER NOT NULL,
                    package TEXT NOT NULL,
                    tag TEXT NOT NULL,
                    architecture TEXT NOT NULL,
                    release_id INTEGER NOT NULL,
                    cid TEXT NOT NULL,
                    files TEXT NOT NULL,
                    total_bytes INTEGER NOT NULL,
                    pinned_at INTEGER NOT NULL,
                    PRIMARY KEY (repository_id, package, tag, architecture)
                ) STRICT;
                CREATE TABLE IF NOT EXISTS removed (cid TEXT PRIMARY KEY) STRICT;
                CREATE VIEW IF NOT EXISTS active_pins AS
                    SELECT * FROM pins WHERE cid NOT IN (SELECT cid FROM removed);
                CREATE TABLE IF NOT EXISTS repositories (
                    name TEXT PRIMARY KEY NOT NULL,
                    repository_id INTEGER NOT NULL
                ) STRICT;",
            )
            .map_err(|e| format!("cannot create the pins tables: {e}"))?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    /// The ID the repository `owner/name` had when the service first
    /// resolved it. Remembers `resolved` when there is none yet.
    pub fn first_repository_id(&self, repository: &str, resolved: u64) -> Result<u64, String> {
        // GitHub names are case-insensitive.
        let name = repository.to_ascii_lowercase();
        let connection = self.connection.lock().unwrap();
        connection
            .execute(
                "INSERT OR IGNORE INTO repositories VALUES (?1, ?2)",
                params![name, resolved as i64],
            )
            .and_then(|_| {
                connection.query_row(
                    "SELECT repository_id FROM repositories WHERE name = ?1",
                    [&name],
                    |row| row.get::<_, i64>(0),
                )
            })
            .map(|id| id as u64)
            .map_err(|e| format!("cannot record the ID of repository {repository}: {e}"))
    }

    pub fn get(
        &self,
        repository_id: u64,
        package: &str,
        tag: &str,
        architecture: &str,
    ) -> Result<Option<PinRecord>, String> {
        let connection = self.connection.lock().unwrap();
        let record = select(&connection, repository_id, package, tag, architecture)?;
        if let Some(pin) = &record
            && connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM removed WHERE cid = ?1)",
                    [&pin.cid],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|e| e.to_string())?
        {
            return Ok(None);
        }
        Ok(record)
    }

    /// The total size of every pinned release of `package`.
    pub fn package_bytes(&self, package: &str) -> Result<u64, String> {
        let connection = self.connection.lock().unwrap();
        connection
            .query_row(
                "SELECT COALESCE(SUM(total_bytes), 0) FROM active_pins WHERE package = ?1",
                [package],
                |row| row.get::<_, i64>(0),
            )
            .map(|bytes| bytes as u64)
            .map_err(|e| e.to_string())
    }

    /// Saves a new record. Saving an identical record again succeeds; a
    /// different one for the same release key is rejected.
    pub fn insert(&self, record: &PinRecord) -> Result<(), ErrorResponse> {
        let mut connection = self.connection.lock().unwrap();
        let failed = |e: rusqlite::Error| record_error(e.to_string());
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let existing = select(
            &transaction,
            record.repository_id,
            &record.package,
            &record.tag,
            &record.architecture,
        )
        .map_err(record_error)?;
        // Keep the original digests even after an unpin. A rerun may restore
        // the exact same release, never replace it under the same tag.
        transaction
            .execute("DELETE FROM removed WHERE cid = ?1", [&record.cid])
            .map_err(failed)?;
        if let Some(existing) = existing {
            existing.same_release(record)?;
            return transaction.commit().map_err(failed);
        }
        let pinned_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        transaction
            .execute(
                "INSERT INTO pins VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    record.repository_id as i64,
                    record.package,
                    record.tag,
                    record.architecture,
                    record.release_id as i64,
                    record.cid,
                    serde_json::to_string(&record.files).expect("files serialize"),
                    record.total_bytes() as i64,
                    pinned_at,
                ],
            )
            .map_err(failed)?;
        transaction.commit().map_err(failed)
    }
}

fn select(
    connection: &Connection,
    repository_id: u64,
    package: &str,
    tag: &str,
    architecture: &str,
) -> Result<Option<PinRecord>, String> {
    connection
        .query_row(
            "SELECT release_id, cid, files FROM pins
             WHERE repository_id = ?1 AND package = ?2 AND tag = ?3 AND architecture = ?4",
            params![repository_id as i64, package, tag, architecture],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|e| e.to_string())?
        .map(|(release_id, cid, files)| {
            Ok(PinRecord {
                repository_id,
                package: package.to_owned(),
                tag: tag.to_owned(),
                architecture: architecture.to_owned(),
                release_id: release_id as u64,
                cid,
                files: serde_json::from_str(&files)
                    .map_err(|e| format!("stored files are unreadable: {e}"))?,
            })
        })
        .transpose()
}

/// These tests run a real Kubo daemon: `ipfs` on `PATH`, or `KUBO_BIN`.
#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};

    use tempfile::TempDir;

    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::http::{StatusCode, Uri, header};
    use axum::response::{IntoResponse, Response};

    use super::*;
    use crate::fetch::fake_github::{self, FakeGitHub, REPOSITORY_ID};
    use crate::fetch::tests::{PACKAGE, config, request};

    const INSTALLER: &str = "http://my.dappnode/installer/public/";

    fn kubo_bin() -> PathBuf {
        std::env::var_os("KUBO_BIN").map_or_else(|| "ipfs".into(), PathBuf::from)
    }

    /// An offline Kubo daemon in a temporary repository.
    pub(crate) struct Daemon {
        repo: TempDir,
        child: Child,
        pub(crate) api: String,
        /// Pins `ipfs init` made, such as the empty directory.
        initial_pins: Vec<String>,
    }

    impl Daemon {
        /// Starts a daemon whose own import defaults come from `profile`, so
        /// tests can show that the service's fixed settings win.
        pub(crate) fn start(profile: &str, storage_max: Option<&str>) -> Self {
            let repo = TempDir::new().unwrap();
            let ipfs = |args: &[&str]| {
                let status = Command::new(kubo_bin())
                    .args(args)
                    .env("IPFS_PATH", repo.path())
                    .stdout(Stdio::null())
                    .status()
                    .expect("run Kubo; install it or set KUBO_BIN");
                assert!(status.success(), "ipfs {args:?} failed");
            };
            ipfs(&["init", "--profile", &format!("test,{profile}")]);
            ipfs(&["config", "Addresses.API", "/ip4/127.0.0.1/tcp/0"]);
            if let Some(max) = storage_max {
                ipfs(&["config", "Datastore.StorageMax", max]);
            }
            let listed = Command::new(kubo_bin())
                .args(["pin", "ls", "--type=recursive", "-q"])
                .env("IPFS_PATH", repo.path())
                .output()
                .unwrap();
            let initial_pins = String::from_utf8(listed.stdout)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
            let mut child = Command::new(kubo_bin())
                .args(["daemon", "--offline"])
                .env("IPFS_PATH", repo.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let api_file = repo.path().join("api");
            for _ in 0..200 {
                if let Ok(addr) = std::fs::read_to_string(&api_file) {
                    // `/ip4/127.0.0.1/tcp/<port>`
                    let port = addr.trim().rsplit('/').next().unwrap().to_owned();
                    return Self {
                        repo,
                        child,
                        api: format!("http://127.0.0.1:{port}"),
                        initial_pins,
                    };
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
            panic!("Kubo did not start");
        }

        pub(crate) fn kubo(&self) -> Kubo {
            Kubo::new(&self.api).unwrap()
        }

        /// The CIDs pinned recursively since the daemon started.
        pub(crate) async fn recursive_pins(&self) -> Vec<String> {
            let pins: PinLs = self
                .kubo()
                .rpc("pin/ls", &[("type", "recursive")])
                .await
                .unwrap();
            pins.keys
                .into_keys()
                .filter(|cid| !self.initial_pins.contains(cid))
                .collect()
        }

        /// The CID the Kubo CLI gives `files` as a wrapped directory under the
        /// daemon's profile, computed without the service's code.
        fn cli_cid(&self, files: &[(String, Vec<u8>)]) -> String {
            let dir = TempDir::new().unwrap();
            let paths: Vec<_> = files
                .iter()
                .map(|(name, bytes)| {
                    std::fs::write(dir.path().join(name), bytes).unwrap();
                    name.clone()
                })
                .collect();
            let out = Command::new(kubo_bin())
                .args(["add", "--offline", "-n", "-Q", "-w"])
                .args(&paths)
                .current_dir(dir.path())
                .env("IPFS_PATH", self.repo.path())
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }
    }

    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    struct Setup {
        _staging: TempDir,
        db_dir: TempDir,
        config: crate::config::Config,
        fetcher: Fetcher,
        store: Store,
    }

    async fn setup(fake: FakeGitHub) -> Setup {
        let staging = TempDir::new().unwrap();
        let config = config(staging.path(), &[]);
        let fetcher = Fetcher::new(&config.service, &fake.serve().await).unwrap();
        let db_dir = TempDir::new().unwrap();
        let store = Store::open(&db_dir.path().join("pins.sqlite")).unwrap();
        Setup {
            _staging: staging,
            db_dir,
            config,
            fetcher,
            store,
        }
    }

    impl Setup {
        async fn pin(&self, daemon: &Daemon) -> Result<PinResponse, ErrorResponse> {
            let rule = self.config.package(PACKAGE).unwrap();
            let release = self
                .fetcher
                .fetch(REPOSITORY_ID, rule, &request(), 0)
                .await
                .unwrap();
            pin(
                &daemon.kubo(),
                &self.store,
                REPOSITORY_ID,
                release,
                INSTALLER,
            )
            .await
        }

        fn record(&self) -> Option<PinRecord> {
            self.store
                .get(REPOSITORY_ID, PACKAGE, "v0.6.1", "linux/amd64")
                .unwrap()
        }
    }

    #[tokio::test]
    async fn pins_the_same_cid_whatever_the_node_defaults() {
        let legacy = Daemon::start("legacy-cid-v0", None);
        let modern = Daemon::start("unixfs-v1-2025", None);
        let expected = legacy.cli_cid(&fake_github::good_files());
        // Matching the legacy CLI also means no file is a raw leaf, which the
        // Dappnode installer rejects.
        assert!(expected.starts_with("Qm"), "{expected}");

        for daemon in [&legacy, &modern] {
            let setup = setup(FakeGitHub::good()).await;
            let response = setup.pin(daemon).await.unwrap();
            assert_eq!(response, PinResponse::new(&expected, INSTALLER));
            assert_eq!(
                daemon.recursive_pins().await,
                std::slice::from_ref(&expected)
            );

            let record = setup.record().unwrap();
            assert_eq!(record.cid, expected);
            assert_eq!(record.release_id, fake_github::RELEASE_ID);
            let names: Vec<_> = record.files.iter().map(|f| f.name.as_str()).collect();
            let mut sorted = names.clone();
            sorted.sort();
            assert_eq!(names, sorted);
            assert_eq!(names.len(), 4);
        }
    }

    #[tokio::test]
    async fn an_identical_retry_reuses_the_pin_and_record() {
        let daemon = Daemon::start("unixfs-v1-2025", None);
        let setup = setup(FakeGitHub::good()).await;
        let first = setup.pin(&daemon).await.unwrap();
        let second = setup.pin(&daemon).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(
            daemon.recursive_pins().await,
            std::slice::from_ref(&first.cid)
        );

        // The record survives a restart.
        let reopened = Store::open(&setup.db_dir.path().join("pins.sqlite")).unwrap();
        let record = reopened
            .get(REPOSITORY_ID, PACKAGE, "v0.6.1", "linux/amd64")
            .unwrap()
            .unwrap();
        assert_eq!(record.status(INSTALLER).pin, first);
        assert_eq!(
            reopened.package_bytes(PACKAGE).unwrap(),
            record.files.iter().map(|f| f.size).sum::<u64>()
        );
    }

    #[tokio::test]
    async fn changed_assets_under_a_pinned_tag_are_rejected_without_a_new_pin() {
        let daemon = Daemon::start("unixfs-v1-2025", None);
        let setup = setup(FakeGitHub::good()).await;
        let original = setup.pin(&daemon).await.unwrap();

        // Same tag and release ID, but a re-uploaded avatar.
        let mut files = fake_github::good_files();
        files[2].1.push(9);
        let changed = self::setup(FakeGitHub::new(&files)).await;
        let rule = changed.config.package(PACKAGE).unwrap();
        let release = changed
            .fetcher
            .fetch(REPOSITORY_ID, rule, &request(), 0)
            .await
            .unwrap();
        let error = pin(
            &daemon.kubo(),
            &setup.store,
            REPOSITORY_ID,
            release,
            INSTALLER,
        )
        .await
        .unwrap_err();
        assert_eq!(error.step, Step::Verify);
        assert!(error.message.contains("changed after it was pinned"));

        // A replaced release under the same tag.
        let mut fake = FakeGitHub::good();
        fake.release["id"] = (fake_github::RELEASE_ID + 1).into();
        let replaced = self::setup(fake).await;
        let mut req = request();
        req.release_id += 1;
        let release = replaced
            .fetcher
            .fetch(REPOSITORY_ID, rule, &req, 0)
            .await
            .unwrap();
        let error = pin(
            &daemon.kubo(),
            &setup.store,
            REPOSITORY_ID,
            release,
            INSTALLER,
        )
        .await
        .unwrap_err();
        assert_eq!(error.step, Step::Verify);
        assert!(error.message.contains("already pinned from release"));

        assert_eq!(
            daemon.recursive_pins().await,
            std::slice::from_ref(&original.cid)
        );
        assert_eq!(setup.record().unwrap().cid, original.cid);
    }

    #[tokio::test]
    async fn a_node_over_its_storage_max_still_pins() {
        // The good release is about 3 MB. Kubo does not enforce StorageMax,
        // and Dappnode nodes often sit above it, so the pin must go ahead.
        let daemon = Daemon::start("unixfs-v1-2025", Some("2MB"));
        let setup = setup(FakeGitHub::good()).await;
        let response = setup.pin(&daemon).await.unwrap();
        assert_eq!(
            daemon.recursive_pins().await,
            std::slice::from_ref(&response.cid)
        );
        assert_eq!(setup.record().unwrap().cid, response.cid);
    }

    #[tokio::test]
    async fn an_unreachable_node_fails_at_the_pin_step() {
        let setup = setup(FakeGitHub::good()).await;
        let unreachable = Daemon {
            repo: TempDir::new().unwrap(),
            child: Command::new("true").spawn().unwrap(),
            api: "http://127.0.0.1:9".into(),
            initial_pins: Vec::new(),
        };
        let error = setup.pin(&unreachable).await.unwrap_err();
        assert_eq!(error.step, Step::Pin);
        assert!(!error.operator_action);
        assert!(setup.record().is_none());
    }

    /// A proxy in front of Kubo that loses the answer to the first add that
    /// pins: Kubo finishes the add, but the service sees the connection
    /// drop. Returns its URL and the number of pinning adds it forwarded.
    async fn lossy_proxy(kubo_api: &str) -> (String, Arc<AtomicUsize>) {
        struct Proxy {
            upstream: String,
            client: reqwest::Client,
            adds: Arc<AtomicUsize>,
        }
        async fn forward(
            axum::extract::State(proxy): axum::extract::State<Arc<Proxy>>,
            uri: Uri,
            headers: axum::http::HeaderMap,
            body: axum::body::Body,
        ) -> Response {
            let path = uri.path_and_query().unwrap().as_str();
            let mut request = proxy
                .client
                .post(format!("{}{path}", proxy.upstream))
                .body(reqwest::Body::wrap_stream(body.into_data_stream()));
            if let Some(content_type) = headers.get(header::CONTENT_TYPE) {
                request = request.header(header::CONTENT_TYPE, content_type);
            }
            let response = request.send().await.unwrap();
            let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
            let body = response.bytes().await.unwrap();
            let pinning_add =
                uri.path() == "/api/v0/add" && !uri.query().unwrap().contains("only-hash=true");
            if pinning_add && proxy.adds.fetch_add(1, Ordering::SeqCst) == 0 {
                let lost = futures_util::stream::once(async {
                    Err::<axum::body::Bytes, _>(std::io::Error::other("answer lost"))
                });
                return axum::body::Body::from_stream(lost).into_response();
            }
            (status, body).into_response()
        }
        let adds = Arc::new(AtomicUsize::new(0));
        let proxy = Arc::new(Proxy {
            upstream: kubo_api.to_owned(),
            client: reqwest::Client::new(),
            adds: adds.clone(),
        });
        let app = axum::Router::new().fallback(forward).with_state(proxy);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, adds)
    }

    #[tokio::test]
    async fn a_lost_kubo_answer_is_reconciled_without_adding_again() {
        let daemon = Daemon::start("unixfs-v1-2025", None);
        let (proxy, adds) = lossy_proxy(&daemon.api).await;
        let setup = setup(FakeGitHub::good()).await;
        let rule = setup.config.package(PACKAGE).unwrap();
        let release = setup
            .fetcher
            .fetch(REPOSITORY_ID, rule, &request(), 0)
            .await
            .unwrap();
        let response = pin(
            &Kubo::new(&proxy).unwrap(),
            &setup.store,
            REPOSITORY_ID,
            release,
            INSTALLER,
        )
        .await
        .unwrap();
        // Success after one add means the service found the pin it never
        // heard about, instead of adding the release again.
        assert_eq!(adds.load(Ordering::SeqCst), 1);
        assert_eq!(
            daemon.recursive_pins().await,
            std::slice::from_ref(&response.cid)
        );
        assert_eq!(setup.record().unwrap().cid, response.cid);
    }

    /// A pinner for `fake` with its own staging, sharing `db_dir`'s records.
    async fn pinner(fake: FakeGitHub, daemon: &Daemon, db_dir: &Path) -> (Pinner, TempDir) {
        let staging = TempDir::new().unwrap();
        let config = config(staging.path(), &[]);
        let fetcher = Fetcher::new(&config.service, &fake.serve().await).unwrap();
        let store = Store::open(&db_dir.join("pins.sqlite")).unwrap();
        (
            Pinner::new(fetcher, daemon.kubo(), store, INSTALLER),
            staging,
        )
    }

    #[tokio::test]
    async fn retries_reuse_the_pin_and_refuse_a_changed_release() {
        let daemon = Daemon::start("unixfs-v1-2025", None);
        let db_dir = TempDir::new().unwrap();
        let config = config(db_dir.path(), &[]);
        let rule = config.package(PACKAGE).unwrap();
        let fake = FakeGitHub::good();
        let downloads = fake.downloads.clone();
        let (good, _staging) = pinner(fake, &daemon, db_dir.path()).await;

        let first = good.request(REPOSITORY_ID, rule, &request()).await.unwrap();
        assert_eq!(downloads.load(Ordering::SeqCst), 4);
        let again = good.request(REPOSITORY_ID, rule, &request()).await.unwrap();
        assert_eq!(again, first);
        // The retry checked GitHub's metadata without downloading anything.
        assert_eq!(downloads.load(Ordering::SeqCst), 4);

        // Same release, but GitHub now has a re-uploaded avatar.
        let mut files = fake_github::good_files();
        files[2].1.push(9);
        let changed = FakeGitHub::new(&files);
        let changed_downloads = changed.downloads.clone();
        let (changed, _changed_staging) = pinner(changed, &daemon, db_dir.path()).await;
        let error = changed
            .request(REPOSITORY_ID, rule, &request())
            .await
            .unwrap_err();
        assert_eq!(error.step, Step::Verify);
        assert!(error.message.contains("changed after it was pinned"));
        assert_eq!(changed_downloads.load(Ordering::SeqCst), 0);

        // A new release under the same tag.
        let mut replaced = FakeGitHub::good();
        replaced.release["id"] = (fake_github::RELEASE_ID + 1).into();
        let (replaced, _replaced_staging) = pinner(replaced, &daemon, db_dir.path()).await;
        let mut other = request();
        other.release_id += 1;
        let error = replaced
            .request(REPOSITORY_ID, rule, &other)
            .await
            .unwrap_err();
        assert_eq!(error.step, Step::Verify);
        assert!(error.message.contains("already pinned from release"));

        // A record whose pin was removed is pinned again, to the same CID.
        daemon
            .kubo()
            .rpc::<serde_json::Value>("pin/rm", &[("arg", &first.cid)])
            .await
            .unwrap();
        assert!(daemon.recursive_pins().await.is_empty());
        let repinned = good.request(REPOSITORY_ID, rule, &request()).await.unwrap();
        assert_eq!(repinned, first);
        assert_eq!(downloads.load(Ordering::SeqCst), 8);
        assert_eq!(
            daemon.recursive_pins().await,
            std::slice::from_ref(&first.cid)
        );
    }

    #[test]
    fn only_kubo_0_43_and_later_is_supported() {
        for version in ["0.43.0", "0.43.1", "0.43.0-rc1", "0.100.0", "1.0.0"] {
            assert!(is_supported_kubo(version), "{version}");
        }
        for version in ["0.42.9", "0.9.0", "0.4", "0", "", "v0.43.1"] {
            assert!(!is_supported_kubo(version), "{version}");
        }
    }

    #[test]
    fn records_are_never_replaced() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("pins.sqlite")).unwrap();
        let record = PinRecord {
            repository_id: 1,
            package: "p".into(),
            tag: "v1".into(),
            architecture: "linux/amd64".into(),
            release_id: 5,
            cid: "bafyone".into(),
            files: vec![PinnedFile {
                name: "a".into(),
                size: 3,
                sha256: "00".into(),
            }],
        };
        store.insert(&record).unwrap();
        store.insert(&record).unwrap();
        let other = PinRecord {
            cid: "bafytwo".into(),
            ..record.clone()
        };
        assert_eq!(store.insert(&other).unwrap_err().step, Step::Verify);
        // Another architecture is a separate release.
        let arm = PinRecord {
            architecture: "linux/arm64".into(),
            ..other
        };
        store.insert(&arm).unwrap();
        assert_eq!(
            store.get(1, "p", "v1", "linux/amd64").unwrap(),
            Some(record)
        );
        assert_eq!(store.package_bytes("p").unwrap(), 6);
    }
}
