//! Public API server: the replacement for the Bun backend.
//!
//! See `README.md` for the module layout and the rules for adding a route.

mod ai;
mod auth;
mod config;
mod db;
mod domains;
mod error;
mod events;
mod healthcheck;
mod http;
mod llm;
mod outbound;
#[cfg(test)]
mod route_list;
mod routes;
mod schema;
mod state;
mod storage;
#[cfg(test)]
pub(crate) mod testing;
mod timestamps;
mod validation;

use axum::{Router, extract::DefaultBodyLimit, middleware::from_fn_with_state};
use config::Config;
use error::HttpError;
pub use healthcheck::healthcheck;
use routes::Routes;
use state::ServerState;
use std::{error::Error, net::Ipv4Addr, time::Duration};
use tokio::{net::TcpListener, sync::watch};
use tower_http::catch_panic::CatchPanicLayer;

/// Docker stops a container 10 seconds after SIGTERM.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(8);

/// Reads the configuration, prepares the database and serves until a signal.
pub async fn run() -> Result<(), Box<dyn Error>> {
    let config = Config::from_env()?;
    let pool = db::create_pool(&config.database)?;
    let outcome = schema::prepare(&pool, &config).await?;
    eprintln!("Database schema: {outcome}");

    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, config.port)).await?;
    eprintln!("veriqorn-server listens on {}", listener.local_addr()?);
    let state = ServerState::new(config, pool.clone());
    tokio::spawn(domains::reruns::worker(state.clone()));
    tokio::spawn(domains::imports::watch(state.clone()));
    ai::start(&state);
    tokio::spawn(domains::ai_kb::worker(state.clone()));
    let app = app(domains::routes(), state);

    let (stop, mut stopping) = watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = stop.send(true);
    });
    let serving = http::serve::serve(listener, app, http::serve::LIMITS, stopping.clone());
    tokio::select! {
        () = serving => {}
        () = async {
            let _ = stopping.wait_for(|stop| *stop).await;
            eprintln!("Stopping: waiting for open requests");
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        } => eprintln!("Stopped with requests still open"),
    }
    pool.close();
    Ok(())
}

/// The router with everything around it. The pipeline is on an outer router
/// because it rewrites the path, which must happen before routing.
fn app(routes: Routes, state: ServerState) -> Router {
    let routes = routes
        .into_router()
        .fallback(async || HttpError::route_not_found())
        .layer(DefaultBodyLimit::max(http::DEFAULT_BODY_LIMIT))
        .layer(CatchPanicLayer::custom(|_| {
            http::error_response(HttpError::internal("a handler panicked"))
        }))
        .with_state(state.clone());
    Router::new()
        .fallback_service(routes)
        .layer(from_fn_with_state(state, http::pipeline))
}

async fn shutdown_signal() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}
