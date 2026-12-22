//! Veriqorn Rust backend.
//!
//! The crate holds two programs that share one set of domain modules:
//!
//! * [`server`] is the public API server (`veriqorn-server`).
//! * [`sidecar`] is the internal helper that the Bun backend calls
//!   (`veriqorn-rust-runs-reader`).
//!
//! The flat modules below own SQL and pure computations. Both programs call
//! into them, so a rule lives in one place.

mod accounts;
mod ai_results;
mod allure;
mod api_keys;
mod chat;
mod coverage_reads;
mod failure_synthesis;
mod index_catalog;
mod index_chunks;
mod index_doc_frequency;
mod index_job_queue;
mod index_job_shadow;
mod index_path_hints;
mod index_tokens;
mod kb_reads;
mod member_reads;
mod member_writes;
mod notifications;
mod postgres_transport;
mod project_reads;
mod project_writes;
mod rerun_jobs;
mod result_writes;
mod retrieval_path_hints;
mod retrieval_score;
mod retrieval_symbol_hints;
mod run_reads;
mod run_results;
mod run_writes;
mod session_jwt;
mod session_users;
mod settings_reads;
mod test_case_ids;

pub mod server;
pub mod sidecar;

use sidecar::{
    ApiError, AppState, ComputeState, constant_time_eq, parse_run_id, require_internal_token,
};
