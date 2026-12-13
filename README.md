# ZeroOraClaw

Oracle AI Database-powered fork of ZeroClaw.

ZeroOraClaw keeps the current ZeroClaw runtime and puts Oracle AI Database underneath it. Agent memory lives in Oracle tables, vectors are computed **inside the database** by an ONNX model (`VECTOR_EMBEDDING`), and recall is ranked with **AI Vector Search** (`VECTOR_DISTANCE`). No embedding API calls, no local SQLite brain file: one Oracle schema holds memories, sessions, transcripts, agent state, configuration snapshots and system prompts.

## Architecture at a Glance

> **Full interactive presentation**: Open [`zerooraclaw-presentation.html`](zerooraclaw-presentation.html) in your browser for all 24 slides with animations and keyboard navigation.

<table>
<tr>
<td align="center"><strong>Title</strong><br><img src="docs/slides/01-title.jpg" alt="ZeroOraClaw Title" width="400"/></td>
<td align="center"><strong>By the Numbers</strong><br><img src="docs/slides/02-pitch.jpg" alt="The Pitch" width="400"/></td>
</tr>
<tr>
<td align="center"><strong>Architecture Overview</strong><br><img src="docs/slides/04-architecture.jpg" alt="Architecture" width="400"/></td>
<td align="center"><strong>18+ Channels</strong><br><img src="docs/slides/09-channels.jpg" alt="Channels" width="400"/></td>
</tr>
<tr>
<td align="center"><strong>Defense in Depth</strong><br><img src="docs/slides/16-safety.jpg" alt="Safety" width="400"/></td>
<td align="center"><strong>Core Traits</strong><br><img src="docs/slides/23-traits.jpg" alt="Core Traits" width="400"/></td>
</tr>
</table>

## What Oracle AI Database does here

| Capability | How |
|---|---|
| Semantic memory | `ZERO_MEMORIES` rows embedded in-database with `VECTOR_EMBEDDING(ALL_MINILM_L12_V2 USING :text AS DATA)` |
| Recall | Hybrid: AI Vector Search (`VECTOR_DISTANCE ... COSINE`, vector index with target accuracy 95) topped up with keyword matches |
| Multi-agent memory | Rows carry the agent alias; upstream's per-agent scoping (`[agents.<alias>]`, `read_memory_from` grants) works unchanged |
| Re-embedding | `zerooraclaw memory reindex` fills missing vectors with one `UPDATE ... VECTOR_EMBEDDING(...)` statement, entirely server-side |
| Degradation | If the ONNX model is not loaded yet, memories are still stored and recall falls back to keyword search |
| Sessions, state, prompts | `ZERO_SESSIONS`, `ZERO_TRANSCRIPTS`, `ZERO_STATE`, `ZERO_CONFIG`, `ZERO_PROMPTS`, `ZERO_DAILY_NOTES`, `ZERO_META` |
| Deployment | Oracle AI Database Free (FreePDB) locally, or Autonomous Database (TLS or wallet mTLS) on OCI |

## What changed in this fork

- `crates/zeroclaw-oracle/` — the isolated Oracle layer: connection manager (FreePDB / ADB), idempotent schema with in-place upgrades, `OracleMemory` (the full upstream `Memory` contract), ONNX embedding provider, session / state / config / prompt stores.
- `[storage.oracle.<alias>]` — typed Oracle storage entries next to upstream's `sqlite` / `postgres` / `qdrant` ones. The password is a `#[secret]` field: encrypted at rest and masked in `GET /api/config`.
- `memory.backend = "oracle"` is the first and recommended choice in every onboarding picker, and an unconfigured `oracle` alias still reaches a local Oracle AI Database Free container.
- Legacy `[oracle]` sections from older zerooraclaw configs are migrated automatically into `[storage.oracle.default]`.
- New CLI commands: `zerooraclaw setup-oracle` and `zerooraclaw oracle-inspect`.
- OCI deployment assets under `deploy/oci/` and an optional OCI GenAI compatibility proxy under `oci-genai/`.
- Upstream-only release, publishing and announcement CI lanes are removed.

## Quick start

### Build

```bash
cargo build --release          # produces ./target/release/zerooraclaw
```

The `oracle` crate loads the Oracle client library at runtime: install
[Oracle Instant Client](https://www.oracle.com/database/technologies/instant-client.html)
(basic or basic lite) and make sure `libclntsh.so` is on `LD_LIBRARY_PATH`.

### Start Oracle AI Database Free (optional)

```bash
docker run -d --name oracle-free -p 1521:1521 \
  -e ORACLE_PWD='choose-a-password' \
  container-registry.oracle.com/database/free:latest
```

Create a `zerooraclaw` user with `CONNECT, RESOURCE, CREATE MINING MODEL, DB_DEVELOPER_ROLE` and load the `ALL_MINILM_L12_V2` ONNX model (`DBMS_VECTOR.LOAD_ONNX_MODEL`).

### Configure Oracle

```toml
[memory]
backend = "oracle"            # or "oracle.<alias>"

[storage.oracle.default]
mode = "freepdb"              # or "adb"
host = "localhost"
port = 1521
service = "FREEPDB1"
user = "zerooraclaw"
onnx_model = "ALL_MINILM_L12_V2"
agent_id = "default"          # alias attributed to rows written without an explicit agent
max_connections = 4
# dsn = "tcps://adb.<region>.oraclecloud.com:1522/<svc>_high"   # adb mode
# wallet_path = "/path/to/wallet"                                # adb mTLS
```

Keep the password out of the file:

```bash
export ZEROORACLAW_ORACLE_PASSWORD='your-password'  # pragma: allowlist secret
```

Every field has a `ZEROORACLAW_ORACLE_*` override (`MODE`, `HOST`, `PORT`, `SERVICE`, `USER`, `PASSWORD`, `ONNX_MODEL`, `AGENT_ID`, `DSN`, `WALLET_PATH`, `MAX_CONNECTIONS`). Overrides are read at connect time and never copied into the process environment that tools, MCP servers and cron jobs inherit.

### Initialize the database schema

```bash
./target/release/zerooraclaw setup-oracle
```

Creates or upgrades the `ZERO_*` tables and vector indexes, checks the ONNX model, and seeds `ZERO_PROMPTS` from the agent workspace (`IDENTITY.md`, `SOUL.md`, `USER.md`, `AGENT.md`, `AGENTS.md`).

### Inspect Oracle-backed state

```bash
./target/release/zerooraclaw oracle-inspect
./target/release/zerooraclaw oracle-inspect memories
./target/release/zerooraclaw oracle-inspect memories --search "rust"
```

### Create an agent and run it

```bash
./target/release/zerooraclaw quickstart
./target/release/zerooraclaw agent
```

## OCI deployment

Terraform and Resource Manager assets live in `deploy/oci/`. The cloud-init script provisions either a FreePDB container or an Autonomous Database and writes a `[storage.oracle.default]` entry plus `memory.backend = "oracle"`.

## OCI GenAI proxy

`oci-genai/` holds an optional OpenAI-compatible proxy for OCI Generative AI (`uv run --with-requirements oci-genai/requirements.txt oci-genai/proxy.py`), so inference and storage can both run on Oracle Cloud.

## Notes

- The Rust library crate stays `zeroclaw` (and the workspace crates `zeroclaw-*`) for compatibility with upstream code and tests; the binary is `zerooraclaw`.
- `install.sh`, `zerooraclaw update` and the published container images come from upstream and install upstream `zeroclaw` without the Oracle layer. Build from source instead.
- Upstream docs under `docs/book/` still describe the non-Oracle runtime behaviour.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The Oracle layer has live integration tests that run against a real database:

```bash
ZEROORACLAW_TEST_ORACLE_DSN=//localhost:1521/FREEPDB1 \
ZEROORACLAW_TEST_ORACLE_USER=zerooraclaw \
ZEROORACLAW_TEST_ORACLE_PASSWORD='...' \
ZEROORACLAW_TEST_ORACLE_ONNX_MODEL=ALL_MINILM_L12_V2 \
cargo test -p zeroclaw-oracle -- --ignored --test-threads=1
```

Set `ZEROORACLAW_TEST_ORACLE_ONNX_MODEL` only when that model is loaded in the database; it enables the
semantic-recall test. Without the model, memory still works through keyword recall.
