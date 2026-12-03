pub mod api;
pub mod session;
pub mod worker;

use restate_sdk::prelude::*;
use session::{Session, SessionIndex, SessionIndexService, SessionService};
use std::time::Duration;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // How long a session lives before it is expired
    let ttl = std::env::var("SESSION_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(60), Duration::from_secs);

    let restate_handle = tokio::spawn(async move {
        HttpServer::new(
            Endpoint::builder()
                .bind(SessionService::new(ttl).serve())
                .bind(SessionIndexService.serve())
                .build(),
        )
        .listen_and_serve("127.0.0.1:4000".parse().unwrap())
        .await;
    });

    let restate_ingress = "http://127.0.0.1:8080".to_string();
    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    let axum_handle = tokio::spawn(async move {
        axum::serve(listener, api::router(restate_ingress))
            .await
            .expect("axum server failed");
    });
    // Run restate + axum in background
    tokio::select! {
        _ = restate_handle => {},
        _ = axum_handle => {},
    }

    Ok(())
}
