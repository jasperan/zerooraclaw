//! `zerooraclaw setup-oracle` and `zerooraclaw oracle-inspect`.
//!
//! Operator commands for the Oracle AI Database layer: create/upgrade the
//! `ZERO_*` schema, verify the in-database ONNX embedding model, seed system
//! prompts from the workspace, and inspect what the agent has stored.

use anyhow::Result;

use crate::ta;
use zeroclaw_config::schema::{ActiveStorage, Config, OracleStorageConfig};
use zeroclaw_memory::Memory as _;
use zeroclaw_oracle::{OracleConnectionManager, OracleEmbedding, OracleMemory, OraclePromptStore};

/// `ZERO_*` tables shown by `oracle-inspect`, as (label, table).
const TABLES: &[(&str, &str)] = &[
    ("Memories", "ZERO_MEMORIES"),
    ("Sessions", "ZERO_SESSIONS"),
    ("Transcripts", "ZERO_TRANSCRIPTS"),
    ("State", "ZERO_STATE"),
    ("Daily Notes", "ZERO_DAILY_NOTES"),
    ("Prompts", "ZERO_PROMPTS"),
    ("Config", "ZERO_CONFIG"),
    ("Meta", "ZERO_META"),
];

/// The Oracle storage entry the CLI targets: the active memory backend when
/// it is Oracle, else `[storage.oracle.<alias>]` / `[storage.oracle.default]`,
/// else the built-in local connection.
fn oracle_storage(config: &Config, alias: Option<&str>) -> Result<OracleStorageConfig> {
    if let Some(alias) = alias {
        return config.storage.oracle.get(alias).cloned().ok_or_else(|| {
            anyhow::Error::msg(format!("[storage.oracle.{alias}] is not configured"))
        });
    }
    if let ActiveStorage::Oracle(active) = config.resolve_active_storage() {
        return Ok(active.clone());
    }
    Ok(config
        .storage
        .oracle
        .get("default")
        .cloned()
        .unwrap_or_default())
}

async fn connect(storage: OracleStorageConfig) -> Result<OracleConnectionManager> {
    zeroclaw_oracle::run_blocking(move || OracleConnectionManager::connect(&storage)).await
}

fn describe_target(cfg: &OracleStorageConfig) -> String {
    if cfg.mode.eq_ignore_ascii_case("adb") {
        let dsn: String = cfg
            .dsn
            .as_deref()
            .unwrap_or("(no DSN)")
            .chars()
            .take(60)
            .collect();
        format!("ADB ({dsn}...)")
    } else {
        format!("{}:{}/{}", cfg.host, cfg.port, cfg.service)
    }
}

pub async fn handle_setup_oracle(config: &Config, alias: Option<&str>) -> Result<()> {
    let storage = oracle_storage(config, alias)?;
    println!();
    println!(
        "{}",
        ta("cli-oracle-setup-title", &[], "  ZeroOraClaw Oracle Setup")
    );
    println!("  ========================");
    println!();
    println!(
        "{}",
        ta(
            "cli-oracle-connecting",
            &[("mode", &storage.mode)],
            "  Connecting to Oracle ({$mode} mode)..."
        )
    );
    let mgr = connect(storage).await?;
    println!("{}", ta("cli-oracle-connected", &[], "  Connected."));

    println!(
        "{}",
        ta("cli-oracle-init-schema", &[], "  Initializing schema...")
    );
    let conn = mgr.conn();
    let agent_id = mgr.agent_id().to_string();
    zeroclaw_oracle::run_blocking({
        let conn = conn.clone();
        let agent_id = agent_id.clone();
        move || {
            let guard = conn
                .lock()
                .map_err(|_| anyhow::Error::msg("Oracle connection mutex poisoned"))?;
            zeroclaw_oracle::schema::init_schema(&guard, &agent_id)
        }
    })
    .await?;
    println!(
        "{}",
        ta(
            "cli-oracle-schema-ready",
            &[
                ("tables", &TABLES.len().to_string()),
                (
                    "version",
                    &zeroclaw_oracle::schema::SCHEMA_VERSION.to_string()
                ),
            ],
            "  Schema ready ({$tables} ZERO_* tables + indexes, schema v{$version})."
        )
    );

    let model = mgr.onnx_model().to_string();
    println!(
        "{}",
        ta(
            "cli-oracle-onnx-checking",
            &[("model", &model)],
            "  Checking ONNX embedding model '{$model}'..."
        )
    );
    let embedding = OracleEmbedding::new(conn.clone(), mgr.onnx_model());
    match embedding.check_onnx_model().await {
        Ok(true) => println!(
            "{}",
            ta(
                "cli-oracle-onnx-ready",
                &[],
                "  ONNX model loaded and ready."
            )
        ),
        Ok(false) => {
            println!(
                "{}",
                ta(
                    "cli-oracle-onnx-missing",
                    &[("model", &model)],
                    "  WARNING: ONNX model '{$model}' not found in USER_MINING_MODELS."
                )
            );
            println!(
                "{}",
                ta(
                    "cli-oracle-onnx-load-hint",
                    &[],
                    "  Load it with: EXEC DBMS_VECTOR.LOAD_ONNX_MODEL(...)"
                )
            );
            println!(
                "{}",
                ta(
                    "cli-oracle-onnx-keyword-fallback",
                    &[],
                    "  Memories are still stored; recall uses keyword search until it is loaded."
                )
            );
        }
        Err(e) => println!(
            "{}",
            ta(
                "cli-oracle-onnx-check-failed",
                &[("error", &e.to_string())],
                "  WARNING: Could not verify ONNX model: {$error}"
            )
        ),
    }

    let workspace_dir = config.agent_workspace_dir(&agent_id);
    println!(
        "{}",
        ta(
            "cli-oracle-seeding",
            &[("path", &workspace_dir.display().to_string())],
            "  Seeding prompts from workspace ({$path})..."
        )
    );
    let prompt_count = zeroclaw_oracle::run_blocking({
        let conn = conn.clone();
        let agent_id = agent_id.clone();
        move || OraclePromptStore::new(conn, &agent_id).seed_from_workspace(&workspace_dir)
    })
    .await?;
    println!(
        "{}",
        ta(
            "cli-oracle-seeded",
            &[("count", &prompt_count.to_string())],
            "  Seeded {$count} prompt(s) from workspace."
        )
    );

    println!();
    println!("{}", ta("cli-oracle-setup-done", &[], "  Setup complete!"));
    println!(
        "{}",
        ta(
            "cli-oracle-agent-id",
            &[("agent", &agent_id)],
            "  Agent ID:  {$agent}"
        )
    );
    println!(
        "{}",
        ta(
            "cli-oracle-database",
            &[("target", &describe_target(mgr.config()))],
            "  Database:  {$target}"
        )
    );
    println!();
    Ok(())
}

pub async fn handle_oracle_inspect(
    config: &Config,
    alias: Option<&str>,
    table: &str,
    search: Option<&str>,
) -> Result<()> {
    let mgr = connect(oracle_storage(config, alias)?).await?;
    let conn = mgr.conn();
    let agent_id = mgr.agent_id().to_string();

    let counts = zeroclaw_oracle::run_blocking({
        let conn = conn.clone();
        move || -> Result<Vec<(&'static str, Option<i64>)>> {
            let guard = conn
                .lock()
                .map_err(|_| anyhow::Error::msg("Oracle connection mutex poisoned"))?;
            Ok(TABLES
                .iter()
                .map(|(label, table)| {
                    let sql = format!("SELECT COUNT(*) FROM {table}");
                    (*label, guard.query_row_as::<i64>(&sql, &[]).ok())
                })
                .collect())
        }
    })
    .await?;

    println!();
    println!("  =======================================");
    println!(
        "{}",
        ta(
            "cli-oracle-inspect-title",
            &[],
            "    ZeroOraClaw Oracle Inspector"
        )
    );
    println!("  =======================================");
    println!();
    println!(
        "{}",
        ta(
            "cli-oracle-database",
            &[("target", &describe_target(mgr.config()))],
            "  Database:  {$target}"
        )
    );
    println!(
        "{}",
        ta(
            "cli-oracle-default-agent",
            &[("agent", &agent_id)],
            "  Default agent: {$agent}"
        )
    );
    println!();
    println!(
        "  {:<20} {:>6}",
        ta("cli-oracle-col-table", &[], "Table"),
        ta("cli-oracle-col-rows", &[], "Rows")
    );
    println!("  {}", "-".repeat(27));
    for (label, count) in &counts {
        match count {
            Some(n) => println!("  {label:<20} {n:>6}"),
            None => println!("  {label:<20} {:>6}", "N/A"),
        }
    }
    println!();

    if table.eq_ignore_ascii_case("memories") {
        let memory = OracleMemory::new(conn.clone(), &agent_id, mgr.onnx_model());
        let entries = match search {
            Some(query) => memory.recall(query, 10, None, None, None).await?,
            None => memory.recall("", 10, None, None, None).await?,
        };
        let heading = match (search, entries.is_empty()) {
            (Some(query), true) => ta(
                "cli-oracle-no-matches",
                &[("query", query)],
                "  No matching memories for '{$query}'.",
            ),
            (None, true) => ta("cli-oracle-no-memories", &[], "  No memories stored yet."),
            (Some(query), false) => ta(
                "cli-oracle-top-matches",
                &[("query", query)],
                "  Top memory matches for '{$query}':",
            ),
            (None, false) => ta("cli-oracle-recent", &[], "  Most recent memories:"),
        };
        println!("{heading}");
        for (idx, entry) in entries.iter().enumerate() {
            let score = entry
                .score
                .map(|s| format!(" ({s:.2})"))
                .unwrap_or_default();
            println!(
                "  {}. [{}] {}{score} {}",
                idx + 1,
                entry.agent_alias.as_deref().unwrap_or("-"),
                entry.key,
                entry.content
            );
        }
        println!();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_targets_the_active_oracle_alias() {
        let mut config = Config::default();
        config.storage.oracle.insert(
            "work".into(),
            OracleStorageConfig {
                host: "db.work".into(),
                ..OracleStorageConfig::default()
            },
        );
        config.memory.backend = "oracle.work".into();
        assert_eq!(oracle_storage(&config, None).unwrap().host, "db.work");
        assert!(oracle_storage(&config, Some("missing")).is_err());
    }

    #[test]
    fn cli_falls_back_to_the_builtin_local_connection() {
        let mut config = Config::default();
        config.memory.backend = "sqlite".into();
        let cfg = oracle_storage(&config, None).unwrap();
        assert_eq!(describe_target(&cfg), "localhost:1521/FREEPDB1");
    }
}
