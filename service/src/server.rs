//! The pin API over HTTP or HTTPS (Task 6): `POST /v1/pins` and the scoped
//! `GET /v1/pins` status read. The package serves its UI separately.

mod operator;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum_server::Handle;
use axum_server::tls_rustls::RustlsConfig;
use serde::Deserialize;

use crate::api::{ErrorResponse, PINS_PATH, PinRequest, Step};
use crate::auth::{AuthError, Authenticator, Caller, KeySource, UsedTokens};
use crate::config::Config;
use crate::fetch::Fetcher;
use crate::pin::{Kubo, MIN_KUBO_VERSION, Pinner, Store, is_supported_kubo};

/// Pin requests are a few hundred bytes.
const MAX_BODY_BYTES: usize = 16 << 10;
/// How long a shutdown waits for open requests.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// The waits between attempts to reach Kubo and load GitHub's signing keys
/// at startup.
const STARTUP_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// Everything a request needs.
pub struct Service {
    config: Config,
    auth: Authenticator,
    keys: KeySource,
    pinner: Pinner,
}

impl Service {
    /// Opens the database and staging, loads GitHub's signing keys from
    /// `jwks_url`, and resolves rules' `owner/name` repositories to IDs.
    /// Release files and repository IDs come from `github_api`.
    pub async fn start(
        mut config: Config,
        github_api: &str,
        jwks_url: &str,
    ) -> Result<Arc<Self>, String> {
        let service = &config.service;
        if let Some(dir) = service.database_path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let store = Store::open(&service.database_path)?;
        let used = UsedTokens::open(&service.database_path)
            .map_err(|e| format!("cannot open {}: {e}", service.database_path.display()))?;
        let fetcher = Fetcher::new(service, github_api).map_err(|e| {
            format!(
                "cannot prepare staging in {}: {e}",
                service.staging_dir.display()
            )
        })?;
        let kubo = Kubo::new(&service.kubo_api_url)?;
        let url = &service.kubo_api_url;
        let version = retry_at_startup(|| kubo.version())
            .await
            .map_err(|e| format!("cannot reach Kubo at {url}: {e}"))?;
        if !is_supported_kubo(&version) {
            let (major, minor) = MIN_KUBO_VERSION;
            return Err(format!(
                "Kubo {version} at {url} is older than {major}.{minor}, the oldest version \
                 tested with the service's import settings; update the IPFS node"
            ));
        }
        eprintln!("using Kubo {version} at {url}");

        let keys = KeySource::new(jwks_url)?;
        let jwks = retry_at_startup(|| keys.fetch()).await?;
        let auth = Authenticator::new(&jwks, used)?;

        for rule in &mut config.packages {
            if let Some(repository) = &rule.repository {
                rule.repository_id =
                    resolve_repository(&fetcher, &store, &rule.name, repository).await?;
            }
        }

        let pinner = Pinner::new(fetcher, kubo, store, &service.installer_base);
        Ok(Arc::new(Self {
            config,
            auth,
            keys,
            pinner,
        }))
    }

    /// Authenticates the request's bearer token and authorizes it for
    /// `package`, `tag` and `architecture`. Reloads GitHub's keys once if
    /// the token names a key the service does not have.
    async fn authorize(
        &self,
        headers: &HeaderMap,
        package: &str,
        tag: &str,
        architecture: &str,
    ) -> Result<Caller<'_>, ErrorResponse> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| {
                ErrorResponse::new(
                    Step::Authenticate,
                    "the request has no Authorization: Bearer token",
                )
            })?;
        let check = || {
            self.auth
                .authorize(&self.config, token, package, tag, architecture)
        };
        match check() {
            Err(AuthError::UnknownKey(_)) => {
                self.keys.reload(&self.auth).await;
                check()
            }
            result => result,
        }
        .map_err(ErrorResponse::from)
    }
}

/// The ID `package`'s rule authorizes for `repository` (`owner/name`), or
/// `None` when the rule must not pin: GitHub has no such repository, cannot
/// be reached, or now names a different repository than it did when the
/// service first resolved it, as after the repository was deleted and
/// re-created or its owner's name was taken.
async fn resolve_repository(
    fetcher: &Fetcher,
    store: &Store,
    package: &str,
    repository: &str,
) -> Result<Option<u64>, String> {
    let refused = "no workflow may pin it until this is fixed and the service restarts";
    let id = match retry_at_startup(|| fetcher.repository_id(repository)).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            eprintln!("package {package}: GitHub has no public repository {repository}; {refused}");
            return Ok(None);
        }
        Err(error) => {
            eprintln!("package {package}: {error}; {refused}");
            return Ok(None);
        }
    };
    let first = store.first_repository_id(repository, id)?;
    if first != id {
        eprintln!(
            "package {package}: repository {repository} is now ID {id}, but was ID {first} \
             when the service first resolved it, so another repository has its name; {refused}. \
             If the new repository is the right one, set repository_id: {id} instead"
        );
        return Ok(None);
    }
    eprintln!("package {package}: repository {repository} is ID {id}");
    Ok(Some(id))
}

/// Runs `attempt` until it succeeds or [`STARTUP_DELAYS`] run out.
async fn retry_at_startup<T, F, Fut>(mut attempt: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let mut delays = STARTUP_DELAYS.iter();
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(error) => match delays.next() {
                Some(delay) => {
                    eprintln!("{error}; retrying in {}s", delay.as_secs());
                    tokio::time::sleep(*delay).await;
                }
                None => return Err(error),
            },
        }
    }
}

/// The pin API's routes.
pub fn router(service: Arc<Service>) -> Router {
    Router::new()
        .route(PINS_PATH, get(read_status).post(request_pin))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(service)
}

/// Serves the pin API on `listener` until `handle` shuts it down, with HTTPS
/// when the configuration has a certificate.
pub async fn serve(
    service: Arc<Service>,
    listener: std::net::TcpListener,
    handle: Handle<SocketAddr>,
) -> std::io::Result<()> {
    let tls = match &service.config.service.tls {
        Some(tls) => Some(
            RustlsConfig::from_pem_file(&tls.certificate_path, &tls.private_key_path)
                .await
                .map_err(|e| {
                    std::io::Error::new(e.kind(), format!("cannot load the TLS certificate: {e}"))
                })?,
        ),
        None => None,
    };
    let app = router(service).into_make_service();
    match tls {
        Some(tls) => {
            axum_server::from_tcp_rustls(listener, tls)?
                .handle(handle)
                .serve(app)
                .await
        }
        None => {
            axum_server::from_tcp(listener)?
                .handle(handle)
                .serve(app)
                .await
        }
    }
}

/// Runs the service from `config` until it receives SIGINT or SIGTERM.
pub async fn run(config: Config) -> Result<(), String> {
    let listen = config.service.listen;
    let scheme = if config.service.tls.is_some() {
        "https"
    } else {
        "http"
    };
    let service = Service::start(
        config,
        crate::fetch::GITHUB_API,
        crate::auth::GITHUB_JWKS_URL,
    )
    .await?;
    let listener = std::net::TcpListener::bind(listen)
        .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    let handle = Handle::new();
    tokio::spawn(shutdown_on_signal(handle.clone()));
    eprintln!("serving the pin API on {scheme}://{listen}{PINS_PATH}");
    if scheme == "http" {
        eprintln!(
            "no tls is configured; put a TLS proxy in front, since the Action only uses HTTPS"
        );
    }
    let api = serve(service.clone(), listener, handle);
    if std::env::var("DAPPNODE_PIN_UI").as_deref() == Ok("1") {
        let ui = tokio::net::TcpListener::bind("0.0.0.0:8081")
            .await
            .map_err(|e| format!("cannot listen on the operator port: {e}"))?;
        eprintln!("serving the local operator page on port 8081");
        tokio::select! {
            result = api => result,
            result = axum::serve(ui, operator::router(service)) => result,
        }
    } else {
        api.await
    }
    .map_err(|e| e.to_string())
}

async fn shutdown_on_signal(handle: Handle<SocketAddr>) {
    let interrupt = tokio::signal::ctrl_c();
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = interrupt => {}
        _ = terminate => {}
    }
    eprintln!("shutting down");
    handle.graceful_shutdown(Some(SHUTDOWN_GRACE));
}

async fn request_pin(
    State(service): State<Arc<Service>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request: PinRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(e) => return bad_request(format!("invalid pin request: {e}")),
    };
    let caller = match service
        .authorize(
            &headers,
            &request.package,
            &request.tag,
            &request.architecture,
        )
        .await
    {
        Ok(caller) => (caller.repository_id, caller.repository),
        Err(error) => return failure(error),
    };

    // Pin in a task of its own, so a caller that disconnects cannot stop it
    // halfway. Its retry then finds the finished pin.
    let task = tokio::spawn(async move {
        let (repository_id, repository) = caller;
        let rule = service
            .config
            .package(&request.package)
            .expect("authorized packages are configured");
        let result = service.pinner.request(repository_id, rule, &request).await;
        let what = format!(
            "{repository} {} {} {}",
            request.package, request.tag, request.architecture
        );
        match &result {
            Ok(pin) => eprintln!("{what}: pinned {}", pin.cid),
            Err(error) => eprintln!("{what}: {:?} failed: {}", error.step, error.message),
        }
        result
    });
    match task.await {
        Ok(Ok(pin)) => axum::Json(pin).into_response(),
        Ok(Err(error)) => failure(error),
        Err(e) => failure(ErrorResponse::new(
            Step::Pin,
            format!("the pin task failed: {e}"),
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusQuery {
    package: String,
    tag: String,
    architecture: String,
}

async fn read_status(
    State(service): State<Arc<Service>>,
    headers: HeaderMap,
    query: Result<Query<StatusQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(e) => return bad_request(format!("invalid status query: {}", e.body_text())),
    };
    let caller = match service
        .authorize(&headers, &query.package, &query.tag, &query.architecture)
        .await
    {
        Ok(caller) => caller,
        Err(error) => return failure(error),
    };
    match service.pinner.store().get(
        caller.repository_id,
        &query.package,
        &query.tag,
        &query.architecture,
    ) {
        Ok(Some(record)) => {
            axum::Json(record.status(&service.config.service.installer_base)).into_response()
        }
        Ok(None) => failure(ErrorResponse::new(
            Step::NotFound,
            format!(
                "{} has no pin of {} {} {}",
                caller.repository, query.package, query.tag, query.architecture
            ),
        )),
        Err(e) => failure(ErrorResponse::new(Step::Record, e)),
    }
}

/// A malformed request. The caller must change it, so it counts as a
/// verification failure that needs someone to act.
fn bad_request(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(ErrorResponse::new(Step::Verify, message)),
    )
        .into_response()
}

fn failure(error: ErrorResponse) -> Response {
    let status = match error.step {
        Step::Authenticate => StatusCode::UNAUTHORIZED,
        Step::Authorize => StatusCode::FORBIDDEN,
        Step::Fetch | Step::Pin => StatusCode::BAD_GATEWAY,
        Step::Verify => StatusCode::UNPROCESSABLE_ENTITY,
        Step::Capacity => StatusCode::SERVICE_UNAVAILABLE,
        Step::Record => StatusCode::INTERNAL_SERVER_ERROR,
        Step::NotFound => StatusCode::NOT_FOUND,
    };
    (status, axum::Json(error)).into_response()
}

/// These tests drive the service over HTTPS with signed test tokens, the fake
/// GitHub and a real Kubo daemon.
#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::api::{PinResponse, StatusResponse};
    use crate::auth::tests::{JWKS, claims, sign, with};
    use crate::fetch::fake_github::{FakeGitHub, RELEASE_ID, REPOSITORY_ID};
    use crate::fetch::tests::{PACKAGE, config, request};
    use crate::pin::tests::Daemon;

    struct TestServer {
        url: String,
        client: reqwest::Client,
        dir: TempDir,
    }

    /// Serves `jwks` the way GitHub serves its signing keys.
    async fn serve_jwks(jwks: Arc<Mutex<String>>) -> String {
        let app = Router::new().route(
            "/.well-known/jwks",
            get(move || {
                let jwks = jwks.clone();
                async move { jwks.lock().unwrap().clone() }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/.well-known/jwks", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    /// Serves only Kubo's version command, answering `version`.
    async fn fake_kubo(version: &'static str) -> String {
        let app = Router::new().route(
            "/api/v0/version",
            axum::routing::post(move || async move { format!(r#"{{"Version":"{version}"}}"#) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    impl TestServer {
        /// Starts the service over HTTPS with a fresh self-signed certificate.
        async fn start(fake: FakeGitHub, kubo_api: &str, jwks: Arc<Mutex<String>>) -> Self {
            let dir = TempDir::new().unwrap();
            let path = |name: &str| dir.path().join(name).display().to_string();
            let certified = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
            std::fs::write(path("cert.pem"), certified.cert.pem()).unwrap();
            std::fs::write(path("key.pem"), certified.signing_key.serialize_pem()).unwrap();
            let config = config(
                &dir.path().join("staging"),
                &[
                    (
                        "repository_id: 123456789",
                        &format!("repository_id: {REPOSITORY_ID}"),
                    ),
                    (
                        "kubo_api_url: http://ipfs.dappnode:5001",
                        &format!("kubo_api_url: {kubo_api}"),
                    ),
                    (
                        "database_path: /var/lib/release-pinner/pins.sqlite",
                        &format!("database_path: {}", path("db/pins.sqlite")),
                    ),
                    ("/etc/release-pinner/tls/cert.pem", &path("cert.pem")),
                    ("/etc/release-pinner/tls/key.pem", &path("key.pem")),
                ],
            );
            let service = Service::start(config, &fake.serve().await, &serve_jwks(jwks).await)
                .await
                .unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(serve(service, listener, Handle::new()));
            let client = reqwest::Client::builder()
                .tls_certs_only([
                    reqwest::Certificate::from_pem(certified.cert.pem().as_bytes()).unwrap(),
                ])
                .build()
                .unwrap();
            Self {
                url: format!("https://localhost:{port}{PINS_PATH}"),
                client,
                dir,
            }
        }

        /// A pin request with a fresh token for the approved release job.
        fn pin(&self) -> reqwest::RequestBuilder {
            self.client
                .post(&self.url)
                .bearer_auth(token())
                .json(&request())
        }

        fn status(&self) -> reqwest::RequestBuilder {
            self.client
                .get(&self.url)
                .query(&[
                    ("package", PACKAGE),
                    ("tag", "v0.6.1"),
                    ("architecture", "linux/amd64"),
                ])
                .bearer_auth(token())
        }

        fn records(&self) -> i64 {
            rusqlite::Connection::open(self.dir.path().join("db/pins.sqlite"))
                .unwrap()
                .query_row("SELECT COUNT(*) FROM pins", [], |row| row.get(0))
                .unwrap()
        }
    }

    fn token() -> String {
        sign(&with(json!({ "repository_id": REPOSITORY_ID.to_string() })))
    }

    async fn error(response: reqwest::Response) -> (u16, ErrorResponse) {
        let status = response.status().as_u16();
        (status, response.json().await.unwrap())
    }

    #[tokio::test]
    async fn only_the_operator_can_remove_managed_and_other_roots() {
        use sha2::{Digest, Sha256};
        let daemon = Daemon::start("legacy-cid-v0", None);
        let dir = TempDir::new().unwrap();
        let mut config = config(dir.path(), &[]);
        config.service.database_path = dir.path().join("pins.sqlite");
        config.service.kubo_api_url = daemon.api.clone();
        config.service.operator_token_sha256 = Some(hex::encode(Sha256::digest("operator")));
        let service = Service::start(
            config,
            &FakeGitHub::good().serve().await,
            &serve_jwks(Arc::new(Mutex::new(JWKS.into()))).await,
        )
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = operator::router(service.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let host = "release-pinner.public.dappnode:8081";
        let list = async || {
            client
                .get(format!("{url}/inventory"))
                .header(header::HOST, host)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        };
        let post = |path: &str| {
            client
                .post(format!("{url}/{path}"))
                .header(header::HOST, host)
        };
        assert_eq!(client.get(&url).send().await.unwrap().status(), 403);
        assert_eq!(post("gc").send().await.unwrap().status(), 401);

        // A pin made outside this database is identified by its manifest.
        let other = TestServer::start(
            FakeGitHub::good(),
            &daemon.api,
            Arc::new(Mutex::new(JWKS.into())),
        )
        .await;
        let pin = other
            .pin()
            .send()
            .await
            .unwrap()
            .json::<PinResponse>()
            .await
            .unwrap();
        let removal = json!({"cid":pin.cid, "missing":false});
        let inventory = list().await;
        let manual = inventory["pins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["cid"] == pin.cid)
            .unwrap();
        assert_eq!(manual["package"], PACKAGE);
        assert_eq!(manual["version"], "0.6.1");
        assert!(manual["bytes"].as_u64().unwrap() > 0);
        assert!(manual["files"].is_null());
        assert_eq!(inventory["quotas"][0]["used"], 0);
        assert_eq!(
            post("unpin")
                .bearer_auth(token())
                .json(&removal)
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            daemon.recursive_pins().await,
            std::slice::from_ref(&pin.cid)
        );
        let remove = async || {
            post("unpin")
                .bearer_auth("operator")
                .json(&removal)
                .send()
                .await
                .unwrap()
        };
        assert_eq!(remove().await.status(), 200);
        assert!(daemon.recursive_pins().await.is_empty());

        let rule = service.config.package(PACKAGE).unwrap();
        let restore = async || {
            service
                .pinner
                .request(REPOSITORY_ID, rule, &request())
                .await
                .unwrap()
        };
        assert_eq!(restore().await, pin);
        let inventory = list().await;
        let managed = &inventory["pins"][0];
        assert_eq!(managed["cid"], pin.cid);
        assert_eq!(managed["files"][0]["sha256"].as_str().unwrap().len(), 64);
        assert!(managed["pinned_at"].is_number());
        assert_eq!(inventory["quotas"][0]["used"], managed["bytes"]);
        let stale = post("unpin")
            .bearer_auth("operator")
            .json(&json!({"cid":pin.cid,"missing":true}));
        assert!(!stale.send().await.unwrap().status().is_success());
        assert_eq!(remove().await.status(), 200);
        assert!(daemon.recursive_pins().await.is_empty());
        let store = service.pinner.store();
        assert!(
            store
                .get(REPOSITORY_ID, PACKAGE, "v0.6.1", "linux/amd64")
                .unwrap()
                .is_none()
        );
        assert_eq!(store.package_bytes(PACKAGE).unwrap(), 0);
        assert_eq!(
            post("gc")
                .bearer_auth("operator")
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(restore().await, pin);
        assert!(store.package_bytes(PACKAGE).unwrap() > 0);
    }

    #[tokio::test]
    async fn a_lost_response_and_concurrent_retries_give_one_pin_and_one_record() {
        let daemon = Daemon::start("unixfs-v1-2025", None);
        let mut fake = FakeGitHub::good();
        // Slow downloads keep the first pin running while its caller gives up
        // and the retries arrive.
        fake.delay = Duration::from_millis(400);
        let downloads = fake.downloads.clone();
        let server =
            TestServer::start(fake, &daemon.api, Arc::new(Mutex::new(JWKS.to_owned()))).await;

        let lost = server
            .pin()
            .timeout(Duration::from_millis(600))
            .send()
            .await
            .unwrap_err();
        assert!(lost.is_timeout(), "{lost}");
        assert_eq!(server.records(), 0, "the first pin should still be running");

        let retries = futures_util::future::join_all((0..3).map(|_| server.pin().send())).await;
        let mut answers = Vec::new();
        for retry in retries {
            let retry = retry.unwrap();
            assert_eq!(retry.status(), 200);
            answers.push(retry.json::<PinResponse>().await.unwrap());
        }
        let pin = answers[0].clone();
        assert!(answers.iter().all(|a| *a == pin), "{answers:?}");
        assert_eq!(
            pin,
            PinResponse::new(&pin.cid, "http://my.dappnode/installer/public/")
        );

        // Each of the four files was downloaded once, by the first request.
        assert_eq!(downloads.load(Ordering::SeqCst), 4);
        assert_eq!(
            daemon.recursive_pins().await,
            std::slice::from_ref(&pin.cid)
        );
        assert_eq!(server.records(), 1);

        let status = server.status().send().await.unwrap();
        assert_eq!(status.status(), 200);
        let status: StatusResponse = status.json().await.unwrap();
        assert_eq!(status.pin, pin);
        assert_eq!(status.release_id, RELEASE_ID);
        let names: Vec<_> = status.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "avatar.png",
                "dappnode_package.json",
                "docker-compose.yml",
                "example.public.dappnode.eth_0.6.1_linux-amd64.txz"
            ]
        );
    }

    #[tokio::test]
    async fn the_service_refuses_to_start_on_kubo_older_than_0_43() {
        let dir = TempDir::new().unwrap();
        let kubo = fake_kubo("0.42.0").await;
        let config = config(
            &dir.path().join("staging"),
            &[
                (
                    "kubo_api_url: http://ipfs.dappnode:5001",
                    &format!("kubo_api_url: {kubo}"),
                ),
                (
                    "database_path: /var/lib/release-pinner/pins.sqlite",
                    &format!(
                        "database_path: {}",
                        dir.path().join("pins.sqlite").display()
                    ),
                ),
            ],
        );
        let jwks = serve_jwks(Arc::new(Mutex::new(JWKS.to_owned()))).await;
        let Err(error) = Service::start(config, "http://127.0.0.1:9", &jwks).await else {
            panic!("the service started on Kubo 0.42.0");
        };
        assert!(error.contains("Kubo 0.42.0"), "{error}");
    }

    #[tokio::test]
    async fn repository_names_resolve_to_the_first_id_github_gave() {
        let dir = TempDir::new().unwrap();
        let kubo = fake_kubo("0.43.1").await;
        let jwks = serve_jwks(Arc::new(Mutex::new(JWKS.to_owned()))).await;
        let start = async |repository: &str, github_id: Option<u64>| {
            let mut fake = FakeGitHub::good();
            fake.repositories = github_id
                .map(|id| ("owner/example".to_owned(), id))
                .into_iter()
                .collect();
            let config = config(
                &dir.path().join("staging"),
                &[
                    (
                        "repository_id: 123456789",
                        &format!("repository: {repository}"),
                    ),
                    (
                        "kubo_api_url: http://ipfs.dappnode:5001",
                        &format!("kubo_api_url: {kubo}"),
                    ),
                    (
                        "database_path: /var/lib/release-pinner/pins.sqlite",
                        &format!(
                            "database_path: {}",
                            dir.path().join("pins.sqlite").display()
                        ),
                    ),
                ],
            );
            let service = Service::start(config, &fake.serve().await, &jwks)
                .await
                .unwrap();
            service.config.package(PACKAGE).unwrap().repository_id
        };

        assert_eq!(
            start("owner/example", Some(REPOSITORY_ID)).await,
            Some(REPOSITORY_ID)
        );
        // Unchanged after a restart.
        assert_eq!(
            start("owner/example", Some(REPOSITORY_ID)).await,
            Some(REPOSITORY_ID)
        );
        // The name now belongs to a re-created repository, under any case.
        assert_eq!(start("owner/example", Some(99)).await, None);
        assert_eq!(start("Owner/Example", Some(99)).await, None);
        // GitHub has no such repository; this must not wait for retries.
        let started = std::time::Instant::now();
        assert_eq!(start("owner/example", None).await, None);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn requests_are_authenticated_and_scoped_to_the_caller() {
        // GitHub has rotated its keys since the service loaded them.
        let jwks = Arc::new(Mutex::new(JWKS.replace("\"test-key\"", "\"old-key\"")));
        let kubo = fake_kubo("0.43.1").await;
        let server = TestServer::start(FakeGitHub::good(), &kubo, jwks.clone()).await;
        *jwks.lock().unwrap() = JWKS.to_owned();

        // The token names the new key, so the service reloads the keys.
        let (status, body) = error(server.status().send().await.unwrap()).await;
        assert_eq!((status, body.step), (404, Step::NotFound), "{body:?}");

        let missing = server
            .client
            .post(&server.url)
            .json(&request())
            .send()
            .await
            .unwrap();
        let (status, body) = error(missing).await;
        assert_eq!((status, body.step), (401, Step::Authenticate));

        let replayed = token();
        let first = server.client.get(&server.url).bearer_auth(&replayed);
        let query = [
            ("package", PACKAGE),
            ("tag", "v0.6.1"),
            ("architecture", "linux/amd64"),
        ];
        assert_eq!(first.query(&query).send().await.unwrap().status(), 404);
        let again = server.client.get(&server.url).bearer_auth(&replayed);
        let (status, body) = error(again.query(&query).send().await.unwrap()).await;
        assert_eq!((status, body.step), (401, Step::Authenticate));
        assert!(body.message.contains("already used"));

        // The token's repository does not own the package.
        let other_repo = sign(&claims());
        let denied = server
            .client
            .post(&server.url)
            .bearer_auth(other_repo)
            .json(&request());
        let (status, body) = error(denied.send().await.unwrap()).await;
        assert_eq!(
            (status, body.step, body.operator_action),
            (403, Step::Authorize, true)
        );

        // The repository comes from the token, never from the body.
        let mut body: Value = serde_json::to_value(request()).unwrap();
        body["repository"] = "other/repo".into();
        let extra = server
            .client
            .post(&server.url)
            .bearer_auth(token())
            .json(&body);
        let (status, body) = error(extra.send().await.unwrap()).await;
        assert_eq!((status, body.step), (400, Step::Verify));
        assert!(body.message.contains("repository"), "{}", body.message);

        // Nothing else is served.
        let base = server.url.trim_end_matches(PINS_PATH);
        for path in [
            "/",
            "/api/v0/pin/ls",
            "/v1/pins/x",
            "/inventory",
            "/unpin",
            "/gc",
        ] {
            assert_eq!(
                server
                    .client
                    .get(format!("{base}{path}"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                404
            );
            let response = server
                .client
                .post(format!("{base}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 404, "{path}");
        }
        let delete = server
            .client
            .delete(&server.url)
            .bearer_auth(token())
            .send();
        assert_eq!(delete.await.unwrap().status(), 405);
    }
}
