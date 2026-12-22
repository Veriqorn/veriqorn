//! State shared by every request.

use super::{
    ai::Ai,
    auth::password::PasswordHasher,
    config::Config,
    db::Connection,
    domains::{dashboards::MetricsCache, imports::ImportLimits, live::LiveState, mcp::McpState},
    error::HttpError,
    events::RunEvents,
    http::rate_limit::RateLimiter,
    storage::Storage,
};
use crate::session_jwt::SessionPolicy;
use deadpool_postgres::Pool;
use std::sync::Arc;

pub struct Server {
    pub config: Config,
    pub sessions: SessionPolicy,
    pub passwords: PasswordHasher,
    pub(super) rate_limiter: RateLimiter,
    pub(super) dashboard_metrics: MetricsCache,
    pub(super) storage: Storage,
    pub(super) mcp: McpState,
    pub(super) ai: Ai,
    pub(super) events: RunEvents,
    pub(super) imports: ImportLimits,
    pub(super) live: LiveState,
    pool: Pool,
}

#[derive(Clone)]
pub struct ServerState(Arc<Server>);

impl ServerState {
    pub fn new(config: Config, pool: Pool) -> Self {
        let sessions = SessionPolicy::new(
            &config.jwt_secret,
            config.jwt_issuer.clone(),
            config.jwt_audience.clone(),
        );
        let storage = Storage::new(&config.storage);
        Self(Arc::new(Server {
            config,
            sessions,
            passwords: PasswordHasher::default(),
            rate_limiter: RateLimiter::default(),
            dashboard_metrics: MetricsCache::default(),
            storage,
            mcp: McpState::default(),
            ai: Ai::default(),
            events: RunEvents::default(),
            imports: ImportLimits::default(),
            live: LiveState::default(),
            pool,
        }))
    }

    /// Takes a pooled connection. Drop it before slow work that needs no database.
    pub async fn db(&self) -> Result<Connection, HttpError> {
        Ok(self.0.pool.get().await?)
    }
}

impl std::ops::Deref for ServerState {
    type Target = Server;

    fn deref(&self) -> &Server {
        &self.0
    }
}
