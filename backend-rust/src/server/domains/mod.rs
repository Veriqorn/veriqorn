//! One module per domain. Each exposes `routes()` and keeps its SQL, rules and
//! handlers to itself. To add a domain, create the module and merge it here.

mod ai_coverage;
mod ai_failures;
mod ai_gateway;
mod ai_index;
pub(super) mod ai_kb;
mod ai_retrieval;
mod ai_webhooks;
mod auth;
mod chat;
pub(super) mod dashboards;
mod health;
pub(super) mod imports;
pub(super) mod live;
pub(super) mod mcp;
mod members;
mod notifications;
mod platform_update;
mod profile;
mod projects;
pub(super) mod reruns;
pub(super) mod runs;
mod settings;
mod storage;
mod test_case_ids;
mod trace_viewer;
mod users;

use super::routes::Routes;

pub fn routes() -> Routes {
    Routes::default()
        .merge(health::routes())
        .merge(auth::routes())
        .merge(profile::routes())
        .merge(users::routes())
        .merge(projects::routes())
        .merge(members::routes())
        .merge(settings::routes())
        .merge(platform_update::routes())
        .merge(dashboards::routes())
        .merge(notifications::routes())
        .merge(reruns::routes())
        .merge(runs::routes())
        .merge(imports::routes())
        .merge(test_case_ids::routes())
        .merge(storage::routes())
        .merge(chat::routes())
        .merge(mcp::routes())
        .merge(ai_gateway::routes())
        .merge(ai_index::routes())
        .merge(ai_kb::routes())
        .merge(ai_retrieval::routes())
        .merge(ai_failures::routes())
        .merge(ai_coverage::routes())
        .merge(ai_webhooks::routes())
        .merge(live::routes())
        .merge(trace_viewer::routes())
}
