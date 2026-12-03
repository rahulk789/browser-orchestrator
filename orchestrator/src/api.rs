//! Thin HTTP layer: every route forwards to a Restate handler and passes the
//! status code and body straight back.

use axum::extract::{Path, State};
use axum::http::{StatusCode, header::CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use reqwest::Client;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};
use utoipa_scalar::Scalar;
use utoipa_scalar::Servable;

use crate::session::{CreateSessionResponse, Data, INDEX_KEY, SessionStatusResponse};

#[derive(OpenApi)]
#[openapi(paths(
    health,
    status,
    get_session,
    get_all_sessions,
    post_session,
    delete_session
))]
pub struct ApiDoc;

#[derive(Clone)]
pub struct AppState {
    pub restate_base_url: String,
    /// One client for all requests, so connections to Restate are reused
    pub http: Client,
}

pub fn router(restate_base_url: String) -> Router {
    let state = AppState {
        restate_base_url,
        http: Client::new(),
    };
    let (router, api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(health))
        .routes(routes!(status))
        .routes(routes!(get_all_sessions))
        .routes(routes!(get_session, post_session, delete_session))
        .with_state(state)
        .split_for_parts();
    router.merge(Scalar::with_url("/", api))
}

/// Calls `{service}/{key}/{handler}` on the Restate ingress and relays the
/// answer. Errors raised by a handler keep their status code (e.g. 404).
async fn forward(
    state: &AppState,
    service: &str,
    key: &str,
    handler: &str,
    input: Option<&str>,
) -> Response {
    let url = format!("{}/{service}/{key}/{handler}", state.restate_base_url);
    let mut request = state.http.post(url);
    if let Some(input) = input {
        request = request.json(input);
    }

    let upstream = match request.send().await {
        Ok(upstream) => upstream,
        Err(e) => return bad_gateway(format!("Failed to reach Restate: {e}")),
    };
    let status = upstream.status();
    let content_type = upstream.headers().get(CONTENT_TYPE).cloned();
    let body = match upstream.bytes().await {
        Ok(body) => body,
        Err(e) => return bad_gateway(format!("Failed to read Restate response: {e}")),
    };

    let mut response = (status, body).into_response();
    if let Some(content_type) = content_type {
        response.headers_mut().insert(CONTENT_TYPE, content_type);
    }
    response
}

fn bad_gateway(message: String) -> Response {
    (StatusCode::BAD_GATEWAY, message).into_response()
}

#[utoipa::path(
    get,
    path = "/health/{id}",
    params(
        ("id" = String, Path, description = "session id")
    ),
    responses(
        (status = 200, description = "worker of the session is healthy", body = String),
        (status = 404, description = "session not found", body = String),
        (status = 502, description = "worker is not healthy", body = String)
    )
)]
async fn health(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    forward(&state, "Session", &id, "health_check", None).await
}

#[utoipa::path(
    get,
    path = "/status/{id}",
    params(
        ("id" = String, Path, description = "session id")
    ),
    responses(
        (status = 200, description = "status of the session's worker", body = SessionStatusResponse),
        (status = 404, description = "session not found", body = String),
        (status = 502, description = "worker did not report a status", body = String)
    )
)]
async fn status(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    forward(&state, "Session", &id, "status_check", None).await
}

#[utoipa::path(
    get,
    path = "/session/{id}",
    params(
        ("id" = String, Path, description = "session id")
    ),
    responses(
        (status = 200, description = "session details", body = CreateSessionResponse),
        (status = 404, description = "session not found", body = String)
    )
)]
pub async fn get_session(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    forward(&state, "Session", &id, "get", None).await
}

#[utoipa::path(
    get,
    path = "/get_all_sessions",
    responses(
        (status = 200, description = "all live sessions", body = Vec<CreateSessionResponse>)
    )
)]
pub async fn get_all_sessions(State(state): State<AppState>) -> Response {
    forward(&state, "SessionIndex", INDEX_KEY, "list", None).await
}

#[utoipa::path(
    post,
    path = "/session",
    request_body = Data,
    responses(
        (status = 200, description = "session created", body = CreateSessionResponse),
        (status = 503, description = "no worker could be started", body = String)
    )
)]
pub async fn post_session(State(state): State<AppState>, Json(payload): Json<Data>) -> Response {
    // The session id doubles as the virtual object key, so it is chosen here
    let id = uuid::Uuid::new_v4().to_string();
    forward(&state, "Session", &id, "create", Some(&payload.user)).await
}

#[utoipa::path(
    delete,
    path = "/session/{id}",
    params(
        ("id" = String, Path, description = "session id")
    ),
    responses(
        (status = 200, description = "session deleted"),
        (status = 404, description = "session not found", body = String)
    )
)]
pub async fn delete_session(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    forward(&state, "Session", &id, "delete", None).await
}
