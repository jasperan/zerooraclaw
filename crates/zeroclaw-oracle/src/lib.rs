//! Oracle AI Database layer for zerooraclaw.
//!
//! Oracle replaces the default storage/memory layer: memories live in
//! `ZERO_MEMORIES` with vectors computed in-database by an ONNX model
//! (`VECTOR_EMBEDDING`) and ranked with AI Vector Search (`VECTOR_DISTANCE`).
//! Sessions, transcripts, agent state, configuration snapshots and system
//! prompts have their own `ZERO_*` tables.
//!
//! The `oracle` driver is synchronous; async callers go through
//! [`run_blocking`], which runs the statement on tokio's blocking pool.

pub mod config_store;
pub mod connection;
pub mod embedding;
pub mod memory;
pub mod prompt;
pub mod schema;
pub mod session;
pub mod state;
pub mod vector;

pub use connection::{OracleConnectionManager, resolve_oracle_config};
pub use embedding::OracleEmbedding;
pub use memory::OracleMemory;
pub use prompt::OraclePromptStore;
pub use zeroclaw_config::schema::OracleStorageConfig;

use oracle::Connection;
use std::sync::{Mutex, MutexGuard};

/// Shared handle to one Oracle session.
pub type SharedConnection = std::sync::Arc<Mutex<Connection>>;

/// Emit a structured log event from the Oracle layer.
macro_rules! olog {
    ($level:ident, $msg:expr) => {
        ::zeroclaw_log::record!(
            $level,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            $msg
        )
    };
    ($level:ident, $attrs:expr, $msg:expr) => {
        ::zeroclaw_log::record!(
            $level,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs($attrs),
            $msg
        )
    };
}
pub(crate) use olog;

/// Lock a shared Oracle `Connection`, converting a poisoned mutex into an error.
pub(crate) fn lock_conn(conn: &Mutex<Connection>) -> anyhow::Result<MutexGuard<'_, Connection>> {
    conn.lock().map_err(|e| {
        olog!(
            ERROR,
            serde_json::json!({"error": e.to_string()}),
            "Oracle connection mutex poisoned"
        );
        anyhow::Error::msg("Oracle connection mutex poisoned")
    })
}

/// Run a blocking Oracle operation on tokio's blocking pool.
pub async fn run_blocking<F, T>(f: F) -> anyhow::Result<T>
where
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| anyhow::Error::msg(format!("Oracle worker task failed: {e}")))?
}
