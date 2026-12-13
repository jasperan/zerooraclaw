//! Oracle schema initialization and migration.
//!
//! Creates the 8 `ZERO_*` tables, regular indexes, and vector indexes
//! required by ZeroOraClaw.  All DDL is idempotent — existing objects
//! are silently skipped via ORA-00955 / ORA-01408 error handling.

use crate::olog;
use oracle::Connection;

// ── ORA error codes we intentionally ignore ─────────────────────
/// ORA-00955: name is already used by an existing object
const ORA_NAME_ALREADY_USED: i32 = 955;
/// ORA-01408: such column list already indexed
const ORA_COLUMN_ALREADY_INDEXED: i32 = 1408;
/// ORA-01430: column being added already exists in table
const ORA_COLUMN_ALREADY_EXISTS: i32 = 1430;

/// Current `ZERO_META.schema_version`.
pub const SCHEMA_VERSION: i64 = 2;

// ── Table DDL ───────────────────────────────────────────────────

const CREATE_ZERO_META: &str = "
CREATE TABLE ZERO_META (
    agent_id        VARCHAR2(128)   NOT NULL,
    schema_version  NUMBER(10)      DEFAULT 1 NOT NULL,
    created_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT pk_zero_meta PRIMARY KEY (agent_id)
)";

const CREATE_ZERO_MEMORIES: &str = "
CREATE TABLE ZERO_MEMORIES (
    memory_id       VARCHAR2(64)    NOT NULL,
    agent_id        VARCHAR2(128)   NOT NULL,
    key             VARCHAR2(512)   NOT NULL,
    content         CLOB            NOT NULL,
    category        VARCHAR2(64)    DEFAULT 'core' NOT NULL,
    session_id      VARCHAR2(128),
    embedding       VECTOR(384, FLOAT32),
    importance      NUMBER(5,2)     DEFAULT 0.5,
    access_count    NUMBER(10)      DEFAULT 0,
    namespace       VARCHAR2(128)   DEFAULT 'default' NOT NULL,
    superseded_by   VARCHAR2(64),
    created_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT pk_zero_memories PRIMARY KEY (memory_id)
)";

const CREATE_ZERO_DAILY_NOTES: &str = "
CREATE TABLE ZERO_DAILY_NOTES (
    note_id         VARCHAR2(64)    NOT NULL,
    agent_id        VARCHAR2(128)   NOT NULL,
    note_date       DATE            DEFAULT TRUNC(SYSDATE) NOT NULL,
    title           VARCHAR2(512),
    content         CLOB            NOT NULL,
    embedding       VECTOR(384, FLOAT32),
    created_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT pk_zero_daily_notes PRIMARY KEY (note_id)
)";

const CREATE_ZERO_SESSIONS: &str = "
CREATE TABLE ZERO_SESSIONS (
    session_key     VARCHAR2(256)   NOT NULL,
    agent_id        VARCHAR2(128)   NOT NULL,
    messages        CLOB,
    started_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT pk_zero_sessions PRIMARY KEY (session_key, agent_id)
)";

const CREATE_ZERO_TRANSCRIPTS: &str = "
CREATE TABLE ZERO_TRANSCRIPTS (
    transcript_id   NUMBER          GENERATED ALWAYS AS IDENTITY,
    agent_id        VARCHAR2(128)   NOT NULL,
    role            VARCHAR2(32)    NOT NULL,
    content         CLOB            NOT NULL,
    session_id      VARCHAR2(128),
    created_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT pk_zero_transcripts PRIMARY KEY (transcript_id)
)";

const CREATE_ZERO_STATE: &str = "
CREATE TABLE ZERO_STATE (
    state_key       VARCHAR2(256)   NOT NULL,
    agent_id        VARCHAR2(128)   NOT NULL,
    value           CLOB,
    updated_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT pk_zero_state PRIMARY KEY (state_key, agent_id)
)";

const CREATE_ZERO_CONFIG: &str = "
CREATE TABLE ZERO_CONFIG (
    config_key      VARCHAR2(256)   NOT NULL,
    agent_id        VARCHAR2(128)   NOT NULL,
    config_value    CLOB,
    updated_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT pk_zero_config PRIMARY KEY (config_key, agent_id)
)";

const CREATE_ZERO_PROMPTS: &str = "
CREATE TABLE ZERO_PROMPTS (
    prompt_name     VARCHAR2(256)   NOT NULL,
    agent_id        VARCHAR2(128)   NOT NULL,
    content         CLOB            NOT NULL,
    version         NUMBER(10)      DEFAULT 1 NOT NULL,
    updated_at      TIMESTAMP       DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT pk_zero_prompts PRIMARY KEY (prompt_name, agent_id)
)";

// ── Regular index DDL ───────────────────────────────────────────

const INDEXES: &[&str] = &[
    "CREATE INDEX idx_zero_memories_agent ON ZERO_MEMORIES(agent_id)",
    "CREATE INDEX idx_zero_memories_key ON ZERO_MEMORIES(key)",
    "CREATE INDEX idx_zero_memories_category ON ZERO_MEMORIES(category)",
    "CREATE INDEX idx_zero_memories_session ON ZERO_MEMORIES(session_id)",
    "CREATE INDEX idx_zero_daily_notes_agent ON ZERO_DAILY_NOTES(agent_id)",
    "CREATE INDEX idx_zero_sessions_agent ON ZERO_SESSIONS(agent_id)",
    "CREATE INDEX idx_zero_transcripts_agent ON ZERO_TRANSCRIPTS(agent_id)",
    "CREATE INDEX idx_zero_transcripts_session ON ZERO_TRANSCRIPTS(session_id)",
    "CREATE INDEX idx_zero_state_agent ON ZERO_STATE(agent_id)",
    "CREATE INDEX idx_zero_config_agent ON ZERO_CONFIG(agent_id)",
    "CREATE INDEX idx_zero_prompts_agent ON ZERO_PROMPTS(agent_id)",
];

/// Columns added after schema v1; applied with `ALTER TABLE ... ADD` so
/// databases created by older zerooraclaw builds upgrade in place.
const COLUMN_UPGRADES: &[&str] = &[
    "ALTER TABLE ZERO_MEMORIES ADD (namespace VARCHAR2(128) DEFAULT 'default' NOT NULL)",
    "ALTER TABLE ZERO_MEMORIES ADD (superseded_by VARCHAR2(64))",
];

/// Indexes that depend on upgraded columns or that may fail on legacy data.
const UPGRADE_INDEXES: &[&str] = &[
    "CREATE INDEX idx_zero_memories_namespace ON ZERO_MEMORIES(namespace)",
    "CREATE INDEX idx_zero_memories_created ON ZERO_MEMORIES(created_at)",
];

/// One row per `(agent_id, key)`: the composite uniqueness upstream's SQL
/// backends enforce. Best effort, because a legacy database could hold
/// duplicates (ORA-01452) that an operator has to resolve first.
const UNIQUE_AGENT_KEY_INDEX: &str =
    "CREATE UNIQUE INDEX uq_zero_memories_agent_key ON ZERO_MEMORIES(agent_id, key)";

// ── Vector index DDL ────────────────────────────────────────────

const VECTOR_INDEXES: &[&str] = &[
    "CREATE VECTOR INDEX vidx_zero_memories_emb ON ZERO_MEMORIES(embedding)
     ORGANIZATION NEIGHBOR PARTITIONS
     DISTANCE COSINE
     WITH TARGET ACCURACY 95",
    "CREATE VECTOR INDEX vidx_zero_daily_notes_emb ON ZERO_DAILY_NOTES(embedding)
     ORGANIZATION NEIGHBOR PARTITIONS
     DISTANCE COSINE
     WITH TARGET ACCURACY 95",
];

// ── Helpers ─────────────────────────────────────────────────────

/// Execute DDL, silently ignoring "already exists" errors.
fn exec_ddl_idempotent(conn: &Connection, sql: &str, ignore_codes: &[i32]) -> anyhow::Result<()> {
    match conn.execute(sql, &[]) {
        Ok(_) => Ok(()),
        Err(ref e) => {
            if let Some(db_err) = e.db_error() {
                if ignore_codes.contains(&db_err.code()) {
                    olog!(
                        DEBUG,
                        serde_json::json!({"ora_code": db_err.code()}),
                        "Oracle DDL skipped: object already exists"
                    );
                    Ok(())
                } else {
                    Err(anyhow::Error::msg(format!("DDL failed: {e}\nSQL: {sql}")))
                }
            } else {
                Err(anyhow::Error::msg(format!("DDL failed: {e}\nSQL: {sql}")))
            }
        }
    }
}

/// Seed a ZERO_META row for this agent (MERGE = upsert).
fn seed_meta(conn: &Connection, agent_id: &str) -> anyhow::Result<()> {
    let sql = "
        MERGE INTO ZERO_META m
        USING (SELECT :1 AS agent_id FROM DUAL) src
        ON (m.agent_id = src.agent_id)
        WHEN NOT MATCHED THEN
            INSERT (agent_id, schema_version, created_at, updated_at)
            VALUES (src.agent_id, :2, SYS_EXTRACT_UTC(SYSTIMESTAMP), SYS_EXTRACT_UTC(SYSTIMESTAMP))
        WHEN MATCHED THEN
            UPDATE SET m.schema_version = :3, m.updated_at = SYS_EXTRACT_UTC(SYSTIMESTAMP)
    ";
    conn.execute(sql, &[&agent_id, &SCHEMA_VERSION, &SCHEMA_VERSION])?;
    Ok(())
}

// ── Public API ──────────────────────────────────────────────────

/// Initialise the full ZeroOraClaw schema idempotently.
///
/// The caller must hold the `Mutex<Connection>` lock and pass the
/// inner `&Connection`.  This function commits on success.
pub fn init_schema(conn: &Connection, agent_id: &str) -> anyhow::Result<()> {
    olog!(
        INFO,
        serde_json::json!({"agent_id": agent_id}),
        "Initialising Oracle schema"
    );

    // 1. Create tables (ignore ORA-00955 "name already used")
    let table_stmts = [
        ("ZERO_META", CREATE_ZERO_META),
        ("ZERO_MEMORIES", CREATE_ZERO_MEMORIES),
        ("ZERO_DAILY_NOTES", CREATE_ZERO_DAILY_NOTES),
        ("ZERO_SESSIONS", CREATE_ZERO_SESSIONS),
        ("ZERO_TRANSCRIPTS", CREATE_ZERO_TRANSCRIPTS),
        ("ZERO_STATE", CREATE_ZERO_STATE),
        ("ZERO_CONFIG", CREATE_ZERO_CONFIG),
        ("ZERO_PROMPTS", CREATE_ZERO_PROMPTS),
    ];

    for (name, ddl) in &table_stmts {
        olog!(
            DEBUG,
            serde_json::json!({"table": name}),
            "Ensuring Oracle table"
        );
        exec_ddl_idempotent(conn, ddl, &[ORA_NAME_ALREADY_USED])?;
    }

    // 1b. Upgrade tables created by older builds in place.
    for ddl in COLUMN_UPGRADES {
        exec_ddl_idempotent(conn, ddl, &[ORA_COLUMN_ALREADY_EXISTS])?;
    }

    // 2. Create regular indexes (ignore ORA-00955 / ORA-01408)
    for idx_ddl in INDEXES {
        exec_ddl_idempotent(
            conn,
            idx_ddl,
            &[ORA_NAME_ALREADY_USED, ORA_COLUMN_ALREADY_INDEXED],
        )?;
    }

    for idx_ddl in UPGRADE_INDEXES {
        exec_ddl_idempotent(
            conn,
            idx_ddl,
            &[ORA_NAME_ALREADY_USED, ORA_COLUMN_ALREADY_INDEXED],
        )?;
    }
    if let Err(e) = exec_ddl_idempotent(
        conn,
        UNIQUE_AGENT_KEY_INDEX,
        &[ORA_NAME_ALREADY_USED, ORA_COLUMN_ALREADY_INDEXED],
    ) {
        olog!(
            WARN,
            serde_json::json!({"error": e.to_string()}),
            "Could not create the (agent_id, key) unique index on ZERO_MEMORIES; \
             resolve duplicate keys and rerun `zerooraclaw setup-oracle`"
        );
    }

    // 3. Create vector indexes (ignore ORA-00955 / ORA-01408)
    for vidx_ddl in VECTOR_INDEXES {
        exec_ddl_idempotent(
            conn,
            vidx_ddl,
            &[ORA_NAME_ALREADY_USED, ORA_COLUMN_ALREADY_INDEXED],
        )?;
    }

    // 4. Seed meta row for this agent
    seed_meta(conn, agent_id)?;

    // 5. Commit the transaction
    conn.commit()?;
    olog!(
        INFO,
        serde_json::json!({"agent_id": agent_id}),
        "Oracle schema ready"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_ddl_contains_primary_keys() {
        assert!(CREATE_ZERO_META.contains("pk_zero_meta"));
        assert!(CREATE_ZERO_MEMORIES.contains("pk_zero_memories"));
        assert!(CREATE_ZERO_DAILY_NOTES.contains("pk_zero_daily_notes"));
        assert!(CREATE_ZERO_SESSIONS.contains("pk_zero_sessions"));
        assert!(CREATE_ZERO_TRANSCRIPTS.contains("pk_zero_transcripts"));
        assert!(CREATE_ZERO_STATE.contains("pk_zero_state"));
        assert!(CREATE_ZERO_CONFIG.contains("pk_zero_config"));
        assert!(CREATE_ZERO_PROMPTS.contains("pk_zero_prompts"));
    }

    #[test]
    fn memories_ddl_carries_upstream_memory_plane_columns() {
        assert!(CREATE_ZERO_MEMORIES.contains("namespace"));
        assert!(CREATE_ZERO_MEMORIES.contains("superseded_by"));
        for upgrade in COLUMN_UPGRADES {
            assert!(upgrade.starts_with("ALTER TABLE ZERO_MEMORIES ADD"));
        }
        assert!(UNIQUE_AGENT_KEY_INDEX.contains("(agent_id, key)"));
    }

    #[test]
    fn table_ddl_contains_vector_columns() {
        assert!(CREATE_ZERO_MEMORIES.contains("VECTOR(384, FLOAT32)"));
        assert!(CREATE_ZERO_DAILY_NOTES.contains("VECTOR(384, FLOAT32)"));
    }

    #[test]
    fn index_count_is_correct() {
        // 4 on MEMORIES + 1 on DAILY_NOTES + 1 SESSIONS + 2 TRANSCRIPTS
        // + 1 STATE + 1 CONFIG + 1 PROMPTS = 11
        assert_eq!(INDEXES.len(), 11);
    }

    #[test]
    fn vector_index_count_is_correct() {
        assert_eq!(VECTOR_INDEXES.len(), 2);
    }

    #[test]
    fn vector_indexes_use_cosine_distance() {
        for vidx in VECTOR_INDEXES {
            assert!(
                vidx.contains("COSINE"),
                "Vector index missing COSINE: {vidx}"
            );
            assert!(
                vidx.contains("TARGET ACCURACY 95"),
                "Vector index missing TARGET ACCURACY: {vidx}"
            );
        }
    }
}
