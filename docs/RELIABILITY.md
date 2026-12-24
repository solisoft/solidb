# Reliability, Guarantees & Known Limits

This page gives engineers and CTOs a direct, factual view of what SoliDB guarantees, how those guarantees are tested in this repository, and where the hard boundaries are.

## Guarantees & Boundaries

| Area | Guarantee | Known limit / boundary |
| --- | --- | --- |
| **Storage engine** | Pure-Rust `solistore` engine with WAL and automatic crash recovery. All collections share one keyspace. | RocksDB directories from 2.x are refused at startup; migrate with `solidb-migrate-engine` from 2.16 before upgrading to 3.x. |
| **Transactions** | Single-node ACID transactions via `X-Transaction-ID` (`repeatable_read` / `serializable` tracking & validation). | **No distributed transaction spans shards or nodes.** |
| **Replication & sharding** | Peer-to-peer replication with HLC ordering, deferred sync log, configurable shard count, and auto-rebalancing. | Compare `COLLECTION_REVISIONS` tokens on the same node. Verify cluster topologies against your failure-domain requirements. |
| **Backups** | Logical dumps via `solidb-dump` / `solidb-restore` (JSON) including multivector/embedding settings and materialized view indexes. | Logical dumps capture **current columnar rows only**. Use a physical backup to preserve columnar tags, branches, and historical snapshots. |
| **SQL & SDBQL** | SQL-to-SDBQL translator and SDBQL query engine with AST-aware parse cache and `EXPLAIN ANALYZE` / `EXPLAIN ADVISOR`. | Numeric coercion for `LIKE` differs between SoliDB and SQLite. |
| **Scripting** | Optional Lua 5.4 runtime behind `--features lua` (off by default). | Can be skipped at runtime with `--no-lua` / `SOLIDB_NO_LUA=1`. |
| **Windows installer** | Installs service (`solidb-service`), tray app (`solidb-tray.exe`), and CLI tools. | Installer is currently unsigned (SmartScreen prompt); `--daemon` is Unix-only; `.admin_password` inherits default ACLs. |

## Independent Verification in This Repository

Everything listed below can be inspected and run directly from a checkout:

### 1. Fault-Injection & Consistency Harness (`faults/`)
- [`faults/ci.sh`](../faults/ci.sh) — automated crash, corruption, and isolation checks.
- [`faults/elle.sh`](../faults/elle.sh) — Elle-style transactional consistency verification.
- [`faults/power.sh`](../faults/power.sh) — simulated power-loss durability checks.
- Note: a physical power cut on real hardware remains outside automated CI evidence.

### 2. Fuzz Testing (`fuzz/fuzz_targets/`)
Nine `libFuzzer` targets continuously exercise untrusted input boundaries:
- `sdbql_lex`, `sdbql_parse`, `sdbql_exec`
- `json_functions`, `sql_translate`
- `index_codec`, `stored_bytes`
- `restore_jsonl_line`, `driver_command_decode`

### 3. Integrity Review Matrix
See [`docs/internals/integrity-matrix.md`](internals/integrity-matrix.md) for the full cross-component review log and reproducible check scripts:
- `scripts/check_integrity_matrix.sh`
- `scripts/check_cluster_compose.sh`
- `scripts/check_shard_results.py --seed <N>`
- `scripts/check_docs_sync.sh` (verifies `Cargo.toml`, changelog, and compiled SDBQL reference stay in sync)

### 4. Executable Documentation
The SDBQL function reference in `doc/data/sdbql/functions/` is compiled and checked with `doc/tools/sdbql_docs.py` (`lint`, `record`, `check`, `build`). Every executor builtin must have a matching reference page, enforced by `scripts/check_docs_sync.sh`.

### 5. Supply-Chain & CI Gates
- Code quality: `cargo fmt -- --check` and `cargo clippy -- -D warnings`.
- Security & dependency audits: [`deny.toml`](../deny.toml), [`.github/workflows/audit.yml`](../.github/workflows/audit.yml), and [`.github/workflows/client-audit.yml`](../.github/workflows/client-audit.yml).
- Nightly suites: [`.github/workflows/nightly.yml`](../.github/workflows/nightly.yml).

## No Lock-In / Exit Strategy

Your data is never trapped in a proprietary format:
- **Full logical export**: `solidb-dump --all-databases -o backup.json` (or per database / collection via `-d` / `-c`).
- **Restore anywhere**: `solidb-restore` reloads the JSON dump into a fresh SoliDB instance.
- **Query-level export**: SDBQL provides `TO_CSV` and JSON output over the standard HTTP API and official SDKs (Rust, JS/TS, Python, Go, PHP, Ruby, Elixir).

## Reporting Issues

- Security vulnerabilities: see [`SECURITY.md`](../SECURITY.md).
- Bugs & regressions: open an issue with your SoliDB version, OS, minimal reproduction, and relevant `EXPLAIN ANALYZE` output or logs.
