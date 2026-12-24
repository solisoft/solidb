# Production Runbook

A concise, practical checklist for operating SoliDB in production.

## 1. Pre-Production Checklist

- [ ] **Pin the version** and run on a supported release line (`3.11.x`).
- [ ] **Set `SOLIDB_ADMIN_PASSWORD`** explicitly before first boot (do not rely on the auto-generated `<data-dir>/.admin_password`).
- [ ] **Disable Lua** (`--no-lua` / `SOLIDB_NO_LUA=1`) if you do not use server-side scripts.
- [ ] **Terminate TLS** at a reverse proxy or ingress; restrict peer/replication ports to a private network.
- [ ] **Create least-privilege API keys or scoped JWTs** for application traffic.
- [ ] **Restrict `/metrics`** to your monitoring network.
- [ ] **Mount `--data-dir` on persistent SSD storage** with monitoring on free disk space and IOPS.
- [ ] **Test a backup and restore** into a disposable directory before going live.

## 2. Backup, Restore & Drill

See [`docs/BACKUP.md`](BACKUP.md) for the complete option reference.

### Logical dump (JSON)

```bash
# All databases
solidb-dump --all-databases -H 127.0.0.1 -P 6745 -o backup.json

# Single database or collection
solidb-dump -d mydb -H 127.0.0.1 -P 6745 -o mydb.json
solidb-dump -d mydb -c orders -H 127.0.0.1 -P 6745 -o orders.json
```

### Restore verification (recommended drill)

1. Start a disposable SoliDB instance on a separate port and empty `--data-dir`.
2. Restore with `solidb-restore` from your latest backup.
3. Verify collection counts and sample documents (including nested objects, Unicode strings, and indexes).
4. Record restore duration (RTO) and compare against your target.

> **Important**: logical dumps capture **current columnar rows only**. Use a physical backup of `--data-dir` (taken cleanly or from a filesystem snapshot) to preserve columnar tags, branches, and historical snapshots.

## 3. Monitoring (`/metrics` — Prometheus)

SoliDB exposes Prometheus metrics at `GET /metrics`. Key metrics currently exported by `src/server/metrics.rs`:

| Signal | Metric | What to watch |
| --- | --- | --- |
| **Availability / uptime** | `solidb_uptime_seconds`, `solidb_cluster_healthy_nodes` | Unexpected restarts or drop in healthy cluster nodes |
| **Traffic** | `solidb_http_requests_total`, `solidb_active_websockets` | Sudden spikes, drops to zero, or connection leaks |
| **CPU & memory** | `solidb_cpu_usage_percent`, `solidb_memory_used_bytes`, `solidb_memory_available_bytes` | Sustained memory pressure or shrinking available RAM |
| **Flush backlog** | `solidb_memtable_total_bytes` vs `solidb_memtable_bytes` | Growing gap indicates write flush backlog |
| **Block cache** | `solidb_block_cache_bytes`, `solidb_block_cache_capacity_bytes`, `solidb_block_cache_pinned_bytes` | Cache saturation or high pinned bytes |
| **Storage footprint** | `solidb_sst_files`, `solidb_table_readers_bytes`, `solidb_column_families` | Unbounded SST growth or reader memory |
| **Storage ops** | `solidb_cf_ops_total`, `solidb_cf_op_seconds_total` | Latency regressions per column family |
| **Replication** | `solidb_replication_lag_replicas` | Lagging replicas |
| **Scripting** | `solidb_active_scripts`, `solidb_scripts_executed_total` | Stuck or runaway Lua scripts |

## 4. Recommended Alert Conditions

- **Instance down**: target unreachable on `/metrics` for > 1 minute.
- **Cluster degraded**: `solidb_cluster_healthy_nodes` below expected node count.
- **Replication lag**: `solidb_replication_lag_replicas > 0` sustained beyond your RPO threshold.
- **Memory pressure**: `solidb_memory_available_bytes` low relative to `solidb_memory_total_bytes`.
- **Disk space**: host volume free space below 20% (compaction needs headroom).
- **Flush backlog**: persistent gap between `solidb_memtable_total_bytes` and `solidb_memtable_bytes`.

## 5. Query Diagnosis

When a query slows down:
1. Run `EXPLAIN ADVISOR <query>` to check for full scans, unindexed sorts, and large offsets without executing writes.
2. Run `EXPLAIN ANALYZE <query>` on reads to inspect row counts and operator timings.
3. For per-query counters via HTTP or the native protocol, pass `profile: "counters"` (start with `--metrics` enabled).

## 6. Upgrades & Rollback

1. Take a verified backup (`solidb-dump` and/or physical snapshot of `--data-dir`).
2. Read the release notes in `CHANGELOG.md` for storage, index, or API changes.
3. **2.x → 3.x**: RocksDB was removed after 2.x; convert existing directories with `solidb-migrate-engine` from 2.16 before starting 3.x.
4. Upgrade one node at a time in a cluster, verifying `solidb_cluster_healthy_nodes` and `solidb_replication_lag_replicas` before moving to the next.
5. Keep the previous binary and pre-upgrade backup until post-upgrade checks pass.
