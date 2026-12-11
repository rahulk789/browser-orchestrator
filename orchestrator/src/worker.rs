//! Lifecycle of `steel-browser` worker processes: start, readiness, stop.
//!
//! Everything here is a side effect, so callers must wrap these functions in
//! `ctx.run` to have the result journaled by Restate.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::net::TcpListener;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::{Child, Command};

const WORKER_BIN: &str = "steel-browser";
/// How many ports to try before giving up on starting a worker.
const START_ATTEMPTS: u32 = 5;
/// How long a freshly spawned worker gets to answer `/health`.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const READY_INTERVAL: Duration = Duration::from_millis(50);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// A running worker, as recorded in Restate state.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct WorkerProcess {
    pub port: u16,
    pub pid: u32,
}

/// Kills the child if startup is abandoned (error, or the future is dropped)
/// before the worker was handed over to the caller.
struct StartGuard(Option<Child>);

impl Drop for StartGuard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.start_kill();
        }
    }
}

enum Startup {
    Ready,
    Exited,
    TimedOut,
}

/// Picks a port, spawns a worker on it and waits until it answers `/health`.
///
/// Port choice and spawn happen in the same step so that a replay can never
/// pair a journaled spawn with a different port. Probing a port and binding
/// it later is inherently racy, so the race is detected instead of assumed
/// away: if the worker exits during startup (it lost the port) another port
/// is tried.
pub async fn start(http: &Client) -> Result<WorkerProcess, String> {
    for _ in 0..START_ATTEMPTS {
        let port = free_port()?;
        let child = Command::new(WORKER_BIN)
            .env("PORT", port.to_string())
            .spawn()
            .map_err(|e| format!("Error starting {WORKER_BIN}: {e}"))?;
        let pid = child
            .id()
            .ok_or_else(|| format!("{WORKER_BIN} exited before reporting a pid"))?;
        let mut guard = StartGuard(Some(child));

        match wait_ready(http, port, guard.0.as_mut().expect("child is present")).await {
            Startup::Ready => {
                // Hand over: dropping the child without killing it leaves the
                // process running; tokio reaps it when it eventually exits.
                guard.0.take();
                return Ok(WorkerProcess { port, pid });
            }
            Startup::Exited => continue,
            Startup::TimedOut => {
                return Err(format!(
                    "{WORKER_BIN} on port {port} was not ready after {READY_TIMEOUT:?}"
                ));
            }
        }
    }
    Err(format!(
        "{WORKER_BIN} failed to start on {START_ATTEMPTS} different ports"
    ))
}

async fn wait_ready(http: &Client, port: u16, child: &mut Child) -> Startup {
    let deadline = Instant::now() + READY_TIMEOUT;
    while Instant::now() < deadline {
        if exited(child) {
            return Startup::Exited;
        }
        // Check the child again after a good answer: if it has exited, the
        // answer came from some other process that owns the port.
        if is_healthy(http, port).await && !exited(child) {
            return Startup::Ready;
        }
        tokio::time::sleep(READY_INTERVAL).await;
    }
    Startup::TimedOut
}

fn exited(child: &mut Child) -> bool {
    !matches!(child.try_wait(), Ok(None))
}

/// Asks the OS for a currently unused port.
fn free_port() -> Result<u16, String> {
    TcpListener::bind(("0.0.0.0", 0))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .map_err(|e| format!("No free port available: {e}"))
}

/// True if the worker on `port` answers its health endpoint with `ok`.
pub async fn is_healthy(http: &Client, port: u16) -> bool {
    let response = http
        .get(format!("http://localhost:{port}/health"))
        .timeout(PROBE_TIMEOUT)
        .send()
        .await;
    match response {
        Ok(r) if r.status().is_success() => r.text().await.is_ok_and(|body| body == "ok"),
        _ => false,
    }
}

/// Terminates a worker. Safe to repeat: a process that is already gone, or a
/// pid that now belongs to something else, is left alone.
pub async fn stop(worker: WorkerProcess) {
    if !is_worker(worker.pid) {
        return;
    }
    let _ = Command::new("kill")
        .arg(worker.pid.to_string())
        .status()
        .await;
}

/// Guards against pid reuse: recorded pids outlive orchestrator restarts and
/// reboots, so check the process is still a worker before signalling it.
fn is_worker(pid: u32) -> bool {
    if !std::path::Path::new("/proc/self").exists() {
        return true; // no procfs to check against
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name.trim() == WORKER_BIN)
}

/// Wall-clock time in whole seconds since the Unix epoch.
pub fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
