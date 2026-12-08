# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

SoliDB is a lightweight, high-performance multi-document database written in Rust. It features a pure-Rust storage engine (`solistore`), a custom query language (SDBQL), columnar storage, vector search (HNSW + MaxSim), graph traversals, multi-node replication, sharding, ACID transactions, optional Lua scripting, and WebSocket-based real-time subscriptions.

## Build & Development Commands

If `rbuild` is on `PATH`, **prefer it** for anything that compiles (builds on the dedicated remote server and pulls binaries to `target/remote/release/`; see `docs/internals/development.md` for caveats like `rbuild --faithful db` and `rbuild clean db -p solidb`).

```bash
# Remote build (preferred on workstations with rbuild)
rbuild db                                   # replaces cargo build --release
rbuild db --features fuse                   # solidb-fuse
rbuild check db                             # replaces fmt + clippy gate
rbuild test db --profile ci --test <name>   # replaces cargo test

# Plain cargo (CI / machines without rbuild)
cargo build                                 # Debug build
cargo build --release                       # Release build
./target/release/solidb --port 6745 --data-dir ./data

# Testing — ALWAYS use --profile ci, NEVER --release
cargo test --profile ci --test <harness>    # Harnesses: sdbql, storage, columnar, http_api, transactions, cluster, search, arrow, lua
cargo test --profile ci --test sdbql <pat>  # Filter tests inside a harness
cargo test --profile ci --features lua --test lua
cargo test --profile ci --features bench-tests -- --ignored   # Benchmarks in tests/

# Code quality (required before commits)
cargo fmt -- --check
cargo clippy -- -D warnings
```

- **Do not run the full suite locally**: `cargo test --profile ci` without a filter compiles and runs ~96+ binaries and can exhaust RAM/swap. Run targeted tests and let CI (`test`) run the full suite.
- **Fault harness**: after touching the commit path, WAL, locks, or transaction isolation, run `faults/ci.sh <solidb binary>` (build harness with `cargo build --release --manifest-path faults/Cargo.toml`).

## Architecture

### Workspace Crates & Core Modules

- **`crates/solidb-types/`** — Shared leaf types (`DbError`/`DbResult`, `ExactSum`, RFC 6902 `JsonPatch`, `CollectionShardConfig`/`ShardTable`, `ClusterConfig`, date/text helpers, SSRF guard, `constant_time_eq`, blob chunk layout).
- **`crates/solidb-kv/`** — Storage KV engine abstraction (solistore, the only engine since RocksDB was removed after 3.3.0; `EngineProfile`, `memory_limit`).
- **`crates/solidb-storage/`** — Document, columnar, time-series, vector/HNSW storage engine (`storage/`), single-node ACID transactions (`transaction/`), and trace propagation (`observability/`). All collections share one keyspace (`__keyspaces__`, 8-byte prefix); see `docs/storage-format.md`. Unified write capabilities live in `collection/caps.rs`.
- **`crates/solidb-cluster/`** — Multi-node HLC coordination (`cluster/`), replication worker & deferred sync log (`sync/`), and horizontal sharding (`sharding/`). Always build inter-node URLs with `cluster::http::peer_url`.
- **`crates/solidb-sdbql/`** — SDBQL query language (`sdbql/`: lexer, parser, AST, executor, builtins, AST-aware `query_cache`; shared fast-path guards in `executor/execution/guards.rs`) and graph analytics (`graph/`).
- **`crates/solidb-sql/`** — SQL-to-SDBQL lexer, parser, and translator.
- **`crates/solidb-cli/`** — CLI subcommands, TUI (`ratatui`), script dev workflow, self-updater, and user management.
- **`server/`** — Axum HTTP API and WebSocket handlers (`handlers/` + sibling files); all routes live in `routes.rs`.
- **`scripting/`** — Embedded Lua 5.4 behind the Cargo feature `lua` (**off by default**). Without `lua`, `scripting::engine` compiles `engine_off.rs` returning 501 (`lua_disabled_error`). Any new engine symbol called from outside `scripting/` must exist in `engine_off.rs`; anything touching `mlua` goes behind `#[cfg(feature = "lua")]`.
- **`queue/`** — Internal scheduled work: trigger dispatch (script + signed webhook), embedding generation, materialized-view refresh (no client-facing job queue).
- **`driver/`** — MessagePack binary protocol for official clients.

### Entry Points

- `src/main.rs` — Server startup, CLI parsing, daemon mode, log replay
- `src/bin/solidb-dump.rs` / `src/bin/solidb-restore.rs` — Logical per-database export/restore
- `src/bin/solidb-repl.rs` — Interactive SDBQL shell
- `src/bin/solidb-fuse.rs` — FUSE mount (`--features fuse`)
- `tray/` — Windows tray icon (`solidb-tray.exe`), service (`solidb-service.exe`), and Inno Setup installer (see `docs/internals/development.md`)

### Key Patterns

- **Error handling**: Unified `DbError` enum with `DbResult<T>` throughout
- **Async**: Tokio runtime with async handlers; `spawn_blocking` for CPU-intensive work
- **Serialization**: Serde for JSON/MessagePack, Bincode for internal storage

## Thematic Internal Docs (`docs/internals/`)

Read the relevant guide **before** editing a subsystem — each documents non-obvious invariants, locking orders, env vars, and regression traps:

| Document | Read when working on… |
|---|---|
| [`docs/internals/development.md`](docs/internals/development.md) | `rbuild` caveats, `--profile ci`, test strategy, known local failures, releasing details, Windows `tray/`, Client SDKs (`clients/`), `admin/` & `doc/` Soli apps |
| [`docs/internals/storage-engines.md`](docs/internals/storage-engines.md) | Keyspaces (`KsCf`/`KsDbExt`), `storage::kv` (solistore; a RocksDB directory is refused), runtime/tuning env vars, backups & log replay, Arrow/Parquet export, `holds_documents_only` batch updates |
| [`docs/internals/transactions.md`](docs/internals/transactions.md) | `repeatable_read`/`serializable` read tracking & validation, staged write overlays, group commits (`solidb-commit`) |
| [`docs/internals/query-execution.md`](docs/internals/query-execution.md) | SDBQL, parse cache, index counts, raw rows (zero-decode reads), raw writes (zero-decode writes), pipeline shortcuts & parallel scans, graph traversals & `storage/kept.rs` |
| [`docs/internals/constraints-and-counters.md`](docs/internals/constraints-and-counters.md) | Field rules, foreign keys (gates, cascades, replication, deferred loads), gapless counter fields (`WalSync::settle`, node ownership/handover) |
| [`docs/internals/vector-indexes.md`](docs/internals/vector-indexes.md) | HNSW graph, V4/V5/V6 persistence formats, scalar/PQ/binary quantization, multivector MaxSim, filtered graph walks |
| [`docs/internals/column-blocks.md`](docs/internals/column-blocks.md) | Time-series column blocks, `solidb-seal`, UUIDv7 frontier, block-pruned scans, unindexed byte-level `TypedFilters` |
| [`docs/internals/columnar.md`](docs/internals/columnar.md) | Columnar collections, partial block decoding & memory budget, SDBQL fold/aggregates/nulls, columnar indexes & background builds, schema changes, retention, row policies, tags/branches, sharded columnar |
| [`docs/internals/replication-and-sync.md`](docs/internals/replication-and-sync.md) | Deferred sync log, `SOLIDB_CLUSTER_SCHEME`, `upsert_replicated` origin stamps, full sync & per-origin snapshot floors |
| [`docs/internals/security.md`](docs/internals/security.md) | Fail-closed security env vars, resource bounds (Sept 2026 audit), three tiers of protected collections & `WriteActor` |

## Mandatory Workflows

### Releasing

When bumping the version, update all three in the same commit (enforced by `scripts/check_docs_sync.sh` and the `docs-sync` CI job):

1. `version` in `Cargo.toml` and `Cargo.lock` (`cargo update -p solidb --offline`).
2. `doc/app/views/shared/_version_pill.html.slv` (`<span class="ver-pill">vX.Y.Z</span>`) — never hardcode pills in other views.
3. Add the version section in `doc/app/views/docs/changelog.html.slv` (moving *Unreleased* entries into it) and ensure `CHANGELOG.md` has the matching section.

Tag releases as annotated tags (`git tag -a vX.Y.Z`) — CI's `release` job triggers on `refs/tags/v*`. See `docs/internals/development.md` for full release details.

### Keep the Claude skills in step

`~/.claude/skills/solidb/` (`SKILL.md` + `references/sdbql.md`, `api.md`, `from-soli.md`) teaches agents to write SDBQL and call this server, and `~/.claude/skills/soli-lang/` covers the Soli side. Every claim in them was observed on a running server, with the version noted. Any change to SDBQL syntax or semantics, a builtin function, index or planner behavior, the query cache, cursors, transactions, an HTTP endpoint, auth, or a CLI tool MUST be checked against the solidb skill in the same change: grep the skill for the feature, then fix, add or delete the entry. **A fix that removes a trap the skill warns about (e.g. UPSERT on non-key fields, FILTER swallowing errors, index SORT dropping rows) means deleting that warning** and bumping the version the skill says it was observed on. Verify edited examples with the skill's curl helper against a throwaway database. The skills live outside the repo, so say in the commit message which entries were updated, or that none needed to be.

The solidb skill is also shipped to every new Soli app: `soli new` and `soli update docs` write a copy into `.claude/skills/solidb/`. That copy is embedded in the `soli` binary from the Soli repository (`src/scaffold/templates/skills/solidb/`) and is written only by its `scripts/sync-solidb-skill.sh`. After editing the skill, run that script there and commit the result, or apps keep being created with the older text; `scripts/sync-solidb-skill.sh --check` says when the copy has drifted.

### Which documentation is authoritative

`doc/` (the Soli app) is the live documentation site and is the one to update for user-facing changes. The SDBQL reference under `/docs/sdbql` is data, not views: one TOML file per function in `doc/data/sdbql/functions/`, one Markdown file per language page in `doc/data/sdbql/language/`, examples whose results are recorded from a running server by `doc/tools/sdbql_docs.py` and compiled into the committed `doc/data/sdbql/build/` (read `doc/data/sdbql/README.md` before editing). A new or changed builtin, aggregate or clause gets its page in the same change: `lint`, `record`, `check`, `build`; `scripts/check_docs_sync.sh` fails when the build is stale or an executor function has no page. `docs/` holds engine reference files (`SDBQL_REFERENCE.md`, `BACKUP.md`, `storage-format.md`) and contributor/agent internals (`docs/internals/`). When `doc/` and `docs/` disagree on user-facing behavior, `doc/` wins.
