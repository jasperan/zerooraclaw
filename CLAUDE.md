# CLAUDE.md — zerooraclaw (Claude Code)

> **Shared instructions live in [`AGENTS.md`](./AGENTS.md).**
> This file adds the zerooraclaw fork context on top.

## Claude Code Settings

@AGENTS.md

## What This Is

zerooraclaw is the Oracle AI Database-powered fork of zeroclaw. Oracle replaces the default storage/memory layer: memories live in `ZERO_MEMORIES` with in-database ONNX embeddings (`VECTOR_EMBEDDING`) and AI Vector Search (`VECTOR_DISTANCE`). Binary: `zerooraclaw`. Library and workspace crates keep upstream names (`zeroclaw`, `zeroclaw-*`).

## Oracle Layer Map

| Piece | Location |
|---|---|
| Connection, schema, `OracleMemory`, embeddings, session/state/config/prompt stores | `crates/zeroclaw-oracle/` |
| Config: `[storage.oracle.<alias>]` (`OracleStorageConfig`), `ActiveStorage::Oracle` | `crates/zeroclaw-config/src/schema.rs` |
| Legacy `[oracle]` → `[storage.oracle.default]` migration | `crates/zeroclaw-config/src/schema/v2.rs` (`fold_v2_storage_subsystems`) |
| Backend registry (Oracle first, default key) | `crates/zeroclaw-memory/src/backend.rs` |
| Memory factory routing | `crates/zeroclaw-memory/src/lib.rs` (`build_oracle_memory`) |
| `setup-oracle`, `oracle-inspect` | `src/oracle_cli.rs`, wired in `src/main.rs` |
| OCI deployment / OCI GenAI proxy | `deploy/oci/`, `oci-genai/` |

Rules for the Oracle layer:

- ONNX model names are interpolated into `VECTOR_EMBEDDING()` (it cannot take a bind), so they are validated against `[A-Za-z0-9_.]`.
- Oracle binds SQL placeholders by position: never repeat a placeholder; give every occurrence its own bind (see the `Query` builder in `memory.rs`).
- The password is a `#[secret]` config field or `ZEROORACLAW_ORACLE_PASSWORD`; never copy it into the process environment.
- Logging goes through `::zeroclaw_log::record!` (the crate-local `olog!` wrapper); `tracing::*!` and `anyhow::anyhow!` are banned by `clippy.toml`.

## Testing

```bash
cargo test -p zeroclaw-oracle                       # unit tests, no database needed
ZEROORACLAW_TEST_ORACLE_DSN=//localhost:1521/FREEPDB1 \
ZEROORACLAW_TEST_ORACLE_USER=zerooraclaw \
ZEROORACLAW_TEST_ORACLE_PASSWORD=... \
ZEROORACLAW_TEST_ORACLE_ONNX_MODEL=ALL_MINILM_L12_V2 \
cargo test -p zeroclaw-oracle -- --ignored --test-threads=1  # live tests (ONNX var = model is loaded)
```

The `oracle` crate needs Oracle Instant Client (`libclntsh.so`) on `LD_LIBRARY_PATH` at runtime.

## Upstream Sync

Snapshot syncs: branch from upstream `master`, copy `crates/zeroclaw-oracle/`, `deploy/oci/`, `oci-genai/`, README assets, then re-apply the small patches listed in the map above.
