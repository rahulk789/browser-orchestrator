use axum::{Json, Router};
use axum::{extract::Path, extract::State, http::StatusCode};
use reqwest::Client;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};
use utoipa_scalar::Scalar;
use utoipa_scalar::Servable;

use crate::session::{CreateSessionResponse, Data, INDEX_KEY};

#[derive(OpenApi)]
#[openapi(paths(health, status, get_session, post_session, delete_session))]
pub struct ApiDoc;

#[derive(Default, Clone, Deserialize, Serialize, JsonSchema)]
pub struct AppState {
    pub restate_base_url: String,
}

pub fn router(restate_base_url: String) -> Router {
    let state = AppState { restate_base_url };
    let (router, api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(health))
        .routes(routes!(status))
        .routes(routes!(get_all_sessions))
        .routes(routes!(get_session, post_session, delete_session))
        .with_state(state)
        .split_for_parts();
    router.merge(Scalar::with_url("/", api))
}

#[utoipa::path(
    get,
    path = "/health/{id}",
    params(
        ("id" = String, Path, description = "session id")
    ),
    responses(
        (status = 200, description = "health check status", body = String),
        (status = 500, description = "Internal server error", body = String)
    )
)]
async fn health(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<String, (StatusCode, String)> {
    let client = Client::new();

    let url = format!("{}/Session/{}/health_check", state.restate_base_url, id);

    let response = client.post(url).send().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to send health request: {e}"),
        )
    })?;

    let body = response.text().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read health response body: {e}"),
        )
    })?;

    Ok(body)
}

#[utoipa::path(
    get,
    path = "/status/{id}",
    params(
        ("id" = String, Path, description = "session id")
    ),
    responses(
        (status = 200, description = "Status check of worker", body = String),
        (status = 500, description = "Internal server error", body = String)
    )
)]
async fn status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<String, (StatusCode, String)> {
    let client = Client::new();

    let url = format!("{}/Session/{}/status_check", state.restate_base_url, id);

    let response = client.post(url).send().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to send status request: {e}"),
        )
    })?;

    response.text().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read status response: {e}"),
        )
    })
}

#[utoipa::path(
    get,
    path = "/session/{id}",
    params(
        ("id" = String, Path, description = "session id")
    ),
    responses(
        (status = 200, description = "session details", body = String),
        (status = 500, description = "Internal server error", body = String),
        (status = 404, description = "Not Found", body = String)
    )
)]
pub async fn get_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<String, (StatusCode, String)> {
    let client = Client::new();

    let url = format!("{}/Session/{}/get", state.restate_base_url, id);

    let response = client.post(url).send().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to send get_session request: {e}"),
        )
    })?;

    let status = response.status();
    let body = response.text().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read get_session response: {e}"),
        )
    })?;

    if status.is_success() {
        Ok(body)
    } else {
        Err((status, body))
    }
}

#[utoipa::path(
    get,
    path = "/get_all_sessions",
    responses(
        (status = 200, description = "session details", body = String),
        (status = 500, description = "Internal server error", body = String),
        (status = 404, description = "Not Found", body = String)
    )
)]
pub async fn get_all_sessions(
    State(state): State<AppState>,
) -> Result<String, (StatusCode, String)> {
    let client = Client::new();

    let url = format!("{}/SessionIndex/{}/list", state.restate_base_url, INDEX_KEY);

    let response = client.post(url).send().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to send get_session request: {e}"),
        )
    })?;

    response.text().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read get_session response: {e}"),
        )
    })
}

#[utoipa::path(
    post,
    path = "/session",
    responses(
        (status = 200, description = "session created", body = String),
        (status = 500, description = "Internal server error", body = String)
    )
)]
pub async fn post_session(
    State(state): State<AppState>,
    Json(payload): Json<Data>,
) -> Result<Json<CreateSessionResponse>, (StatusCode, String)> {
    let client = Client::new();

    // The session id doubles as the virtual object key, so it is chosen here
    let id = uuid::Uuid::new_v4();
    let url = format!("{}/Session/{}/create", state.restate_base_url, id);

    let response = client
        .post(url)
        .json(&payload.user)
        .send()
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to spawn session: {e}"),
            )
        })?;
    let raw = response.text().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read spawn response: {e}"),
        )
    })?;

    let session: CreateSessionResponse = serde_json::from_str(&raw).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Invalid session JSON: {e}"),
        )
    })?;

    Ok(Json(session))
}

#[utoipa::path(
    delete,
    path = "/session/{id}",
    params(
        ("id" = String, Path, description = "session id")
    ),
    responses(
        (status = 200, description = "session deleted", body = String),
        (status = 500, description = "Internal server error", body = String)
    )
)]
pub async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<String, (StatusCode, String)> {
    let client = Client::new();

    let url = format!("{}/Session/{}/delete", state.restate_base_url, id);

    let response = client.post(url).send().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to delete session: {e}"),
        )
    })?;

    let status = response.status();
    let body = response.text().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read delete response: {e}"),
        )
    })?;

    if status.is_success() {
        Ok(body)
    } else {
        Err((status, body))
    }
}
