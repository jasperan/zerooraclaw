//! Live Oracle AI Database integration tests.
//!
//! Ignored by default. Run against a real database with:
//!
//! ```text
//! ZEROORACLAW_TEST_ORACLE_DSN=//localhost:1521/FREEPDB1 \
//! ZEROORACLAW_TEST_ORACLE_USER=zerooraclaw \
//! ZEROORACLAW_TEST_ORACLE_PASSWORD=... \
//! ZEROORACLAW_TEST_ORACLE_ONNX_MODEL=ALL_MINILM_L12_V2 \
//! cargo test -p zeroclaw-oracle -- --ignored --test-threads=1
//! ```
//!
//! Each test uses its own agent aliases (`zc_it_<uuid>_*`) and deletes its
//! rows afterwards, so the tests can share a schema with real data.

use zeroclaw_api::memory_traits::{Memory, MemoryCategory};
use zeroclaw_oracle::{OracleConnectionManager, OracleMemory, OracleStorageConfig, schema};

fn live_config() -> OracleStorageConfig {
    let var = |name: &str| {
        std::env::var(name)
            .unwrap_or_else(|_| panic!("set {name} to run the live Oracle integration tests"))
    };
    let dsn = var("ZEROORACLAW_TEST_ORACLE_DSN");
    OracleStorageConfig {
        mode: "adb".into(),
        dsn: Some(dsn),
        user: var("ZEROORACLAW_TEST_ORACLE_USER"),
        password: Some(var("ZEROORACLAW_TEST_ORACLE_PASSWORD")),
        onnx_model: std::env::var("ZEROORACLAW_TEST_ORACLE_ONNX_MODEL")
            .unwrap_or_else(|_| "ALL_MINILM_L12_V2".into()),
        ..OracleStorageConfig::default()
    }
}

struct Fixture {
    memory: OracleMemory,
    agent: String,
    other: String,
}

impl Fixture {
    fn new() -> Self {
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let agent = format!("zc_it_{}_a", &tag[..12]);
        let other = format!("zc_it_{}_b", &tag[..12]);
        let mgr = OracleConnectionManager::new(&live_config()).expect("connect to Oracle");
        {
            let conn = mgr.conn();
            let guard = conn.lock().unwrap();
            schema::init_schema(&guard, &agent).expect("init schema");
        }
        let memory = OracleMemory::new(mgr.conn(), &agent, mgr.onnx_model());
        Self {
            memory,
            agent,
            other,
        }
    }

    async fn cleanup(&self) {
        for alias in [&self.agent, &self.other] {
            self.memory.purge_agent(alias).await.unwrap();
        }
    }
}

#[tokio::test]
#[ignore = "needs a live Oracle AI Database (ZEROORACLAW_TEST_ORACLE_*)"]
async fn store_get_list_forget_round_trip() {
    let fx = Fixture::new();
    let m = &fx.memory;
    assert!(m.health_check().await);

    m.store(
        "favorite_lang",
        "The user loves Rust and Oracle AI Vector Search",
        MemoryCategory::Core,
        Some("sess-1"),
    )
    .await
    .unwrap();
    // Upsert on (agent_id, key): a second store replaces the content.
    m.store(
        "favorite_lang",
        "The user loves Rust, Oracle AI Vector Search and SQL",
        MemoryCategory::Core,
        Some("sess-1"),
    )
    .await
    .unwrap();

    let got = m
        .get_for_agent("favorite_lang", &fx.agent)
        .await
        .unwrap()
        .expect("row");
    assert!(got.content.ends_with("and SQL"));
    assert_eq!(got.agent_id.as_deref(), Some(fx.agent.as_str()));
    assert_eq!(got.category, MemoryCategory::Core);
    assert!(got.timestamp.contains('T'));

    assert_eq!(m.count_agent(&fx.agent).await.unwrap(), 1);
    let listed = m
        .list(Some(&MemoryCategory::Core), Some("sess-1"))
        .await
        .unwrap();
    assert!(listed.iter().any(|e| e.key == "favorite_lang"));

    assert!(
        m.forget_for_agent("favorite_lang", &fx.agent)
            .await
            .unwrap()
    );
    assert!(
        m.get_for_agent("favorite_lang", &fx.agent)
            .await
            .unwrap()
            .is_none()
    );
    fx.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live Oracle AI Database (ZEROORACLAW_TEST_ORACLE_*)"]
async fn recall_is_scoped_to_allowed_agents_and_time_window() {
    let fx = Fixture::new();
    let m = &fx.memory;
    m.store_with_agent(
        "pet",
        "My dog is called Biscuit and loves the beach",
        MemoryCategory::Core,
        None,
        None,
        Some(0.9),
        Some(&fx.agent),
    )
    .await
    .unwrap();
    m.store_with_agent(
        "pet",
        "The other agent's cat is called Pixel",
        MemoryCategory::Core,
        None,
        None,
        None,
        Some(&fx.other),
    )
    .await
    .unwrap();

    let mine = m
        .recall_for_agents(&[fx.agent.as_str()], "dog beach", 5, None, None, None)
        .await
        .unwrap();
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert!(mine[0].content.contains("Biscuit"));
    assert!(mine[0].score.is_some());

    let both = m
        .recall_for_agents(
            &[fx.agent.as_str(), fx.other.as_str()],
            "*",
            10,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(both.len(), 2);

    let future = m
        .recall_for_agents(
            &[fx.agent.as_str()],
            "",
            10,
            None,
            Some("2999-01-01T00:00:00Z"),
            None,
        )
        .await
        .unwrap();
    assert!(future.is_empty());

    // Rename refuses to merge into an alias that already holds rows.
    assert!(m.rename_agent(&fx.agent, &fx.other).await.is_err());
    fx.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live Oracle AI Database (ZEROORACLAW_TEST_ORACLE_*)"]
async fn supersede_hides_rows_and_stats_count_them() {
    let fx = Fixture::new();
    let m = &fx.memory;
    for (key, content) in [
        ("old", "The office is in Madrid"),
        ("new", "The office moved to Lisbon"),
    ] {
        m.store_with_agent(
            key,
            content,
            MemoryCategory::Core,
            None,
            None,
            None,
            Some(&fx.agent),
        )
        .await
        .unwrap();
    }
    let old = m.get_for_agent("old", &fx.agent).await.unwrap().unwrap();
    let new = m.get_for_agent("new", &fx.agent).await.unwrap().unwrap();
    m.supersede(std::slice::from_ref(&old.id), &new.id)
        .await
        .unwrap();

    let recalled = m
        .recall_for_agents(&[fx.agent.as_str()], "office", 10, None, None, None)
        .await
        .unwrap();
    assert!(recalled.iter().all(|e| e.key != "old"), "{recalled:?}");

    let stats = m.stats().await.unwrap();
    assert!(stats.total_rows >= 2);
    assert!(stats.superseded_rows >= 1);

    let exported = m.export_agent(&fx.agent).await.unwrap();
    assert_eq!(exported.len(), 2, "export keeps superseded rows");
    fx.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live Oracle AI Database with the ONNX model loaded (ZEROORACLAW_TEST_ORACLE_ONNX_MODEL)"]
async fn semantic_recall_uses_in_database_embeddings() {
    if std::env::var("ZEROORACLAW_TEST_ORACLE_ONNX_MODEL").is_err() {
        eprintln!("skipped: set ZEROORACLAW_TEST_ORACLE_ONNX_MODEL to a loaded ONNX model");
        return;
    }
    let fx = Fixture::new();
    let m = &fx.memory;
    m.store_with_agent(
        "pet",
        "My dog is called Biscuit",
        MemoryCategory::Core,
        None,
        None,
        None,
        Some(&fx.agent),
    )
    .await
    .unwrap();

    // No term overlap with the stored content, so only AI Vector Search can match.
    let hits = m
        .recall_for_agents(&[fx.agent.as_str()], "puppy name", 5, None, None, None)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert!(hits[0].score.unwrap_or_default() > 0.3, "{hits:?}");
    fx.cleanup().await;
}
