//! Restate services: one `Session` virtual object per browser session, plus a
//! small `SessionIndex` object used only for listing.
//!
//! Keying by session id means separate sessions never wait on each other, and
//! each session owns exactly one `steel-browser` process for its lifetime.

use reqwest::Client;
use restate_sdk::prelude::*;
use restate_sdk::serde::Json;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;
use utoipa::ToSchema;

use crate::worker::{self, WorkerProcess};

/// The single key under which the session index lives.
pub const INDEX_KEY: &str = "all";

/// A worker can crash while creating its session; this many workers are tried.
const CREATE_ATTEMPTS: u32 = 5;
const HEALTH_INTERVAL: Duration = Duration::from_secs(10);
/// Consecutive failed health probes before a session is torn down.
const MAX_HEALTH_FAILURES: u32 = 3;

const INFO: &str = "info";
const HEALTH_FAILURES: &str = "health_failures";
const SESSIONS: &str = "sessions";

#[derive(Default, Clone, Deserialize, Serialize, JsonSchema, ToSchema)]
pub struct Data {
    pub user: String,
}

#[derive(Default, Clone, Deserialize, Serialize, JsonSchema, ToSchema)]
pub struct CreateSessionResponse {
    pub id: String,
    pub created_at: i64,
    pub data: Data,
}

#[derive(Default, Clone, Deserialize, Serialize, JsonSchema, ToSchema)]
pub struct SessionStatusResponse {
    pub session_id: String,
    pub available: bool,
}

/// Everything a session needs to remember, stored under the `info` state key.
#[derive(Clone, Serialize, Deserialize)]
struct SessionInfo {
    worker: WorkerProcess,
    user: String,
    created_at: i64,
}

impl SessionInfo {
    fn response(&self, id: &str) -> CreateSessionResponse {
        CreateSessionResponse {
            id: id.to_string(),
            created_at: self.created_at,
            data: Data {
                user: self.user.clone(),
            },
        }
    }
}

/// `GET /status` as answered by a worker.
#[derive(Deserialize)]
struct WorkerStatus {
    available: bool,
}

#[restate_sdk::object]
pub trait Session {
    async fn create(user: String) -> Result<Json<CreateSessionResponse>, HandlerError>;
    #[shared]
    async fn get() -> Result<Json<CreateSessionResponse>, HandlerError>;
    // Not `health`: the SDK answers any path ending in `/health` itself
    #[shared]
    async fn health_check() -> Result<String, HandlerError>;
    #[shared]
    async fn status_check() -> Result<Json<SessionStatusResponse>, HandlerError>;
    async fn delete() -> Result<(), HandlerError>;
    /// Fired once by a delayed self-call when the TTL is over.
    async fn expire() -> Result<(), HandlerError>;
    /// Re-schedules itself while the session lives, to notice a dead worker.
    async fn check_health() -> Result<(), HandlerError>;
}

pub struct SessionService {
    http: Client,
    ttl: Duration,
}

impl SessionService {
    pub fn new(ttl: Duration) -> Self {
        Self {
            http: Client::new(),
            ttl,
        }
    }
}

fn not_found() -> HandlerError {
    TerminalError::new_with_code(404, "session not found").into()
}

/// Turns the stored `info` value into the session, or a 404 if there is none.
fn existing(stored: Option<Json<SessionInfo>>) -> Result<SessionInfo, HandlerError> {
    stored.map(|Json(info)| info).ok_or_else(not_found)
}

/// Stops the worker, forgets the session and removes it from the index.
async fn teardown(ctx: &ObjectContext<'_>, info: SessionInfo) -> Result<(), HandlerError> {
    let process = info.worker;
    ctx.run(move || async move {
        worker::stop(process).await;
        Ok(())
    })
    .name("stop-worker")
    .await?;
    ctx.clear_all();
    ctx.object_client::<SessionIndexClient>(INDEX_KEY)
        .remove(ctx.key().to_string())
        .send();
    Ok(())
}

/// Asks a worker to create its session. `None` means the worker did not
/// answer properly, which in practice means it crashed.
async fn create_on_worker(http: &Client, port: u16, user: &str) -> Option<i64> {
    let response = http
        .post(format!("http://localhost:{port}/sessions"))
        .json(&Data {
            user: user.to_string(),
        })
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let created: CreateSessionResponse = response.json().await.ok()?;
    Some(created.created_at)
}

impl Session for SessionService {
    async fn create(
        &self,
        ctx: ObjectContext<'_>,
        user: String,
    ) -> Result<Json<CreateSessionResponse>, HandlerError> {
        // Idempotent: a repeated create for the same key returns the session
        if let Some(Json(info)) = ctx.get::<Json<SessionInfo>>(INFO).await? {
            return Ok(Json(info.response(ctx.key())));
        }

        let mut started = None;
        for _ in 0..CREATE_ATTEMPTS {
            let http = self.http.clone();
            let Json(process): Json<WorkerProcess> = ctx
                .run(move || async move {
                    worker::start(&http)
                        .await
                        .map(Json)
                        .map_err(|e| TerminalError::new(e).into())
                })
                .name("start-worker")
                .await?;

            let (http, name) = (self.http.clone(), user.clone());
            let Json(created_at): Json<Option<i64>> = ctx
                .run(move || async move {
                    Ok(Json(create_on_worker(&http, process.port, &name).await))
                })
                .name("create-session")
                .await?;

            match created_at {
                Some(created_at) => {
                    started = Some((process, created_at));
                    break;
                }
                None => {
                    // The worker is unusable; make sure it is gone and retry
                    ctx.run(move || async move {
                        worker::stop(process).await;
                        Ok(())
                    })
                    .name("stop-failed-worker")
                    .await?;
                }
            }
        }
        let (worker, created_at) = started.ok_or_else(|| {
            TerminalError::new_with_code(
                503,
                format!("no worker could create a session in {CREATE_ATTEMPTS} attempts"),
            )
        })?;

        let info = SessionInfo {
            worker,
            user,
            created_at,
        };
        let response = info.response(ctx.key());
        ctx.set(INFO, Json(info));

        ctx.object_client::<SessionIndexClient>(INDEX_KEY)
            .add(Json(response.clone()))
            .send();
        let me = ctx.object_client::<SessionClient>(ctx.key());
        me.expire().send_after(self.ttl);
        me.check_health().send_after(HEALTH_INTERVAL);

        Ok(Json(response))
    }

    async fn get(
        &self,
        ctx: SharedObjectContext<'_>,
    ) -> Result<Json<CreateSessionResponse>, HandlerError> {
        let info = existing(ctx.get(INFO).await?)?;
        Ok(Json(info.response(ctx.key())))
    }

    async fn health_check(&self, ctx: SharedObjectContext<'_>) -> Result<String, HandlerError> {
        let info = existing(ctx.get(INFO).await?)?;
        let http = self.http.clone();
        let port = info.worker.port;
        let healthy: bool = ctx
            .run(move || async move { Ok(worker::is_healthy(&http, port).await) })
            .name("probe-health")
            .await?;
        if healthy {
            Ok("ok".to_string())
        } else {
            Err(TerminalError::new_with_code(502, "worker is not healthy").into())
        }
    }

    async fn status_check(
        &self,
        ctx: SharedObjectContext<'_>,
    ) -> Result<Json<SessionStatusResponse>, HandlerError> {
        let info = existing(ctx.get(INFO).await?)?;
        let http = self.http.clone();
        let port = info.worker.port;
        let Json(available): Json<Option<bool>> = ctx
            .run(move || async move {
                let status = async {
                    let response = http
                        .get(format!("http://localhost:{port}/status"))
                        .send()
                        .await
                        .ok()?;
                    response.json::<WorkerStatus>().await.ok()
                };
                Ok(Json(status.await.map(|s| s.available)))
            })
            .name("fetch-status")
            .await?;
        let available = available
            .ok_or_else(|| TerminalError::new_with_code(502, "worker did not report a status"))?;
        Ok(Json(SessionStatusResponse {
            session_id: ctx.key().to_string(),
            available,
        }))
    }

    async fn delete(&self, ctx: ObjectContext<'_>) -> Result<(), HandlerError> {
        let info = existing(ctx.get(INFO).await?)?;
        teardown(&ctx, info).await
    }

    async fn expire(&self, ctx: ObjectContext<'_>) -> Result<(), HandlerError> {
        // Already deleted: the timer has nothing left to do
        match ctx.get::<Json<SessionInfo>>(INFO).await? {
            Some(Json(info)) => teardown(&ctx, info).await,
            None => Ok(()),
        }
    }

    async fn check_health(&self, ctx: ObjectContext<'_>) -> Result<(), HandlerError> {
        let Some(Json(info)) = ctx.get::<Json<SessionInfo>>(INFO).await? else {
            return Ok(()); // session is gone, stop the loop
        };

        let http = self.http.clone();
        let port = info.worker.port;
        let healthy: bool = ctx
            .run(move || async move { Ok(worker::is_healthy(&http, port).await) })
            .name("probe-health")
            .await?;

        if healthy {
            ctx.clear(HEALTH_FAILURES);
        } else {
            let failures = ctx.get::<u32>(HEALTH_FAILURES).await?.unwrap_or(0) + 1;
            if failures >= MAX_HEALTH_FAILURES {
                return teardown(&ctx, info).await;
            }
            ctx.set(HEALTH_FAILURES, failures);
        }

        ctx.object_client::<SessionClient>(ctx.key())
            .check_health()
            .send_after(HEALTH_INTERVAL);
        Ok(())
    }
}

/// Lists live sessions. Handlers only touch state, so the single key is held
/// for microseconds and never across I/O.
#[restate_sdk::object]
pub trait SessionIndex {
    async fn add(session: Json<CreateSessionResponse>) -> Result<(), HandlerError>;
    async fn remove(id: String) -> Result<(), HandlerError>;
    #[shared]
    async fn list() -> Result<Json<Vec<CreateSessionResponse>>, HandlerError>;
}

pub struct SessionIndexService;

type Sessions = BTreeMap<String, CreateSessionResponse>;

fn stored(sessions: Option<Json<Sessions>>) -> Sessions {
    sessions.map(|Json(sessions)| sessions).unwrap_or_default()
}

impl SessionIndex for SessionIndexService {
    async fn add(
        &self,
        ctx: ObjectContext<'_>,
        Json(session): Json<CreateSessionResponse>,
    ) -> Result<(), HandlerError> {
        let mut all = stored(ctx.get(SESSIONS).await?);
        all.insert(session.id.clone(), session);
        ctx.set(SESSIONS, Json(all));
        Ok(())
    }

    async fn remove(&self, ctx: ObjectContext<'_>, id: String) -> Result<(), HandlerError> {
        let mut all = stored(ctx.get(SESSIONS).await?);
        if all.remove(&id).is_some() {
            ctx.set(SESSIONS, Json(all));
        }
        Ok(())
    }

    async fn list(
        &self,
        ctx: SharedObjectContext<'_>,
    ) -> Result<Json<Vec<CreateSessionResponse>>, HandlerError> {
        Ok(Json(stored(ctx.get(SESSIONS).await?).into_values().collect()))
    }
}
