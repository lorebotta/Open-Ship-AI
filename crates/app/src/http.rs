use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use ship_integrations::webhook;
use ship_store::Store;
use std::{path::PathBuf, sync::Arc};
use subtle::ConstantTimeEq;
use tokio::sync::Notify;
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer};

#[derive(Clone)]
pub struct HttpState {
    pub store: Store,
    pub wake: Arc<Notify>,
    pub secret: Arc<str>,
    pub bearer: Arc<str>,
    pub repositories: Arc<[i64]>,
    pub installation: i64,
}

pub fn router(state: HttpState, assets: Option<PathBuf>) -> Router {
    let mut routes = Router::new()
        .route("/healthz", get(health))
        .route(
            "/webhooks/github",
            post(receive).layer(DefaultBodyLimit::max(1_048_576)),
        )
        .route("/api/jobs", get(jobs))
        .route("/api/jobs/{id}", get(report))
        .route("/metrics", get(metrics))
        .with_state(state);
    if let Some(directory) = assets {
        routes = routes.fallback_service(ServeDir::new(directory));
    }
    routes
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("content-security-policy"),
            HeaderValue::from_static("default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("x-content-type-options"), HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("cache-control"), HeaderValue::from_static("no-store"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("referrer-policy"), HeaderValue::from_static("no-referrer"),
        ))
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

fn authenticated(headers: &HeaderMap, state: &HttpState) -> bool {
    header(headers, "authorization")
        .strip_prefix("Bearer ")
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(state.bearer.as_bytes())))
}

async fn health(State(state): State<HttpState>) -> StatusCode {
    match tokio::time::timeout(std::time::Duration::from_secs(2), state.store.ready()).await {
        Ok(Ok(())) => StatusCode::NO_CONTENT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn receive(State(state): State<HttpState>, headers: HeaderMap, body: Bytes) -> StatusCode {
    if !webhook::signature_valid(
        state.secret.as_bytes(),
        &body,
        header(&headers, "x-hub-signature-256"),
    ) {
        return StatusCode::UNAUTHORIZED;
    }
    let spec = match webhook::event(header(&headers, "x-github-event"), &body) {
        Ok(Some(spec)) => spec,
        Ok(None) => return StatusCode::NO_CONTENT,
        Err(_) => return StatusCode::BAD_REQUEST,
    };
    if spec.target.installation_id != state.installation
        || !state.repositories.contains(&spec.target.repository_id)
    {
        return StatusCode::NO_CONTENT;
    }
    match state.store.enqueue(&webhook::digest(&body), &spec).await {
        Ok(true) => {
            state.wake.notify_waiters();
            StatusCode::ACCEPTED
        }
        Ok(false) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn jobs(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    if !authenticated(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.store.jobs(100).await {
        Ok(jobs) => Json(jobs).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn report(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authenticated(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if id.len() != 36
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match state.store.audit(&id).await {
        Ok(Some(audit)) => Json(json!(audit)).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn metrics(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    if !authenticated(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.store.counts().await {
        Ok(counts) => {
            let mut body = String::from(
                "# HELP open_ship_jobs Job counts by current state.\n# TYPE open_ship_jobs gauge\n",
            );
            for (state, count) in counts {
                body.push_str(&format!("open_ship_jobs{{state=\"{state}\"}} {count}\n"));
            }
            (
                [(
                    HeaderName::from_static("content-type"),
                    "text/plain; version=0.0.4",
                )],
                body,
            )
                .into_response()
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
