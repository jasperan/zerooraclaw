//! Oracle AI Database connection manager.
//!
//! Supports two connection modes:
//! - **FreePDB**: `host:port/service` (Oracle AI Database Free container)
//! - **ADB**: Autonomous Database with a DSN (wallet-less TLS, or mTLS with a wallet)

use crate::{SharedConnection, olog};
use oracle::Connector;
use std::sync::{Arc, Mutex};
use zeroclaw_config::schema::OracleStorageConfig;

/// Environment variable prefix that overrides `[storage.oracle.<alias>]` values.
pub const ENV_PREFIX: &str = "ZEROORACLAW_ORACLE_";

/// Apply `ZEROORACLAW_ORACLE_*` environment overrides on top of `base`.
///
/// Set, non-empty variables win over the config file, so containers and CI
/// can inject connection details (above all the password) without writing
/// them to `config.toml`. The password is only read here, at connect time;
/// it is never copied into the process environment.
pub fn resolve_oracle_config(base: &OracleStorageConfig) -> OracleStorageConfig {
    resolve_with(base, |name| {
        std::env::var(format!("{ENV_PREFIX}{name}")).ok()
    })
}

fn resolve_with(
    base: &OracleStorageConfig,
    lookup: impl Fn(&str) -> Option<String>,
) -> OracleStorageConfig {
    let get = |name: &str| lookup(name).filter(|v| !v.trim().is_empty());
    let mut cfg = base.clone();
    if let Some(v) = get("MODE") {
        cfg.mode = v;
    }
    if let Some(v) = get("HOST") {
        cfg.host = v;
    }
    if let Some(v) = get("PORT").and_then(|v| v.trim().parse().ok()) {
        cfg.port = v;
    }
    if let Some(v) = get("SERVICE") {
        cfg.service = v;
    }
    if let Some(v) = get("USER") {
        cfg.user = v;
    }
    if let Some(v) = get("PASSWORD") {
        cfg.password = Some(v);
    }
    if let Some(v) = get("ONNX_MODEL") {
        cfg.onnx_model = v;
    }
    if let Some(v) = get("AGENT_ID") {
        cfg.agent_id = v;
    }
    if let Some(v) = get("DSN") {
        cfg.dsn = Some(v);
    }
    if let Some(v) = get("WALLET_PATH") {
        cfg.wallet_path = Some(v);
    }
    if let Some(v) = get("MAX_CONNECTIONS").and_then(|v| v.trim().parse().ok()) {
        cfg.max_connections = v;
    }
    cfg
}

/// Validate that an ONNX model name is a safe Oracle identifier.
///
/// `VECTOR_EMBEDDING()` takes the model as a literal identifier, not a bind,
/// so it is interpolated into SQL; anything outside `[A-Za-z0-9_.]` is refused.
pub fn validate_onnx_model_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() {
        anyhow::bail!("ONNX model name cannot be empty");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        anyhow::bail!(
            "ONNX model name contains invalid characters (only [A-Za-z0-9_.] allowed): {name}"
        );
    }
    Ok(())
}

/// Point an Easy Connect Plus DSN at the ADB wallet directory.
///
/// Easy Connect Plus accepts `?wallet_location=`; a full connect descriptor
/// (`(DESCRIPTION=...)`) is returned untouched and must carry its own
/// `MY_WALLET_DIRECTORY`, or the wallet must be found through `TNS_ADMIN`.
fn adb_dsn_with_wallet(dsn: &str, wallet_path: Option<&str>) -> String {
    let dsn = dsn.trim();
    match wallet_path.map(str::trim).filter(|w| !w.is_empty()) {
        Some(wallet)
            if !dsn.starts_with('(') && !dsn.to_ascii_lowercase().contains("wallet_location=") =>
        {
            let sep = if dsn.contains('?') { '&' } else { '?' };
            format!("{dsn}{sep}wallet_location={wallet}")
        }
        _ => dsn.to_string(),
    }
}

/// Owns one Oracle session shared by the stores built on top of it.
pub struct OracleConnectionManager {
    config: OracleStorageConfig,
    conn: SharedConnection,
}

impl OracleConnectionManager {
    /// Connect with `config` exactly as given (no environment overrides).
    pub fn new(config: &OracleStorageConfig) -> anyhow::Result<Self> {
        validate_onnx_model_name(&config.onnx_model)?;
        let password = config.password.as_deref().unwrap_or_default();

        let conn = if config.mode.eq_ignore_ascii_case("adb") {
            let dsn = config
                .dsn
                .as_deref()
                .filter(|d| !d.trim().is_empty())
                .ok_or_else(|| {
                    anyhow::Error::msg("ADB mode requires `dsn` in [storage.oracle.<alias>]")
                })?;
            let dsn = adb_dsn_with_wallet(dsn, config.wallet_path.as_deref());
            olog!(INFO, "Connecting to Oracle Autonomous Database");
            Connector::new(&config.user, password, &dsn).connect()?
        } else {
            let connect_string = format!("//{}:{}/{}", config.host, config.port, config.service);
            olog!(
                INFO,
                serde_json::json!({"connect_string": connect_string}),
                "Connecting to Oracle AI Database"
            );
            Connector::new(&config.user, password, &connect_string).connect()?
        };

        olog!(INFO, "Oracle connection established");
        Ok(Self {
            config: config.clone(),
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Resolve env overrides on top of `config`, then connect.
    pub fn connect(config: &OracleStorageConfig) -> anyhow::Result<Self> {
        Self::new(&resolve_oracle_config(config))
    }

    /// Shared handle to the session.
    pub fn conn(&self) -> SharedConnection {
        self.conn.clone()
    }

    /// Agent alias used for rows written without an explicit agent.
    pub fn agent_id(&self) -> &str {
        &self.config.agent_id
    }

    /// ONNX model used for in-database embeddings.
    pub fn onnx_model(&self) -> &str {
        &self.config.onnx_model
    }

    /// The effective (env-resolved) configuration.
    pub fn config(&self) -> &OracleStorageConfig {
        &self.config
    }

    /// Whether the session still answers a ping.
    pub fn ping(&self) -> bool {
        self.conn.lock().is_ok_and(|conn| conn.ping().is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn env_overrides_win_over_config() {
        let vars: HashMap<&str, &str> = [
            ("HOST", "db.example"),
            ("PORT", "1522"),
            ("PASSWORD", "from-env"),
            ("AGENT_ID", "clamps"),
        ]
        .into_iter()
        .collect();
        let cfg = resolve_with(&OracleStorageConfig::default(), |k| {
            vars.get(k).map(|v| (*v).to_string())
        });
        assert_eq!(cfg.host, "db.example");
        assert_eq!(cfg.port, 1522);
        assert_eq!(cfg.password.as_deref(), Some("from-env"));
        assert_eq!(cfg.agent_id, "clamps");
        assert_eq!(cfg.service, "FREEPDB1");
    }

    #[test]
    fn blank_or_unparseable_env_values_are_ignored() {
        let base = OracleStorageConfig {
            password: Some("from-config".into()),
            ..OracleStorageConfig::default()
        };
        let cfg = resolve_with(&base, |k| match k {
            "PASSWORD" => Some("   ".into()),
            "PORT" => Some("not-a-port".into()),
            _ => None,
        });
        assert_eq!(cfg.password.as_deref(), Some("from-config"));
        assert_eq!(cfg.port, 1521);
    }

    #[test]
    fn wallet_location_is_added_to_easy_connect_dsns_only() {
        assert_eq!(
            adb_dsn_with_wallet("tcps://adb.example:1522/svc_high", Some("/w")),
            "tcps://adb.example:1522/svc_high?wallet_location=/w"
        );
        assert_eq!(
            adb_dsn_with_wallet("tcps://h:1522/s?retry_count=3", Some("/w")),
            "tcps://h:1522/s?retry_count=3&wallet_location=/w"
        );
        assert_eq!(
            adb_dsn_with_wallet("(DESCRIPTION=(ADDRESS=(HOST=h)))", Some("/w")),
            "(DESCRIPTION=(ADDRESS=(HOST=h)))"
        );
        assert_eq!(adb_dsn_with_wallet("tcps://h/s", None), "tcps://h/s");
    }

    #[test]
    fn onnx_model_names_are_validated() {
        assert!(validate_onnx_model_name("ALL_MINILM_L12_V2").is_ok());
        assert!(validate_onnx_model_name("SCHEMA.MODEL_1").is_ok());
        assert!(validate_onnx_model_name("").is_err());
        assert!(validate_onnx_model_name("X); DROP TABLE ZERO_MEMORIES; --").is_err());
    }
}
