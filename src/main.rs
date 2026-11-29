//! mc-panel: local web panel that installs and runs Fabric Minecraft servers
//! with Geyser/Floodgate (Bedrock crossplay), ViaFabric and Modrinth mods.

mod api;
mod files;
mod host;
mod server;

use anyhow::Result;
use api::*;
use axum::{
    Router,
    http::header,
    middleware,
    response::{Html, IntoResponse},
    routing::{get, post},
};
use server::{App, UA};
use std::{collections::HashMap, fs, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;

#[tokio::main]
async fn main() -> Result<()> {
    let data = std::env::var("MC_PANEL_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("data"));
    fs::create_dir_all(data.join("servers"))?;
    let data = data.canonicalize()?;
    let port: u16 = std::env::var("MC_PANEL_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8765);
    let app = Arc::new(App {
        data,
        http: reqwest::Client::builder()
            .user_agent(UA)
            .timeout(Duration::from_secs(300))
            .build()?,
        rts: Mutex::new(HashMap::new()),
        online: Mutex::new(None),
    });
    // Warm the network cache so the first page load does not wait on Fabric/ipify.
    let warm = app.clone();
    tokio::spawn(async move { warm.online_meta().await });

    let router = Router::new()
        .route("/", get(|| async { Html(include_str!("web/index.html")) }))
        .route(
            "/app.js",
            get(|| async { asset("text/javascript", include_str!("web/app.js")) }),
        )
        .route(
            "/style.css",
            get(|| async { asset("text/css", include_str!("web/style.css")) }),
        )
        .route("/api/meta", get(meta))
        .route("/api/servers", get(list).post(create))
        .route("/api/servers/{id}", get(detail).put(update).delete(delete))
        .route("/api/servers/{id}/logs", get(logs))
        .route("/api/servers/{id}/command", post(command))
        .route("/api/servers/{id}/players", post(players))
        .route("/api/servers/{id}/{action}", post(action))
        .route("/api/mods/search", get(mod_search))
        .layer(middleware::from_fn(guard))
        .with_state(app.clone());

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!(
        "mc-panel on http://127.0.0.1:{port}  (data: {})",
        app.data.display()
    );
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    println!("stopping running servers...");
    let ids: Vec<String> = app.rts.lock().await.keys().cloned().collect();
    for id in &ids {
        let _ = app.stop(id).await;
    }
    for id in &ids {
        app.wait_stopped(id).await;
    }
    Ok(())
}

fn asset(ct: &'static str, body: &'static str) -> impl IntoResponse {
    // no-cache: the browser revalidates, so a rebuilt panel never runs stale JS.
    (
        [
            (header::CONTENT_TYPE, ct),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
}

async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("signal handler");
    tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
}
