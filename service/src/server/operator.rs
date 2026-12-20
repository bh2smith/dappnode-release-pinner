//! Package-only listener. No routes or credentials shared with the CI API.
use super::*;
use axum::Json;
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Html;
use axum::routing::post;
use serde::Serialize;
use sha2::{Digest, Sha256};

pub(super) fn router(service: Arc<Service>) -> Router {
    Router::new()
        .route("/", get(async || Html(include_str!("index.html"))))
        .route(
            "/pins.js",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("pins.js"),
                )
            }),
        )
        .route("/inventory", get(inventory))
        .route("/unpin", post(unpin))
        .route("/gc", post(gc))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(service.clone(), guard))
        .with_state(service)
}

async fn guard(State(service): State<Arc<Service>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    // Refuse DNS rebinding. Never trust forwarding headers on this listener.
    if !matches!(
        headers.get(header::HOST).and_then(|v| v.to_str().ok()),
        Some("release-pinner.public.dappnode:8081" | "release-pinner.public.dappnode.private:8081")
    ) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if request.method() == axum::http::Method::POST {
        let Some(expected) = &service.config.service.operator_token_sha256 else {
            return (StatusCode::FORBIDDEN, "This node is read-only.").into_response();
        };
        // Explicit bearer only: no ambient cookies or browser Basic auth.
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|s| !s.is_empty());
        if !token.is_some_and(|s| hex::encode(Sha256::digest(s)).eq_ignore_ascii_case(expected)) {
            return (StatusCode::UNAUTHORIZED, "Check your operator token.").into_response();
        }
    }
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static(
        "default-src 'none'; style-src 'unsafe-inline'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"));
    response
}

#[derive(Deserialize, Serialize)]
struct Installed {
    name: String,
    version: String,
}

async fn installed() -> Option<Vec<Installed>> {
    let response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()
        .ok()?
        .get("http://dappmanager.dappnode/public-packages")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let body = crate::fetch::read_limited(response, 1 << 20).await.ok()?;
    serde_json::from_slice(&body).ok()
}

type Failure = (StatusCode, String);

async fn inventory(
    State(service): State<Arc<Service>>,
) -> Result<Json<serde_json::Value>, Failure> {
    let (entries, installed) = tokio::join!(service.pinner.inventory(), installed());
    let entries = entries.map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    let mut quotas = Vec::new();
    for rule in &service.config.packages {
        let used = service
            .pinner
            .store()
            .package_bytes(&rule.name)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        quotas.push(serde_json::json!({"package": rule.name, "used": used, "limit": rule.limits.max_package_bytes}));
    }
    Ok(Json(
        serde_json::json!({"pins": entries, "installed": installed, "quotas": quotas,
        "readOnly": service.config.service.operator_token_sha256.is_none()}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Removal {
    cid: String,
    missing: bool,
}

async fn unpin(
    State(service): State<Arc<Service>>,
    Json(pin): Json<Removal>,
) -> Result<(), Failure> {
    // Finish the SQLite update even if the browser closes after pin/rm.
    tokio::spawn(async move { service.pinner.unpin(&pin.cid, pin.missing).await })
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))
}

async fn gc(State(service): State<Arc<Service>>) -> Result<(), Failure> {
    service
        .pinner
        .collect_garbage()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))
}
