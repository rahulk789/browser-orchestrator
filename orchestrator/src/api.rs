use axum::{Json, Router};
use axum::{extract::Path, extract::State, http::StatusCode};
use reqwest::Client;
use restate_sdk::prelude::*;
use restate_sdk::serde::Json as RestateJson;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashSet;
use std::net::TcpListener;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use utoipa::{OpenApi, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};
use utoipa_scalar::Scalar;
use utoipa_scalar::Servable;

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

#[derive(Default, Clone, Deserialize, Serialize, JsonSchema)]
pub struct Session {
    id: String,
    available: bool,
    worker_id: String,
    user: String,
    #[serde(default)]
    created_at: i64,
}

#[derive(Default, Clone, Deserialize, Serialize)]
pub struct Worker {
    id: String,
    port: Option<u16>,
    available: bool,
}

#[derive(Serialize, Deserialize)]
struct HealthCheckResult {
    worker_id: String,
    is_healthy: bool,
    port: u16,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Pool {
    session_list: Vec<Session>,
    worker_list: Vec<Worker>,
    #[serde(default)]
    polling_started: bool,
}

impl Pool {
    fn update_availabilities(&mut self) {
        for w in &mut self.worker_list {
            w.available = !self.session_list.iter().any(|s| s.worker_id == w.id);
        }
    }
}

#[derive(Default, Clone, Deserialize, Serialize, JsonSchema, ToSchema)]
pub struct CreateSessionResponse {
    id: String,
    created_at: i64,
    data: Data,
}

#[derive(Default, Clone, Deserialize, Serialize, JsonSchema, ToSchema)]
pub struct SessionStatusResponse {
    session_id: String,
    available: bool,
}

#[derive(Default, Clone, Deserialize, Serialize, JsonSchema, ToSchema)]
pub struct Data {
    pub user: String,
}

// Restate service definition
#[restate_sdk::object]
pub trait WorkerPoolService {
    async fn poll_stale_sessions() -> Result<(), HandlerError>;
    async fn poll_stale_workers() -> Result<(), HandlerError>;
    async fn spawn_worker(user: String)
    -> Result<RestateJson<CreateSessionResponse>, HandlerError>;
    async fn health_check(session_id: String) -> Result<String, HandlerError>;
    async fn status_check(
        session_id: String,
    ) -> Result<RestateJson<SessionStatusResponse>, HandlerError>;
    async fn get_session(
        session_id: String,
    ) -> Result<RestateJson<CreateSessionResponse>, HandlerError>;
    async fn get_all_sessions() -> Result<RestateJson<Vec<CreateSessionResponse>>, HandlerError>;
    async fn delete_session(session_id: String) -> Result<String, HandlerError>;
}

// Restate service implementation
impl WorkerPoolService for Pool {
    // Helps with inducing TTL based session timeouts
    async fn poll_stale_sessions(&self, ctx: ObjectContext<'_>) -> Result<(), HandlerError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let mut pool: Pool = match ctx.get::<Vec<u8>>("pool_state").await? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => return Ok(()), // nothing to do
        };

        let mut remaining_sessions = Vec::new();

        for session in pool.session_list.into_iter() {
            let age = now - session.created_at;

            if age < 60 {
                remaining_sessions.push(session);
                continue;
            }

            // stale session → delete remotely
            let worker = pool
                .worker_list
                .iter_mut()
                .find(|w| w.id == session.worker_id);

            if let Some(worker) = worker {
                if let Some(port) = worker.port {
                    let session_id = session.id.clone();

                    ctx.run(move || async move {
                        let client = Client::new();
                        let _ = client
                            .delete(format!(
                                "http://localhost:{}/sessions/{}",
                                port, session_id
                            ))
                            .send()
                            .await;
                        Ok(())
                    })
                    .await?;
                }
            }
        }

        pool.session_list = remaining_sessions;
        pool.update_availabilities();

        ctx.set("pool_state", serde_json::to_vec(&pool)?);

        // Schedule next poll
        ctx.object_client::<WorkerPoolServiceClient>(ctx.key())
            .poll_stale_sessions()
            .send_after(Duration::from_secs(10));

        Ok(())
    }

    async fn poll_stale_workers(&self, ctx: ObjectContext<'_>) -> Result<(), HandlerError> {
        let mut pool: Pool = match ctx.get::<Vec<u8>>("pool_state").await? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => return Ok(()),
        };

        // Collect all futures first (don't await yet)
        let mut health_checks = Vec::new();

        for worker in pool.worker_list.iter() {
            let port = worker.port.unwrap_or_default();
            let worker_id = worker.id.clone();

            // Create future but don't await
            let check = ctx.run(move || async move {
                let make_check = async {
                    let client = Client::builder()
                        .timeout(std::time::Duration::from_secs(2))
                        .build()
                        .ok()?;

                    let response = client
                        .get(format!("http://localhost:{}/health", port))
                        .send()
                        .await
                        .ok()?;

                    let body = response.text().await.ok()?;
                    Some(HealthCheckResult {
                        worker_id,
                        is_healthy: body == "ok",
                        port,
                    })
                };
                Ok(RestateJson(make_check.await))
            });

            health_checks.push(check);
        }

        // Execute all health checks in parallel
        let results = futures::future::join_all(health_checks).await;

        // Process results
        let mut healthy_worker_ids = HashSet::new();
        for res in results {
            if let Ok(RestateJson(Some(hc_res))) = res {
                if hc_res.is_healthy {
                    healthy_worker_ids.insert(hc_res.worker_id);
                }
            }
        }

        // Retain only healthy workers
        pool.worker_list.retain(|w| healthy_worker_ids.contains(&w.id));

        // Retain only sessions that belong to healthy workers
        pool.session_list.retain(|s| healthy_worker_ids.contains(&s.worker_id));

        // Update worker availabilities
        pool.update_availabilities();

        ctx.set("pool_state", serde_json::to_vec(&pool)?);

        // Schedule next poll
        ctx.object_client::<WorkerPoolServiceClient>(ctx.key())
            .poll_stale_workers()
            .send_after(Duration::from_secs(60));

        Ok(())
    }

    async fn health_check(
        &self,
        ctx: ObjectContext<'_>,
        session_id: String,
    ) -> Result<String, HandlerError> {
        let pool: Pool = match ctx.get::<Vec<u8>>("pool_state").await? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Pool::default(),
        };

        let session = pool
            .session_list
            .iter()
            .find(|s| s.id == session_id)
            .ok_or(TerminalError::new(format!(
                "Error fetching session from session_list"
            )))?;

        let worker = pool
            .worker_list
            .iter()
            .find(|w| w.id == session.worker_id)
            .ok_or(TerminalError::new(format!(
                "Error fetching session_worker from worker_list"
            )))?;

        let worker_port = worker
            .port
            .ok_or(TerminalError::new(format!("Error fetching worker port")))?;

        let client = Client::new();
        let health_status: String = ctx
            .run(move || async move {
                let response = client
                    .get(format!("http://localhost:{}/health", worker_port))
                    .send()
                    .await
                    .map_err(|e| {
                        TerminalError::new(format!("Failed to send health request: {}", e))
                    })?;

                let body = response.text().await.map_err(|e| {
                    TerminalError::new(format!("Failed to read health response body: {}", e))
                })?;

                Ok(body)
            })
            .await?;

        Ok(health_status)
    }

    async fn status_check(
        &self,
        ctx: ObjectContext<'_>,
        session_id: String,
    ) -> Result<RestateJson<SessionStatusResponse>, HandlerError> {
        let pool: Pool = match ctx.get::<Vec<u8>>("pool_state").await? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Pool::default(),
        };

        let session = pool
            .session_list
            .iter()
            .find(|s| s.id == session_id)
            .ok_or(TerminalError::new(format!(
                "Error fetching session from session_list"
            )))?;

        let worker = pool
            .worker_list
            .iter()
            .find(|w| w.id == session.worker_id)
            .ok_or(TerminalError::new(format!(
                "Error fetching session_worker from worker_list"
            )))?;

        let worker_port = worker
            .port
            .ok_or(TerminalError::new(format!("Error fetching worker port")))?;

        let client = Client::new();
        let status_response: String = ctx
            .run(move || async move {
                let response = client
                    .get(format!("http://localhost:{}/status", worker_port))
                    .send()
                    .await
                    .map_err(|e| {
                        TerminalError::new(format!("Failed to send status request: {}", e))
                    })?;

                let body = response.text().await.map_err(|e| {
                    TerminalError::new(format!("Failed to read status response body: {}", e))
                })?;

                Ok(body)
            })
            .await?;
        let parsed: SessionStatusResponse = serde_json::from_str(&status_response.clone())
            .map_err(|e| TerminalError::new(format!("Invalid JSON response: {}", e)))?;

        Ok(RestateJson(parsed))
    }

    async fn spawn_worker(
        &self,
        mut ctx: ObjectContext<'_>,
        user: String,
    ) -> Result<RestateJson<CreateSessionResponse>, HandlerError> {
        let mut pool: Pool = match ctx.get::<Vec<u8>>("pool_state").await? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Pool::default(),
        };

        // Try to find an available worker
        let mut reused_worker = None;
        for w in pool.worker_list.iter_mut() {
            if w.available && w.port.is_some() {
                w.available = false;
                reused_worker = Some((w.id.clone(), w.port.unwrap()));
                break;
            }
        }

        let (worker_id, worker_port) = match reused_worker {
            Some((w_id, w_port)) => (w_id, w_port),
            None => {
                // Determine active ports to avoid TOCTOU collision
                let active_ports: Vec<u16> = pool
                    .worker_list
                    .iter()
                    .filter_map(|w| w.port)
                    .collect();

                let ready_port = get_port(&active_ports).ok_or_else(|| {
                    TerminalError::new("No ports available".to_string())
                })?;

                ctx.run(|| async {
                    Command::new("steel-browser")
                        .env("PORT", ready_port.to_string())
                        .spawn()
                        .map(|_| ())
                        .map_err(|e| {
                            TerminalError::new(format!("Error starting steel-browser: {}", e)).into()
                        })
                })
                .await?;

                // Give it a moment to start
                ctx.sleep(std::time::Duration::from_millis(500)).await?;
                let w_id = ctx.rand_uuid().to_string();

                let new_worker = Worker {
                    id: w_id.clone(),
                    port: Some(ready_port),
                    available: false,
                };
                pool.worker_list.insert(0, new_worker);
                (w_id, ready_port)
            }
        };

        let spawn_session: String = ctx
            .run(move || async move {
                let client = Client::new();

                let response = client
                    .post(format!("http://localhost:{}/sessions", worker_port))
                    .json(&serde_json::json!({ "user": user }))
                    .send()
                    .await
                    .map_err(|e| TerminalError::new(format!("Failed to create session: {}", e)))?;

                let body = response.text().await.map_err(|e| {
                    TerminalError::new(format!("Failed to read response body: {}", e))
                })?;

                Ok(body)
            })
            .await?;

        let parsed: CreateSessionResponse = serde_json::from_str(&spawn_session.clone())
            .map_err(|e| TerminalError::new(format!("Invalid JSON response: {}", e)))?;

        let session = Session {
            id: parsed.id.clone(),
            available: true,
            worker_id: worker_id.clone(),
            user: parsed.data.user.clone(),
            created_at: parsed.created_at,
        };

        // Update Session
        pool.session_list.insert(0, session.clone());

        // Update worker availabilities
        pool.update_availabilities();

        // Start periodic polling loops if they haven't started
        if !pool.polling_started {
            pool.polling_started = true;
            ctx.object_client::<WorkerPoolServiceClient>(ctx.key())
                .poll_stale_sessions()
                .send();
            ctx.object_client::<WorkerPoolServiceClient>(ctx.key())
                .poll_stale_workers()
                .send();
        }

        let bytes = serde_json::to_vec(&pool)?;
        // Persist state
        ctx.set("pool_state", bytes);
        Ok(RestateJson(parsed))
    }

    async fn get_session(
        &self,
        ctx: ObjectContext<'_>,
        session_id: String,
    ) -> Result<RestateJson<CreateSessionResponse>, HandlerError> {
        let pool: Pool = match ctx.get::<Vec<u8>>("pool_state").await? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Pool::default(),
        };

        let session = pool
            .session_list
            .iter()
            .find(|s| s.id == session_id)
            .ok_or(TerminalError::new(format!(
                "Error fetching session from session_list"
            )))?;

        let worker = pool
            .worker_list
            .iter()
            .find(|w| w.id == session.worker_id)
            .ok_or(TerminalError::new(format!(
                "Error fetching session_worker from worker_list"
            )))?;

        let worker_port = worker
            .port
            .ok_or(TerminalError::new(format!("Error fetching worker port")))?;

        let client = Client::new();
        let session_body: String = ctx
            .run(move || async move {
                let response = client
                    .get(format!(
                        "http://localhost:{}/sessions/{}",
                        worker_port, session.id
                    ))
                    .send()
                    .await
                    .map_err(|e| {
                        TerminalError::new(format!("Failed to send get_session request: {}", e))
                    })?;
                let body = response.text().await.map_err(|e| {
                    TerminalError::new(format!("Failed to read health response body: {}", e))
                })?;

                Ok(body)
            })
            .await?;
        let parsed: CreateSessionResponse = serde_json::from_str(&session_body.clone())
            .map_err(|e| TerminalError::new(format!("Invalid JSON response: {}", e)))?;

        Ok(RestateJson(parsed))
    }

    async fn get_all_sessions(
        &self,
        ctx: ObjectContext<'_>,
    ) -> Result<RestateJson<Vec<CreateSessionResponse>>, HandlerError> {
        let pool: Pool = match ctx.get::<Vec<u8>>("pool_state").await? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Pool::default(),
        };

        let results: Vec<CreateSessionResponse> = pool
            .session_list
            .iter()
            .map(|s| CreateSessionResponse {
                id: s.id.clone(),
                created_at: s.created_at,
                data: Data {
                    user: s.user.clone(),
                },
            })
            .collect();

        Ok(RestateJson(results))
    }

    async fn delete_session(
        &self,
        ctx: ObjectContext<'_>,
        session_id: String,
    ) -> Result<String, HandlerError> {
        let mut pool: Pool = match ctx.get::<Vec<u8>>("pool_state").await? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Pool::default(),
        };

        let session_idx = pool
            .session_list
            .iter()
            .position(|s| s.id == session_id)
            .ok_or(TerminalError::new(format!(
                "Error fetching session from session_list"
            )))?;
        let session = pool.session_list.remove(session_idx);

        let worker = pool
            .worker_list
            .iter_mut()
            .find(|w| w.id == session.worker_id)
            .ok_or(TerminalError::new(format!(
                "Error fetching session_worker from worker_list"
            )))?;

        let worker_port = worker
            .port
            .ok_or(TerminalError::new(format!("Error fetching worker port")))?;

        let client = Client::new();
        let delete_session: String = ctx
            .run(move || async move {
                let response = client
                    .delete(format!(
                        "http://localhost:{}/sessions/{}",
                        worker_port, session.id
                    ))
                    .send()
                    .await
                    .map_err(|e| {
                        TerminalError::new(format!("Failed to send delete request: {}", e))
                    })?;

                let body = response.text().await.map_err(|e| {
                    TerminalError::new(format!("Failed to read delete response body: {}", e))
                })?;

                Ok(body)
            })
            .await?;

        // Update worker availabilities
        pool.update_availabilities();

        let bytes = serde_json::to_vec(&pool)?;
        // Persist state
        ctx.set("pool_state", bytes);
        Ok(delete_session)
    }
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

    let url = format!(
        "{}/WorkerPoolService/pool/health_check",
        state.restate_base_url
    );

    let response = client.post(url).json(&id).send().await.map_err(|e| {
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

    let url = format!(
        "{}/WorkerPoolService/pool/status_check",
        state.restate_base_url
    );

    let response = client.post(url).json(&id).send().await.map_err(|e| {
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

    let url = format!(
        "{}/WorkerPoolService/pool/get_session",
        state.restate_base_url
    );

    let response = client.post(url).json(&id).send().await.map_err(|e| {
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
        if body.contains("Error fetching session from session_list") || body.contains("Error fetching session_worker from worker_list") {
            Err((StatusCode::NOT_FOUND, body))
        } else {
            Err((status, body))
        }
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

    let url = format!(
        "{}/WorkerPoolService/pool/get_all_sessions",
        state.restate_base_url
    );

    let response = client.get(url).send().await.map_err(|e| {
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

    let url = format!(
        "{}/WorkerPoolService/pool/spawn_worker",
        state.restate_base_url
    );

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

    let url = format!(
        "{}/WorkerPoolService/pool/delete_session",
        state.restate_base_url
    );

    let response = client.post(url).json(&id).send().await.map_err(|e| {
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
        if body.contains("Error fetching session from session_list") || body.contains("Error fetching session_worker from worker_list") {
            Err((StatusCode::NOT_FOUND, body))
        } else {
            Err((status, body))
        }
    }
}

// Fixed for TOCTOU and concurrent collision prevention
pub fn get_port(active_ports: &[u16]) -> Option<u16> {
    let min_port: u16 = 3000;
    let max_port: u16 = u16::MAX;
    for p in min_port..max_port {
        if active_ports.contains(&p) {
            continue;
        }
        if TcpListener::bind(("0.0.0.0", p)).is_ok() {
            return Some(p);
        }
    }
    None
}
