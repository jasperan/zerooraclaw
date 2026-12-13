//! Oracle AI Database implementation of the `Memory` trait.
//!
//! Embeddings are computed **in-database** with
//! `VECTOR_EMBEDDING(<model> USING :text AS DATA)` and ranked with
//! `VECTOR_DISTANCE(..., COSINE)`, so no embedding request ever leaves the
//! database. Recall is hybrid: vector similarity first, topped up with a
//! keyword match when the vector pass is unavailable or returns too little.
//!
//! Agent attribution: `ZERO_MEMORIES.agent_id` holds the agent alias (the
//! `[agents.<alias>]` key). Like the Markdown and Qdrant backends, Oracle uses
//! the alias itself as the agent identifier, so `ensure_agent_uuid` is the
//! identity and an alias rename re-points the rows in one `UPDATE`.

use crate::vector::similarity_from_distance;
use crate::{SharedConnection, lock_conn, olog, run_blocking};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use oracle::sql_type::ToSql;
use oracle::{Connection, Row};
use std::fmt::Write as _;
use uuid::Uuid;
use zeroclaw_api::memory_traits::{
    ExportFilter, Memory, MemoryCategory, MemoryEntry, MemoryStats, normalize_recent_recall_query,
};

/// Minimum cosine similarity for a vector hit to count.
const MIN_SIMILARITY: f64 = 0.3;
/// Score given to keyword-only hits so they rank below good vector hits.
const KEYWORD_SCORE_CEILING: f64 = 0.5;
/// Cap on keyword terms considered by the keyword pass.
const MAX_KEYWORD_TERMS: usize = 8;

const SELECT_COLUMNS: &str = "memory_id, key, content, category, created_at, session_id, \
                              agent_id, namespace, importance, superseded_by";

/// Oracle-backed memory store with in-database embeddings.
pub struct OracleMemory {
    alias: String,
    conn: SharedConnection,
    /// Alias attributed to rows written without an explicit agent.
    default_agent: String,
    /// ONNX model name for `VECTOR_EMBEDDING()` (validated identifier).
    model_name: String,
}

impl OracleMemory {
    /// * `conn` — shared session from [`crate::OracleConnectionManager::conn`]
    /// * `default_agent` — alias for rows stored without an explicit agent
    /// * `model_name` — ONNX model for in-database `VECTOR_EMBEDDING()`
    pub fn new(conn: SharedConnection, default_agent: &str, model_name: &str) -> Self {
        Self::with_alias("oracle", conn, default_agent, model_name)
    }

    /// Same as [`Self::new`] with the storage alias used for log attribution.
    pub fn with_alias(
        alias: &str,
        conn: SharedConnection,
        default_agent: &str,
        model_name: &str,
    ) -> Self {
        Self {
            alias: alias.to_string(),
            conn,
            default_agent: default_agent.to_string(),
            model_name: model_name.to_string(),
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────

fn parse_category(s: &str) -> MemoryCategory {
    match s.to_ascii_lowercase().as_str() {
        "core" => MemoryCategory::Core,
        "daily" => MemoryCategory::Daily,
        "conversation" => MemoryCategory::Conversation,
        _ => MemoryCategory::Custom(s.to_string()),
    }
}

/// Parse an RFC 3339 / ISO 8601 recall bound into a UTC timestamp.
fn parse_time_bound(value: &str) -> anyhow::Result<NaiveDateTime> {
    let v = value.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(v) {
        return Ok(dt.naive_utc());
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(v, fmt) {
            return Ok(dt);
        }
    }
    if let Some(dt) = NaiveDate::parse_from_str(v, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
    {
        return Ok(dt);
    }
    anyhow::bail!("invalid time bound {value:?}: expected RFC 3339 (e.g. 2025-03-01T00:00:00Z)")
}

/// SQL clause accumulator with positional `:N` binds.
#[derive(Default)]
struct Query {
    sql: String,
    params: Vec<Box<dyn ToSql>>,
}

impl Query {
    fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: Vec::new(),
        }
    }

    /// Bind a value and return its placeholder.
    fn bind(&mut self, value: impl ToSql + 'static) -> String {
        self.params.push(Box::new(value));
        format!(":{}", self.params.len())
    }

    fn push(&mut self, fragment: &str) {
        self.sql.push_str(fragment);
    }

    fn param_refs(&self) -> Vec<&dyn ToSql> {
        self.params.iter().map(AsRef::as_ref).collect()
    }
}

/// Filters shared by recall/list/export.
#[derive(Clone, Default)]
struct Filters {
    agents: Vec<String>,
    session_id: Option<String>,
    category: Option<String>,
    namespace: Option<String>,
    since: Option<NaiveDateTime>,
    until: Option<NaiveDateTime>,
    include_superseded: bool,
}

impl Filters {
    fn apply(&self, q: &mut Query) {
        if !self.include_superseded {
            q.push(" AND superseded_by IS NULL");
        }
        if !self.agents.is_empty() {
            let placeholders: Vec<String> = self.agents.iter().map(|a| q.bind(a.clone())).collect();
            let _ = write!(q.sql, " AND agent_id IN ({})", placeholders.join(", "));
        }
        if let Some(sid) = &self.session_id {
            let p = q.bind(sid.clone());
            let _ = write!(q.sql, " AND session_id = {p}");
        }
        if let Some(cat) = &self.category {
            let p = q.bind(cat.clone());
            let _ = write!(q.sql, " AND category = {p}");
        }
        if let Some(ns) = &self.namespace {
            let p = q.bind(ns.clone());
            let _ = write!(q.sql, " AND namespace = {p}");
        }
        if let Some(since) = self.since {
            let p = q.bind(since);
            let _ = write!(q.sql, " AND created_at >= {p}");
        }
        if let Some(until) = self.until {
            let p = q.bind(until);
            let _ = write!(q.sql, " AND created_at <= {p}");
        }
    }
}

fn row_to_entry(row: &Row) -> anyhow::Result<MemoryEntry> {
    let created: NaiveDateTime = row.get("CREATED_AT")?;
    let agent_id: Option<String> = row.get("AGENT_ID")?;
    let cat: String = row.get("CATEGORY")?;
    Ok(MemoryEntry {
        id: row.get("MEMORY_ID")?,
        key: row.get("KEY")?,
        content: row.get("CONTENT")?,
        category: parse_category(&cat),
        timestamp: DateTime::<Utc>::from_naive_utc_and_offset(created, Utc).to_rfc3339(),
        session_id: row.get("SESSION_ID")?,
        score: None,
        namespace: row
            .get::<_, Option<String>>("NAMESPACE")?
            .unwrap_or_else(|| "default".into()),
        importance: row.get("IMPORTANCE")?,
        superseded_by: row.get("SUPERSEDED_BY")?,
        kind: None,
        pinned: false,
        tenant_id: None,
        principal_id: None,
        agent_alias: agent_id.clone(),
        agent_id,
    })
}

fn fetch_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn query_entries(conn: &Connection, q: &Query) -> anyhow::Result<Vec<MemoryEntry>> {
    let rows = conn.query(&q.sql, q.param_refs().as_slice())?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row_to_entry(&row?)?);
    }
    Ok(out)
}

/// Escape LIKE wildcards in user input (used with `ESCAPE '\'`).
fn escape_like(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for c in term.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn keyword_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for t in query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(str::to_lowercase)
        .filter(|t| t.chars().count() >= 2)
    {
        if !terms.contains(&t) {
            terms.push(t);
        }
        if terms.len() == MAX_KEYWORD_TERMS {
            break;
        }
    }
    terms
}

/// Most recent rows matching the filters (empty / `*` queries).
fn recall_recent(conn: &Connection, f: &Filters, limit: usize) -> anyhow::Result<Vec<MemoryEntry>> {
    let mut q = Query::new(format!(
        "SELECT {SELECT_COLUMNS} FROM ZERO_MEMORIES WHERE 1 = 1"
    ));
    f.apply(&mut q);
    let p = q.bind(fetch_limit(limit));
    let _ = write!(
        q.sql,
        " ORDER BY created_at DESC, updated_at DESC FETCH FIRST {p} ROWS ONLY"
    );
    query_entries(conn, &q)
}

/// AI Vector Search pass: rank by cosine distance to the in-database query embedding.
fn recall_vector(
    conn: &Connection,
    model: &str,
    query: &str,
    f: &Filters,
    limit: usize,
) -> anyhow::Result<Vec<MemoryEntry>> {
    let mut q = Query::default();
    let text = q.bind(query.to_string());
    q.sql = format!(
        "SELECT {SELECT_COLUMNS}, \
                VECTOR_DISTANCE(embedding, VECTOR_EMBEDDING({model} USING {text} AS DATA), COSINE) AS dist \
         FROM ZERO_MEMORIES WHERE embedding IS NOT NULL"
    );
    f.apply(&mut q);
    let p = q.bind(fetch_limit(limit));
    let _ = write!(q.sql, " ORDER BY dist ASC FETCH FIRST {p} ROWS ONLY");

    let rows = conn.query(&q.sql, q.param_refs().as_slice())?;
    let mut out = Vec::new();
    for row in rows {
        let row = row?;
        let dist: f64 = row.get("DIST")?;
        let similarity = similarity_from_distance(dist);
        if similarity < MIN_SIMILARITY {
            continue;
        }
        let mut entry = row_to_entry(&row)?;
        entry.score = Some(similarity);
        out.push(entry);
    }
    Ok(out)
}

/// Keyword pass: rows whose key or content contains any query term, scored
/// by the fraction of terms they contain.
fn recall_keyword(
    conn: &Connection,
    query: &str,
    f: &Filters,
    limit: usize,
) -> anyhow::Result<Vec<MemoryEntry>> {
    let terms = keyword_terms(query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    // Every occurrence gets its own bind: Oracle binds SQL placeholders by
    // position, so a placeholder must not be repeated.
    let mut q = Query::default();
    let mut score_parts = Vec::new();
    for term in &terms {
        let pattern = format!("%{}%", escape_like(term));
        let pk = q.bind(pattern.clone());
        let pc = q.bind(pattern);
        score_parts.push(format!(
            "CASE WHEN LOWER(key) LIKE {pk} ESCAPE '\\' OR LOWER(content) LIKE {pc} ESCAPE '\\' \
             THEN 1 ELSE 0 END"
        ));
    }
    let total = f64::from(u32::try_from(terms.len())?);
    q.sql = format!(
        "SELECT * FROM (SELECT {SELECT_COLUMNS}, updated_at, ({}) AS hits \
         FROM ZERO_MEMORIES WHERE 1 = 1",
        score_parts.join(" + ")
    );
    f.apply(&mut q);
    q.push(") WHERE hits > 0");
    let p = q.bind(fetch_limit(limit));
    let _ = write!(
        q.sql,
        " ORDER BY hits DESC, updated_at DESC FETCH FIRST {p} ROWS ONLY"
    );

    let rows = conn.query(&q.sql, q.param_refs().as_slice())?;
    let mut out = Vec::new();
    for row in rows {
        let row = row?;
        let hits: i64 = row.get("HITS")?;
        let mut entry = row_to_entry(&row)?;
        let ratio = f64::from(u32::try_from(hits)?) / total;
        entry.score = Some(KEYWORD_SCORE_CEILING * ratio);
        out.push(entry);
    }
    Ok(out)
}

/// Hybrid recall: vector first, keyword top-up, deduplicated by row id.
fn recall_hybrid(
    conn: &Connection,
    model: &str,
    query: &str,
    f: &Filters,
    limit: usize,
) -> anyhow::Result<Vec<MemoryEntry>> {
    let query = normalize_recent_recall_query(query).trim();
    if query.is_empty() {
        return recall_recent(conn, f, limit);
    }
    let mut entries = match recall_vector(conn, model, query, f, limit) {
        Ok(entries) => entries,
        Err(e) => {
            olog!(
                WARN,
                serde_json::json!({"error": e.to_string()}),
                "Oracle vector search failed; falling back to keyword recall"
            );
            Vec::new()
        }
    };
    if entries.len() < limit {
        for hit in recall_keyword(conn, query, f, limit)? {
            if entries.len() >= limit {
                break;
            }
            if !entries.iter().any(|e| e.id == hit.id) {
                entries.push(hit);
            }
        }
    }
    Ok(entries)
}

/// Upsert one row per `(agent_id, key)`, embedding the content in-database.
/// Falls back to a row without a vector when the ONNX model is unavailable,
/// so memory keeps working (keyword recall) until the model is loaded.
fn upsert(
    conn: &Connection,
    model: &str,
    agent: &str,
    key: &str,
    content: &str,
    category: &str,
    session_id: Option<&str>,
    namespace: &str,
    importance: Option<f64>,
) -> anyhow::Result<()> {
    let id = Uuid::new_v4().to_string();
    let build = |with_vector: bool| {
        let mut q = Query::default();
        let src_key = q.bind(key.to_string());
        let src_agent = q.bind(agent.to_string());
        let embed = |q: &mut Query| {
            if with_vector {
                let text = q.bind(content.to_string());
                format!("VECTOR_EMBEDDING({model} USING {text} AS DATA)")
            } else {
                "NULL".to_string()
            }
        };
        let u_content = q.bind(content.to_string());
        let u_cat = q.bind(category.to_string());
        let u_sid = q.bind(session_id.map(str::to_string));
        let u_ns = q.bind(namespace.to_string());
        let u_imp = q.bind(importance);
        let u_emb = embed(&mut q);
        let i_id = q.bind(id.clone());
        let i_agent = q.bind(agent.to_string());
        let i_key = q.bind(key.to_string());
        let i_content = q.bind(content.to_string());
        let i_cat = q.bind(category.to_string());
        let i_sid = q.bind(session_id.map(str::to_string));
        let i_ns = q.bind(namespace.to_string());
        let i_imp = q.bind(importance);
        let i_emb = embed(&mut q);
        q.sql = format!(
            "MERGE INTO ZERO_MEMORIES m
             USING (SELECT {src_key} AS key, {src_agent} AS agent_id FROM DUAL) src
             ON (m.key = src.key AND m.agent_id = src.agent_id)
             WHEN MATCHED THEN UPDATE SET
                 m.content = {u_content}, m.category = {u_cat}, m.session_id = {u_sid},
                 m.namespace = {u_ns}, m.importance = NVL({u_imp}, m.importance),
                 m.embedding = {u_emb}, m.superseded_by = NULL,
                 m.updated_at = SYS_EXTRACT_UTC(SYSTIMESTAMP)
             WHEN NOT MATCHED THEN INSERT
                 (memory_id, agent_id, key, content, category, session_id, namespace,
                  importance, embedding, created_at, updated_at)
             VALUES ({i_id}, {i_agent}, {i_key}, {i_content}, {i_cat}, {i_sid}, {i_ns},
                     NVL({i_imp}, 0.5), {i_emb},
                     SYS_EXTRACT_UTC(SYSTIMESTAMP), SYS_EXTRACT_UTC(SYSTIMESTAMP))"
        );
        q
    };
    let with_vector = build(true);
    if let Err(e) = conn.execute(&with_vector.sql, with_vector.param_refs().as_slice()) {
        olog!(
            WARN,
            serde_json::json!({"error": e.to_string(), "model": model}),
            "Oracle in-database embedding failed; storing memory without a vector"
        );
        conn.rollback()?;
        let plain = build(false);
        conn.execute(&plain.sql, plain.param_refs().as_slice())?;
    }
    conn.commit()?;
    Ok(())
}

fn delete_rows(conn: &Connection, sql: &str, params: &[&dyn ToSql]) -> anyhow::Result<usize> {
    let stmt = conn.execute(sql, params)?;
    let n = stmt.row_count()?;
    conn.commit()?;
    Ok(usize::try_from(n)?)
}

fn count_rows(conn: &Connection, sql: &str, params: &[&dyn ToSql]) -> anyhow::Result<usize> {
    let n: i64 = conn.query_row_as(sql, params)?;
    Ok(usize::try_from(n)?)
}

// ── Memory trait ────────────────────────────────────────────────

impl ::zeroclaw_api::attribution::Attributable for OracleMemory {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Memory(::zeroclaw_api::attribution::MemoryKind::Oracle)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Memory for OracleMemory {
    fn name(&self) -> &str {
        "oracle"
    }

    async fn store(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        self.store_with_agent(key, content, category, session_id, None, None, None)
            .await
    }

    async fn store_with_metadata(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: Option<&str>,
        importance: Option<f64>,
    ) -> anyhow::Result<()> {
        self.store_with_agent(
            key, content, category, session_id, namespace, importance, None,
        )
        .await
    }

    async fn store_with_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: Option<&str>,
        importance: Option<f64>,
        agent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let conn = self.conn.clone();
        let model = self.model_name.clone();
        let agent = agent_id.unwrap_or(&self.default_agent).to_string();
        let key = key.to_string();
        let content = content.to_string();
        let category = category.to_string();
        let session_id = session_id.map(str::to_string);
        let namespace = namespace.unwrap_or("default").to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            upsert(
                &guard,
                &model,
                &agent,
                &key,
                &content,
                &category,
                session_id.as_deref(),
                &namespace,
                importance,
            )
        })
        .await
    }

    async fn recall(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        self.recall_for_agents(&[], query, limit, session_id, since, until)
            .await
    }

    async fn recall_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let filters = Filters {
            agents: allowed_agent_ids.iter().map(|a| (*a).to_string()).collect(),
            session_id: session_id.map(str::to_string),
            since: since.map(parse_time_bound).transpose()?,
            until: until.map(parse_time_bound).transpose()?,
            ..Filters::default()
        };
        let conn = self.conn.clone();
        let model = self.model_name.clone();
        let query = query.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            recall_hybrid(&guard, &model, &query, &filters, limit)
        })
        .await
    }

    async fn recall_namespaced(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let filters = Filters {
            namespace: Some(namespace.to_string()),
            session_id: session_id.map(str::to_string),
            since: since.map(parse_time_bound).transpose()?,
            until: until.map(parse_time_bound).transpose()?,
            ..Filters::default()
        };
        let conn = self.conn.clone();
        let model = self.model_name.clone();
        let query = query.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            recall_hybrid(&guard, &model, &query, &filters, limit)
        })
        .await
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<MemoryEntry>> {
        let conn = self.conn.clone();
        let key = key.to_string();
        let default_agent = self.default_agent.clone();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            let sql = format!(
                "SELECT {SELECT_COLUMNS} FROM ZERO_MEMORIES WHERE key = :1 \
                 ORDER BY CASE WHEN agent_id = :2 THEN 0 ELSE 1 END, updated_at DESC \
                 FETCH FIRST 1 ROWS ONLY"
            );
            let entry = match guard.query_row(&sql, &[&key, &default_agent]) {
                Ok(row) => row_to_entry(&row)?,
                Err(e) if e.kind() == oracle::ErrorKind::NoDataFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            bump_access(&guard, &entry.id);
            Ok(Some(entry))
        })
        .await
    }

    async fn get_for_agent(
        &self,
        key: &str,
        agent_id: &str,
    ) -> anyhow::Result<Option<MemoryEntry>> {
        let conn = self.conn.clone();
        let key = key.to_string();
        let agent = agent_id.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            let sql = format!(
                "SELECT {SELECT_COLUMNS} FROM ZERO_MEMORIES WHERE key = :1 AND agent_id = :2"
            );
            let entry = match guard.query_row(&sql, &[&key, &agent]) {
                Ok(row) => row_to_entry(&row)?,
                Err(e) if e.kind() == oracle::ErrorKind::NoDataFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            bump_access(&guard, &entry.id);
            Ok(Some(entry))
        })
        .await
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let filters = Filters {
            category: category.map(ToString::to_string),
            session_id: session_id.map(str::to_string),
            ..Filters::default()
        };
        let conn = self.conn.clone();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            let mut q = Query::new(format!(
                "SELECT {SELECT_COLUMNS} FROM ZERO_MEMORIES WHERE 1 = 1"
            ));
            filters.apply(&mut q);
            q.push(" ORDER BY updated_at DESC");
            query_entries(&guard, &q)
        })
        .await
    }

    async fn export(&self, filter: &ExportFilter) -> anyhow::Result<Vec<MemoryEntry>> {
        let filters = Filters {
            category: filter.category.as_ref().map(ToString::to_string),
            session_id: filter.session_id.clone(),
            namespace: filter.namespace.clone(),
            since: filter.since.as_deref().map(parse_time_bound).transpose()?,
            until: filter.until.as_deref().map(parse_time_bound).transpose()?,
            include_superseded: true,
            ..Filters::default()
        };
        let conn = self.conn.clone();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            let mut q = Query::new(format!(
                "SELECT {SELECT_COLUMNS} FROM ZERO_MEMORIES WHERE 1 = 1"
            ));
            filters.apply(&mut q);
            q.push(" ORDER BY created_at ASC");
            query_entries(&guard, &q)
        })
        .await
    }

    async fn forget(&self, key: &str) -> anyhow::Result<bool> {
        let conn = self.conn.clone();
        let key = key.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            Ok(delete_rows(&guard, "DELETE FROM ZERO_MEMORIES WHERE key = :1", &[&key])? > 0)
        })
        .await
    }

    async fn forget_for_agent(&self, key: &str, agent_id: &str) -> anyhow::Result<bool> {
        let conn = self.conn.clone();
        let key = key.to_string();
        let agent = agent_id.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            Ok(delete_rows(
                &guard,
                "DELETE FROM ZERO_MEMORIES WHERE key = :1 AND agent_id = :2",
                &[&key, &agent],
            )? > 0)
        })
        .await
    }

    async fn purge_namespace(&self, namespace: &str) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let ns = namespace.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            delete_rows(
                &guard,
                "DELETE FROM ZERO_MEMORIES WHERE namespace = :1",
                &[&ns],
            )
        })
        .await
    }

    async fn purge_session(&self, session_id: &str) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let sid = session_id.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            delete_rows(
                &guard,
                "DELETE FROM ZERO_MEMORIES WHERE session_id = :1",
                &[&sid],
            )
        })
        .await
    }

    async fn purge_session_for_agent(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let sid = session_id.to_string();
        let agent = agent_id.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            delete_rows(
                &guard,
                "DELETE FROM ZERO_MEMORIES WHERE session_id = :1 AND agent_id = :2",
                &[&sid, &agent],
            )
        })
        .await
    }

    async fn purge_agent(&self, agent_alias: &str) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let agent = agent_alias.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            delete_rows(
                &guard,
                "DELETE FROM ZERO_MEMORIES WHERE agent_id = :1",
                &[&agent],
            )
        })
        .await
    }

    async fn export_agent(&self, agent_alias: &str) -> anyhow::Result<Vec<MemoryEntry>> {
        let conn = self.conn.clone();
        let agent = agent_alias.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            let mut q = Query::new(format!(
                "SELECT {SELECT_COLUMNS} FROM ZERO_MEMORIES WHERE agent_id = "
            ));
            let p = q.bind(agent);
            q.push(&p);
            q.push(" ORDER BY created_at ASC");
            query_entries(&guard, &q)
        })
        .await
    }

    async fn rename_agent(&self, from: &str, to: &str) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let from = from.to_string();
        let to = to.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            let existing = count_rows(
                &guard,
                "SELECT COUNT(*) FROM ZERO_MEMORIES WHERE agent_id = :1",
                &[&to],
            )?;
            if existing > 0 {
                anyhow::bail!(
                    "cannot rename agent memory to `{to}`: an existing memory store under that alias has {existing} row(s); refusing to merge"
                );
            }
            let stmt = guard.execute(
                "UPDATE ZERO_MEMORIES SET agent_id = :1 WHERE agent_id = :2",
                &[&to, &from],
            )?;
            let moved = stmt.row_count()?;
            guard.commit()?;
            Ok(usize::try_from(moved)?)
        })
        .await
    }

    async fn count_agent(&self, agent_alias: &str) -> anyhow::Result<usize> {
        // Mirrors `rename_agent`, which re-points memory rows.
        let conn = self.conn.clone();
        let agent = agent_alias.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            count_rows(
                &guard,
                "SELECT COUNT(*) FROM ZERO_MEMORIES WHERE agent_id = :1",
                &[&agent],
            )
        })
        .await
    }

    async fn count(&self) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            count_rows(&guard, "SELECT COUNT(*) FROM ZERO_MEMORIES", &[])
        })
        .await
    }

    async fn count_in_scope(
        &self,
        namespace: Option<&str>,
        category: Option<&MemoryCategory>,
    ) -> anyhow::Result<u64> {
        let filters = Filters {
            namespace: namespace.map(str::to_string),
            category: category.map(ToString::to_string),
            ..Filters::default()
        };
        let conn = self.conn.clone();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            let mut q = Query::new("SELECT COUNT(*) FROM ZERO_MEMORIES WHERE 1 = 1");
            filters.apply(&mut q);
            let n: i64 = guard.query_row_as(&q.sql, q.param_refs().as_slice())?;
            Ok(u64::try_from(n)?)
        })
        .await
    }

    async fn stats(&self) -> anyhow::Result<MemoryStats> {
        let conn = self.conn.clone();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            let (total, superseded, bytes): (i64, i64, Option<i64>) = guard.query_row_as(
                "SELECT COUNT(*), COUNT(superseded_by), \
                        SUM(DBMS_LOB.GETLENGTH(content) + LENGTH(key)) \
                 FROM ZERO_MEMORIES",
                &[],
            )?;
            let mut by_category = Vec::new();
            let rows = guard.query_as::<(String, i64)>(
                "SELECT category, COUNT(*) FROM ZERO_MEMORIES \
                 GROUP BY category ORDER BY category",
                &[],
            )?;
            for row in rows {
                let (cat, n) = row?;
                by_category.push((cat, u64::try_from(n)?));
            }
            Ok(MemoryStats {
                total_rows: u64::try_from(total)?,
                by_category,
                superseded_rows: u64::try_from(superseded)?,
                pinned_rows: 0,
                bytes: u64::try_from(bytes.unwrap_or(0))?,
            })
        })
        .await
    }

    async fn supersede(&self, superseded_ids: &[String], new_id: &str) -> anyhow::Result<()> {
        if superseded_ids.is_empty() {
            return Ok(());
        }
        let conn = self.conn.clone();
        let ids = superseded_ids.to_vec();
        let new_id = new_id.to_string();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            for id in &ids {
                guard.execute(
                    "UPDATE ZERO_MEMORIES SET superseded_by = :1 WHERE memory_id = :2 AND memory_id <> :3",
                    &[&new_id, id, &new_id],
                )?;
            }
            guard.commit()?;
            Ok(())
        })
        .await
    }

    /// Fill missing vectors in one statement, entirely inside the database.
    async fn reindex(&self) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let model = self.model_name.clone();
        run_blocking(move || {
            let guard = lock_conn(&conn)?;
            let stmt = guard.execute(
                &format!(
                    "UPDATE ZERO_MEMORIES SET embedding = VECTOR_EMBEDDING({model} USING content AS DATA) \
                     WHERE embedding IS NULL"
                ),
                &[],
            )?;
            let n = stmt.row_count()?;
            guard.commit()?;
            Ok(usize::try_from(n)?)
        })
        .await
    }

    async fn health_check(&self) -> bool {
        let conn = self.conn.clone();
        run_blocking(move || Ok(lock_conn(&conn)?.ping().is_ok()))
            .await
            .unwrap_or(false)
    }
}

/// Best-effort access counter; a failure never fails the read.
fn bump_access(conn: &Connection, memory_id: &str) {
    if conn
        .execute(
            "UPDATE ZERO_MEMORIES SET access_count = access_count + 1 WHERE memory_id = :1",
            &[&memory_id],
        )
        .and_then(|_| conn.commit())
        .is_err()
    {
        let _ = conn.rollback();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_category_maps_builtin_and_custom() {
        assert_eq!(parse_category("CORE"), MemoryCategory::Core);
        assert_eq!(parse_category("daily"), MemoryCategory::Daily);
        assert_eq!(parse_category("Conversation"), MemoryCategory::Conversation);
        assert_eq!(
            parse_category("project_notes"),
            MemoryCategory::Custom("project_notes".into())
        );
    }

    #[test]
    fn time_bounds_accept_rfc3339_and_plain_dates() {
        let z = parse_time_bound("2025-03-01T10:00:00Z").unwrap();
        let offset = parse_time_bound("2025-03-01T12:00:00+02:00").unwrap();
        assert_eq!(z, offset);
        assert_eq!(
            parse_time_bound("2025-03-01").unwrap(),
            NaiveDate::from_ymd_opt(2025, 3, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
        );
        assert!(parse_time_bound("yesterday").is_err());
    }

    #[test]
    fn keyword_terms_dedupe_lowercase_and_cap() {
        assert_eq!(
            keyword_terms("Favorite COLOR? favorite color!"),
            vec!["favorite".to_string(), "color".to_string()]
        );
        assert!(keyword_terms("a ? !").is_empty());
        let many = (0..20)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(keyword_terms(&many).len(), MAX_KEYWORD_TERMS);
    }

    #[test]
    fn like_wildcards_are_escaped() {
        assert_eq!(escape_like("50%_off\\"), "50\\%\\_off\\\\");
    }

    #[test]
    fn filters_bind_every_value_positionally() {
        let f = Filters {
            agents: vec!["a".into(), "b".into()],
            session_id: Some("s".into()),
            category: Some("core".into()),
            ..Filters::default()
        };
        let mut q = Query::new("SELECT 1 FROM ZERO_MEMORIES WHERE 1 = 1");
        f.apply(&mut q);
        assert!(q.sql.contains("superseded_by IS NULL"));
        assert!(q.sql.contains("agent_id IN (:1, :2)"));
        assert!(q.sql.contains("session_id = :3"));
        assert!(q.sql.contains("category = :4"));
        assert_eq!(q.params.len(), 4);
    }

    #[test]
    fn unlimited_recall_limit_does_not_wrap_negative() {
        assert_eq!(fetch_limit(usize::MAX), i64::MAX);
        assert_eq!(fetch_limit(10), 10);
    }
}
