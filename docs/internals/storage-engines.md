# Storage Engines, Keyspaces, Backups & Batch Writes

## Keyspaces: how collections are stored (2.0)

Up to 1.3, one collection was one RocksDB column family, and every
`create_cf`/`drop_cf` rewrote *and fsynced* the whole OPTIONS file — a cost
proportional to the instance's **total** collection count (≈0.2 s per create at
1,232 collections). Since 2.0 all collections share the `__keyspaces__` column
family, each under a fixed 8-byte prefix: database id then collection id, both
big-endian `u32`, allocated in `_meta` and never reused. Creating a collection
is one `_meta` write; dropping one is a registry delete plus one `DeleteRange`;
dropping a database is one `DeleteRange` over its id range. None of them touch
the column-family map. Full layout: `docs/storage-format.md`.

Rules for code that touches storage:

- Collection code reaches RocksDB only through its `Keyspace`
  (`coll.ks.handle(&db)` → `KsCf`) and the `*_ks` methods of `KsDbExt` /
  `KsBatchExt`. Key builders stay *logical*; the prefix is added and stripped
  there, and every iterator is bounded to the keyspace. A raw `*_cf` call does
  not accept a `KsCf`, so a missed site fails to compile — keep it that way.
- Existence is the `_meta` registry (`collection_registry::keyspace_of`), not
  `cf_handle(name)`. A dropped keyspace's handles all report
  `CollectionNotFound` (shared dead flag), never the next incarnation's data.
- 1.x collections are migrated automatically at the first 2.x start
  (`storage/keyspace_migration.rs`, resumable; `--migrate-only` runs it and
  exits). One that fails stays *legacy* — its own column family, empty prefix —
  and is served as before until the next start retries it.
- Nothing under a keyspace prefix names its database, so renaming a database
  (`StorageEngine::rename_database`, card #1334) is one `_meta` batch moving
  `db:{name}`, `dbid:{name}` and every `coll:{name}:…` record; the id
  counters (`ks:next_coll:{id}`) are keyed by id and stay. Keep it that way: a
  new `_meta` key or global cache keyed by *database name* must be moved or
  evicted there too (today: the engine's `databases` / `collections` caches,
  the query cache and the foreign-key links). A database still holding a
  legacy column family (named after it) is refused. Grants in `_system`
  are moved by the HTTP handler, which logs them as ordinary updates; the
  catalog change replicates as `Operation::RenameDatabase`.

### Storage & Runtime Tuning Variables

| Variable | Default | Effect |
|---|---|---|
| `SOLIDB_AUTO_CREATE_COLLECTIONS` | on | Writing a document to an unknown collection creates it. Set to `0` to get `CollectionNotFound` instead, for an instance whose schema is managed elsewhere. |
| `SOLIDB_KS_GC_DELAY_SECS` | 10 | Delay before a dropped keyspace's range is compacted (its space reclaimed). |
| `SOLIDB_LEGACY_COLLECTION_CFS` | off | Create new collections as 1.x column families and skip the migration. For tests of the legacy path only. |
| `SOLIDB_MIGRATION_SKIP_SPACE_CHECK` | off | Start the migration even when free disk is below 1.2 × the largest collection + 1 GiB. |
| `SOLIDB_CF_REUSE_GRACE_SECS` | 300 | Legacy collections only: grace before an emptied 1.x column family is dropped. |
| `SOLIDB_BLOCK_CACHE` | 40% of (memory − 1 GiB), ≥ 64 MiB, prod / 128MB `--dev` | Block cache of either engine (`--block-cache`). "Memory" is the tightest cgroup `memory.max` on the process's cgroup path, else the host's total (`storage/memory_limit.rs`); 512MB when neither can be read. The startup log names the basis; `/metrics` has `solidb_block_cache_capacity_bytes`. |
| `SOLIDB_QUERY_CACHE_MB` | 128 | What the query result cache may hold, approximately (`storage/query_cache.rs`, `heap_bytes`); `0` turns it off. One result may take an eighth of it. Over it, expired results go first, then the oldest until half is free; expired ones are also freed every 30 s (`routes.rs`), since `get` only skips them. The entry count (1,000) alone let results with embeddings, 28 MB each, reach tens of GB. `/metrics` has `solidb_query_cache_bytes`. |
| `SOLIDB_TX_LOCK_WAIT_MS` | 500 | How long a transaction waits for a document lock another transaction holds before it is refused with a conflict (`transaction/lock_manager.rs`). `0`: refused at once, the behaviour up to 2.9.3. A deadlock (two transactions waiting for each other) is refused at once whatever the value. Once a waiter has waited a quarter of it, transactions that arrive queue behind it instead of taking a free lock (`OVERTAKING_ENDS`): before that they may overtake, so that a release is not always handed to a sleeping thread. The wait runs under `block_in_place`, so only on the multi-threaded runtime: a `#[tokio::test]` without `flavor = "multi_thread"` never waits. Transactions at `repeatable_read` / `serializable` do not wait for a write lock. |
| `SOLIDB_TX_GROUP_COMMIT` | on | Under load (when a driver commit would leave its async worker) and on an engine that merges batches (solistore), a driver commit is prepared on its connection and written by the commit thread with every other commit waiting, as one batch and one fsync (`storage/group_commit.rs`). `0`: each commit writes its own batch from its own thread, as up to 2.9.3. HTTP commits and RocksDB are not concerned. |
| `SOLIDB_IO_POLL_INTERVAL` | 4 | Tasks a busy async worker runs between two looks at the sockets (tokio's `event_interval`, whose own default is 61). Set in `main.rs`; applies to every transport. Lower reads arriving requests sooner under load (grouped commits need it: 56,000 transfers/s at 61, 75,600 at 4) and lengthens the p99 of reads at 32 clients. |
| `SOLIDB_WORKER_THREADS` | unset: one per CPU (tokio's default) | Async worker threads (`main.rs`). With as many workers as CPUs and fewer busy connections, workers park between requests and each request pays a wake-up. Measured on 8 hardware threads, 8 against 6 workers: at 8 clients, single inserts 219,000 → 275,000/s; at 32 clients, point reads 822,000 → 717,000/s and index reads 17% down. A setting for few, busy connections, not a default. |
| `SOLIDB_SCAN_THREADS` | the CPUs the process may use (cgroup `cpu.max`, else `available_parallelism`) | Threads a full-scan `COLLECT` may split into, and a process-wide cap on scan threads (`execution/scan_threads.rs`). `1` turns parallel scans off. Only engines with snapshots run them, which both have (solistore since 0.3); a collection under 65,536 documents stays on one thread. |
| `SOLIDB_MAX_TOTAL_WAL_SIZE` | 2GB prod / 256MB `--dev` | Total WAL budget. This is a **flush trigger**, not a disk cap. Lowering it to save disk is a false economy — it produces thousands of tiny SSTs. Bound memory with `--memtable-budget`. |

A driver connection answered within 40 µs waits that long for its next
request without letting its worker park (`driver/handlers/mod.rs`,
`stay_awake_for_request`), while the connections active lately are no more
than the workers (`transaction::connections_are_few`, the same count as
`off_the_worker`). It yields, which looks at the sockets; it must never
spin without yielding, and never when connections outnumber workers:
there a worker has requests waiting and the yield only delays them.

Per-collection `disk_usage` of a shared collection is RocksDB's approximate
size of its key range (flushed data only; memtable and SST count read 0).
`/metrics` carries `solidb_keyspace_creates_total`,
`solidb_keyspace_drops_total` and `solidb_keyspace_gc_compactions_total`;
`solidb_cf_ops_total` now counts only legacy column-family drops.

## Storage engine: `storage::kv` (solistore; RocksDB removed after 3.3.0)

All storage goes through `storage::kv::Kv` (aliased `RocksDb` for
history): RocksDB's method names, SoliDB's own types (`KvCf`, `KvBatch`,
`KvIter`, `KvError`). The engine is solistore (github.com/solisoft/solistore,
pure Rust), the Cargo feature `engine-solistore`, on by default; a build
without it stops at a `compile_error!`. Each engine method still matches on
`Engine`, which has the one variant: the `_ => unreachable!` arms and the
never-built `Unused` variants that carry a lifetime are what is left of the
second engine, and can go with a later cleanup.

RocksDB, the engine of 2.x directories, was an optional feature from 3.0
and was removed after 3.3.0, with `rust-rocksdb`, `solidb-migrate-engine`,
the `test-rocksdb` CI job and the RocksDB fault runs. `select.rs` still
recognises a RocksDB directory (marked `rocksdb` in its `ENGINE` file, or
unmarked with RocksDB's `OPTIONS-*` files) and refuses it with the way to
convert it, changing nothing: the `solidb-migrate-engine` of 3.3 or earlier,
built with `--features engine-solistore,engine-rocksdb`. The 1.x
column-family code (`pending_drops`, `cf_ops`, the keyspace migration) is
still compiled.

A data directory is opened only if its `ENGINE` file says `solistore`, or if
it is new; anything else is refused rather than guessed at.

| Variable | Default | Effect |
|---|---|---|
| `SOLIDB_ENGINE` | `solistore` | Only `solistore` (or unset) is accepted; `rocksdb` is refused with why. |
| `SOLIDB_DURABILITY` | eventual | `full` fsyncs every commit (concurrent commits share it); eventual fsyncs in the background. `sync` writes (transaction commits) always wait. |
| `SOLIDB_DURABILITY_INTERVAL_MS` | 100 | The eventual mode's fsync interval, i.e. what a power loss can lose. |

## Backups & Exports

Two backup mechanisms, and they are not interchangeable:

- **Physical** — `POST /_api/backup` (admin) takes a checkpoint of the
  *whole instance* via `StorageEngine::create_checkpoint`. Near-instant,
  hard-linked, point-in-time consistent across collections. Restore by pointing
  a server at the directory. All databases share one storage instance, so there
  is no per-database checkpoint.
- **Logical** — `solidb-dump` / `solidb-restore`. Per-database or per-collection,
  portable JSONL, but several times the on-disk size and much slower to restore.
  Use it to move data between versions or to edit a dump.

Because a checkpoint hard-links SSTs on the same filesystem, it is not
protection against losing that filesystem — copy it elsewhere.

**Parquet and Arrow exports** (`storage/arrow_export.rs`, feature
`export-arrow`, on by default; card #980) are for reading data elsewhere,
not for backups: nothing reads them back into SoliDB. A document
collection is read twice (types, then rows); a new kind of field value
that `Seen::note` does not know becomes JSON text. The HTTP side writes on
a blocking thread into a channel (`ChannelWriter`), so a response holds a
batch and a megabyte, never the export.

**To an instant after a checkpoint** (card #852): the replication log is the
history. `SOLIDB_SYNC_LOG_KEEP_SECS` keeps it (written from the start, and
not pruned younger than that: `log::keep_secs`, `worker::prune_sync_log`);
a checkpoint records where the log stood (`SYNC_LOG_POSITION`, written by
the handler, read *before* the checkpoint is taken); `POST /_api/backup/log`
writes the entries after a sequence to an archive (`SyncLog::archive_after`);
and `solidb --replay-log <archive> [--replay-until <instant>] [--replay-only]`
on a copy of the checkpoint replays them (`replay_archive` in `main.rs`,
`SyncWorker::replay`) through the path that applies a peer's entries, then
renames the position file. So: whatever the replication log does not carry
is not restored (sharded collections, writes made while the log was
deferred), and a write path that does not log is a hole in a restore as it
is in a cluster.

## Batch updates of a collection that holds documents alone

`Collection::write_existing_batch` (behind `update_batch`,
`update_batch_guarded` and `replace_batch`) does not build the documents'
values, runs no check and writes no entry beside the documents when
`holds_documents_only` says there is nothing to maintain: no index of any
kind, no counter, no foreign key on either side, no history, no vector
index, no subscriber, no schema, not an edge or blob collection
(`write_documents_only`). Anything new that has to read a document when it
is updated — a kind of index, a constraint, something kept per document —
must be added to `holds_documents_only`, or a batch of two documents or
more will not maintain it. `sdbql_language_features_tests` runs the same
statements on such a collection and on one with an index.

With something to maintain, the batch's checks and index entries read each
document's stored attributes (`Document::data`, through
`PendingUpdate::old_view` / `new_view`) and not its whole value, unless
the collection has a schema, keeps versions, or has an index of any kind on
an attribute the server keeps (`indexes_read_system_fields`: `_key`, `_id`,
`_rev`, `_created_at`, `_updated_at`, which are not among the stored
attributes). Something new that reads one of those five from the value it
is handed at an update has to be added to that condition; the same test
runs its statements on a third collection, `whole`, that takes the other
way. `compute_index_entries_for_update` writes nothing for an index whose
values did not change: a repair that counts on an update rewriting an
entry has to call for it.
