# Replication, Sync Log & Distributed Cluster

## Distributed Features

- **Replication**: Master-master with eventual consistency; writes queue for offline nodes
- **Sharding**: `ShardID = hash(key) % NumShards`; configurable replication factor
- **Cluster Scripts**: `/scripts/` contains cluster testing utilities (`start_cluster.sh`, `test_cluster_full.sh`)

## The sync log is written only when something reads it (2.0.3)

Every document write appends an entry to the replication log
(`<data-dir>/sync_log`, a second storage instance): a second WAL write under a lock all
writers share, ~40% of a primary-key update. A node started without `--peer`,
and with no persisted replication history (`SyncState::has_replicated_with_peers`),
starts it *deferred* (`SyncLog::defer_until_needed`) and activates it on the
first authenticated peer sync connection or offline-sync session/pull —
before serving anything from it. Activation is persisted (`_meta:active` in
the log DB), so a node that has ever had a reader keeps logging across
restarts. Any new reader of the log must call `SyncLog::activate` first.
`--no-sync-log` still disables it outright.

`SOLIDB_CLUSTER_SCHEME` applies to every inter-node URL (`src/cluster/http.rs`
`peer_url`); anything but `http` means https. Build new inter-node URLs with
that helper, never `format!("http://…")`.

## A replicated document is its origin's

The replication worker and the cluster manager store a peer's document
with `Collection::upsert_replicated`, which keeps the `_rev`, `_created_at`
and `_updated_at` of the payload (`OriginStamp`, `collection/crud.rs`);
`upsert_batch` gives new ones, which is right for a client's upsert and
was wrong for a replica (the same document had a revision per node, card
#853). A new path that applies a peer's document goes through
`upsert_replicated`. Entries of two origins are still applied in arrival
order: nothing compares these dates yet.

## What a joining node replays after its full sync

A node that joins asks one peer for a full sync, then pulls every peer's
log from sequence 0. The full sync ends with `SyncMessage::FullSyncOrigins`:
how far the serving node had applied each origin's log, its own included,
taken before it read the first document. The joining node keeps it as a
floor per origin (`SyncState::raise_snapshot_floor`, persisted) and does not
apply, at or below it, an operation the snapshot reflects
(`worker::in_full_sync`): document writes, and the creation, drop or
truncate of a database, a collection, an index or a foreign key. Without it,
an insert from one peer's log brought back a document another peer had
deleted before the snapshot (card #844), and one peer's `DeleteCollection`
or `TruncateCollection` emptied a collection another had recreated or
refilled (card #853).

Blob chunks are not in a full sync and are still replayed from the logs.
Columnar collections are, when the serving node says so, under a floor of
their own (see `docs/internals/columnar.md`). A new operation that the full sync carries belongs in
`in_full_sync`, and one it does not carry must stay out of it; whatever a
skipped operation used to bring (a collection's shard configuration came
with `CreateCollection`) has to be in the full sync's own messages. `FullSyncDefinitions` and
`FullSyncOrigins` are appended to `SyncMessage` (bincode identifies variants
by position): an older requester logs an unexpected message and carries on.

## A transaction reaches a peer whole (card #1076)

Several writes stored as one (a transaction's commit, or what one delete
cascades into) are logged behind an `Operation::TransactionBegin` entry
whose payload is `{"writes": n}`, the `n` document entries right after it
(`src/server/routes.rs`, the commit observer). They are contiguous:
`SyncLog::append_batch` numbers a batch under one lock.

- **Serving a pull** (`IncrementalSyncRequest`): `complete_last_transaction`
  reads past the entry limit to the end of a transaction cut by it (up to
  `MAX_TRANSACTION_WRITES`), and a transaction goes in one batch, past the
  requester's byte budget if need be, never past `BATCH_BYTE_BUDGET`: a
  batch ends before its marker, not inside it. One too large for a frame
  goes entry by entry.
- **Applying** (`apply_in_batches`): the marker's writes, when all present,
  go through `apply_transaction` → `storage::collection::replicated::
  apply_replicated_group`: each collection's part staged into one `KvBatch`
  under the keys' locks, taken in collection-name order as a commit takes
  them, written once, then counts, vector indexes, versions and change
  events. A collection with foreign keys, counter fields, blob chunks or
  time series, the API keys (their in-memory cache), or a failed write:
  `false`, nothing written, and the entries are applied one by one as
  before. A new kind of collection with a write path of its own must be
  excluded in `joins_replicated_group`.
- Offline-sync clients never see the marker (`servable_to_sync_client`).
- `TransactionBegin` is appended to `Operation`: a node of an older build
  fails to decode a batch that holds one. Upgrade every node of a cluster
  before committing multi-write transactions on the new build.

## The writer node (cards #1074, #1075)

`ClusterManager::writer_node`: the lowest id among the members that are
`Active` or `Syncing` (a node marks itself `Syncing` for every pull, which
must not move the writer) and heard from in the last 30 s, this node
included; `None` alone.

- **Transactions** run there. `server::tx_forward::tx_writer_forward` (a
  route layer inside auth and authz) passes any request under
  `/transaction/` or carrying `X-Transaction-ID` on to the writer, with the
  caller's claims in `X-Solidb-On-Behalf-Of` (`auth::encode_on_behalf_of`),
  which `auth_middleware` honours only with the cluster secret and never
  as `cluster-internal`. A request that arrives with that header runs where
  it lands, so two nodes that disagree for a moment do not bounce it. The
  driver does the same through `driver::handlers::tx_remote` (the
  connection keeps `remote_transactions`).
- **Read your writes**: the commit answers `X-Solidb-Log-Sequence`; the
  node that passed it on waits (`ClusterManager::await_applied`, which
  sends `SyncCommand::SyncNow`) until `SyncState::applied_from(writer)`
  reaches it, up to 5 s.
- **Unique values**: `Collection::check_unique_constraints` ends with the
  engine's arbiter (`storage::unique_arbiter`, set by
  `server::unique_claims::UniqueClaims::install` when there is a keyfile).
  On the writer it holds each token for its document for a minute; on
  another node it asks the writer (`POST /_api/cluster/unique-claim`, on a
  runtime of its own so that a waiting write never starves the call), which
  runs the same check there. Replicated writes (`foreign_keys::unchecked`)
  are not arbitrated.
- Sync frames are one write (`ConnectionPool::write_message`): a separate
  5-byte header made Nagle hold the body for a delayed ACK, 40 ms each way.
