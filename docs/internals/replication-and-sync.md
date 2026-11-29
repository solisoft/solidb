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
