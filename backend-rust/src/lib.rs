//! Veriqorn Rust backend: the public API server, `veriqorn-server`.
//!
//! [`server`] holds the HTTP side. The flat modules below own SQL and pure
//! computations that it calls into.

mod accounts;
mod ai_results;
mod api_keys;
mod chat;
mod coverage_reads;
mod failure_synthesis;
// The catalog format. The server has its own reader; its tests check what it
// writes against this.
#[cfg(test)]
mod index_catalog;
mod index_path_hints;
mod index_tokens;
mod member_reads;
mod member_writes;
mod notifications;
mod postgres_transport;
mod project_reads;
mod project_writes;
mod result_writes;
mod retrieval_path_hints;
mod retrieval_symbol_hints;
mod run_reads;
mod run_results;
mod run_writes;
mod session_jwt;
mod session_users;
mod settings_reads;
mod test_case_ids;

pub mod server;
