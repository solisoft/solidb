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
`upsert_replicated`.

A peer's copy replaces the stored document only if it is newer
(`OriginStamp::newer_than`: `_updated_at`, then `_rev`); an older one is
skipped, in `upsert_batch_as` and in `stage_replicated` alike, so the
nodes converge whatever order two origins' writes reach them (card
#1078). For that to pick the later write, every local write stamps
`Document::after(previous)`: now, or a microsecond after the version it
replaces when this node's clock is behind (`Document::update`, the
replace paths, `patch_document`, the raw update in `raw_insert.rs`). A
new write path that renews `_updated_at` must do the same. A payload
without `_updated_at` is applied as before. Deletes carry no time and
are still applied in arrival order (no tombstones).

## Materialized views

Upgrade all peers before using the appended log operations. A publication carries the definition and rows together. Deletion checks the view identity and removes both the catalog row and the backing in a local atomic batch. Keyspace IDs are local to each node. A full sync sends the catalog first, validates the source identity and binds the definition to the receiver’s own keyspace. A namesake collection must never be adopted. Existing views collect a full replacement before changing their rows.

Offline sessions retain a pending page boundary until the applied vector covers the offered vector. An empty filtered page can advance immediately. A WebSocket peer interruption requires a fresh subscription and snapshot.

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

`ClusterManager::writer()` → `cluster::election::Writer`: `Alone` (a
cluster of one), `Unknown` (no writer right now: wait, answer 503), or
`Node(id)`. The writer is elected (cards #1079–#1081, found by
`faults cluster`):

- **Lease from a majority.** `server::writer_election` runs
  `ClusterManager::election_tick` every `TICK` (500 ms), over
  `POST /_api/cluster/writer-lease` (cluster secret only). A voter grants
  one candidate per term and *promises* (`PROMISE`, 4 s) not to grant
  another; the leader renews every tick and counts its lease (`LEASE`,
  2 s) from the moment it *asked*, so it expires before any voter is free.
  The cluster's size is the members, the persisted sync peers and the
  `--peer` count (`set_configured_peers`), whichever is larger: a node
  started with peers is never `Alone`.
- **Sticky.** A follower campaigns only once its promise has run out and
  the leader has been silent for `DEAD` (3 s), after `RANK_DELAY` per live
  node with a lower id. A node grants nothing for `PROMISE` after it
  starts (it may have promised before it restarted). A returning node with
  a lower id does not take the place back.
- **Catch-up.** Votes carry the voter's `applied_positions()` (its
  `origin_sequences`, and its own log's `own_sequence` under its own id).
  The new leader is `Unknown` until it has applied that much from every
  origin (sending `SyncNow` meanwhile), at most `CATCH_UP` (15 s).
- **Checked at the commit.** `writer_election::ensure_writer` runs in
  `commit_transaction`, in the driver's local commit, in `unique_claim`,
  and for a request passed on with `X-Solidb-On-Behalf-Of` (which is
  never passed on again: a node that is not the writer answers 503).
  A writer paused past its lease commits nothing when it wakes.

- **Acknowledged by a majority** (card #1086). After a commit the writer
  waits (`writer_election::await_majority`, 5 s, then 504) until
  ⌊N/2⌋ peers have asked for entries past it (`SyncState::
  sent_sequences`, recorded on each `IncrementalSyncRequest`), asking
  them to pull now (`POST /_api/cluster/sync-now`, every 20 ms while it
  waits). A puller asks once more after any non-empty batch, so the ack
  comes without waiting for its next tick.
- **Fences.** The writer stamps its term on every commit's
  `TransactionBegin` (`{"writes": n, "term": t}`, one write included;
  `protocol::transaction_term`). A writer elected after another adds a
  `Fence {origin, term, through}` (through = the most its voters had of
  that origin) and every renewal carries the fences. `apply_in_batches`
  skips a commit of the fenced origin and term past `through`, and does
  not apply a term-stamped commit before it has heard a renewal
  (`knows_fences`, so a restarted node cannot apply one it should skip).
  The fenced node itself reads back, from the writer, every document its
  set-aside commits wrote (`take_back_fenced`, under the writer's origin
  lock) and stores it without logging. Six rules hold this together:
  - The term is the one the lease was **checked** for
    (`writer_election::writer_term`), carried by the commit
    (`commit_transaction_under`, `PreparedCommit::term`) to the log. Never
    read it again after the write: a writer paused in between has none left,
    and a commit logged without a term cannot be fenced. The others applied
    it, dropped its older updates, kept its inserts, and a transfer was half
    there.
  - A commit logged after its term was lost is looked for again
    (`note_late_commit`): the fence may have been taken back before it.
  - What is restored replaces the set-aside revisions whatever their time
    (`Collection::restore_replicated`); `upsert_replicated` keeps the newer
    of two versions, and that is usually the one set aside. Only those
    revisions: a later write to the same key stays (`remove_set_aside`). A
    document that fails holds back no other, and the fence is gone through
    again 10 s later.
  - Read the end of the log with `SyncLog::tail`. `get_entries_after`
    answers one run, and on a reopened log that is the oldest entries: the
    set-aside commits, at the other end, were never found after a restart.
  - The commit and the log are two stores, written one after the other. The
    commit's batch records in `_meta` that it is not logged yet
    (`unlogged_commit:<id>`, `PreparedCommit::commit_under`), and the record
    goes once it is. At start, `routes::log_unlogged_commits` logs what a
    killed process left, before the node takes part in an election. The
    marker's `commit` field in the log tells the ones logged already. That is
    for the transactions of a cluster's writer; a write outside one has its
    own record, below.
  - **A write outside a transaction** (card #1399) has the same gap, seconds
    wide for a bulk insert: a node killed in it kept the documents alone.
    `storage::unlogged`: the batch storing the documents puts a `_meta`
    record `unlogged_write:<id>` (log sequence, collection, keys), only
    while the calling thread holds a `Watch` (`SyncLog::watch`, or
    `watch_log` in the handlers and the driver). `SyncLog::append` frees the
    thread's records; the next noted batch, or a 5 s tick, deletes them.
    At start `routes::log_unlogged_writes` logs what is recorded and not in
    the log after that sequence: the document as stored now, or its delete.
    - A write path that logs after storing takes the watch **before** it
      stores, on the thread that stores; a new path in `crud.rs` calls
      `unlogged::note` on its batch. Forgetting either is silent:
      `tests/cluster/unlogged_write_tests.rs` stops each path in the gap.
    - An append for something else on that thread goes under
      `Unrelated::begin()` (the cascade observer), or it frees the record.
    - Not covered: truncate, DDL and blob metadata.
  - A pull past a commit does not prove the peer kept it. `await_majority`
    answers 504 unless the lease still holds for the commit's term.
- **A renewal elects nobody.** Its answers are dropped once the node no
  longer leads or has stepped down (`Election::on_answers`).
- **A replicated document is whole.** With its origin's `_rev`, it replaces
  the body (`Document::take_body`); merged, it kept the fields the origin
  had removed, under the origin's own revision. Without a `_rev` it is
  still merged.
- **Electorate.** `ClusterManager::known_nodes` keeps every node ever
  seen with its API address; a node taken for dead leaves the members,
  not this, and only `forget_node` (the remove-node API) shrinks it. The
  sync worker no longer drops a dead node's sync peer either.
- **Joining.** A node whose log is new (`number_from_if_new`) and that
  has peers refuses client writes under `/_api/database/` with 503
  (`writer_election::joining_guard`) until its first full sync is done
  (or no seed answered, or 120 s): a full sync sends a collection's
  indexes after its documents.

Writes outside transactions are taken by any node.

- **Transactions** run there. `server::tx_forward::tx_writer_forward` (a
  route layer inside auth and authz) passes any request under
  `/transaction/` or carrying `X-Transaction-ID` on to the writer, with the
  caller's claims in `X-Solidb-On-Behalf-Of` (`auth::encode_on_behalf_of`),
  which `auth_middleware` honours only with the cluster secret and never
  as `cluster-internal`. A request that arrives with that header runs where
  it lands, so two nodes that disagree for a moment do not bounce it. The
  driver does the same through `driver::handlers::tx_remote` (the
  connection keeps `remote_transactions`).
- **Read your writes**: the commit answers `X-Solidb-Log-Sequence` (the
  writer's `SyncLog::own_sequence`); the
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

## Writes relayed by every node (card #1083)

A node pulled each origin's writes from that origin only: a write that had
reached one survivor and not another never reached the second once its
node was lost. Now `SyncWorker::relay` appends every entry of another
origin it accepts to its own log, with `node_id` = the origin and
`origin_sequence` = the origin's number (`SOLIDB_RELAY_REPLICATION=0`
turns it off). A node's own entries are numbered apart (`SyncLog::own`,
persisted under `_meta:own`, outside the entry prefix), contiguously, so
that `accept_pulled` can take another origin's entry from a peer only when
it is the next one this node lacks (`applied_from`, or the snapshot floor,
plus one): a peer's copy that starts after a gap would otherwise mark the
gap as applied. Entries from the peer itself are taken as before, and this
node's own entries coming back are left out. Everything this node's
commit, election and full sync say about its own log uses `own_sequence`,
never the log position (`current_sequence`), which pull cursors and
pruning keep using.

## A new log numbers from the clock (card #1082)

A node started empty under a node id its peers know would number its new
log from 1, below what they had applied of its old one: they skipped every
new entry. `main` calls `SyncLog::number_from_if_new(now in µs)`: a log
that has never held an entry starts its log position and own numbering
there, above any log the node had before.

## Shard placement and replication (cards #1091–#1096)

Found by `faults shards`. The rules:

- **A write reaches every copy before it is answered.**
  `ShardCoordinator::replicate_if_primary` runs after every write to a
  shard's copy on its primary (the coordinator's local branch, and the
  document handlers' path for a physical `<coll>_s<n>` reached with
  `X-Shard-Direct`): `POST …/document/<coll>_s<n>/_replicate`
  (`[{key, doc|null}]`, stored with `upsert_replicated`, the primary's
  `_rev` kept) to every holder, `syncing` ones included, with
  `X-Shard-Table-Version`. One that fails makes the write answer 503.
  `check_primary` refuses a passed-on write on a node the published table
  does not make primary; `accept_replication` refuses a sender whose table
  is older, or a shard this node does not hold in the same version.
  That refusal is a 409: the primary then pulls the published tables and
  sends the write again to the new table's holders (three tries), instead
  of leaving a copy without a write its primary holds (a write made during
  a `remove-node` left the two copies of a shard apart for good). The
  second send is harmless where the first landed: the copy is not newer
  than the stored one, so it is skipped (card #1078).
- **One placement authority**: the elected writer
  (`coordinator/authority.rs`, `is_placement_authority`). `ShardTable`
  carries `version`, `syncing` and `frozen` (JSON, serde defaults). The
  authority bumps the version at each change (`publish_table`) and sends
  tables to every known node (`POST /_api/cluster/shard-tables`); it pulls
  them first at every tick (`GET` on the same route) in case another node
  holds a newer one. `adopt_table` takes only a newer version. In a
  cluster, `get_shard_table` never recomputes a cached table, and
  `promote_replica` does nothing: promotions are the authority's.
- **`placement_tick`** (every 5 s, `main.rs`; also on a dead node):
  drops holders not heard from in 10 s (promoting the first replica in a
  primary's place), adds a replica where copies are missing, and sends
  the tables again.
- **Moves copy before they switch** (`move_to`): the nodes a shard gains
  are published as `syncing` (they receive every write; a node newly
  syncing truncates its stale copy on adoption), filled from the primary
  (`POST /_api/cluster/shard-copy` → `copy_shard_in`: newer versions
  replace older ones, documents the source no longer has are deleted
  unless written here since the copy began), then the target is
  published. `rebalance` and `remove-node` on
  another node are passed to the authority; `decommission` keeps a
  removed node out of placement.
- **Copies that missed writes are refilled** (card #1240): a replica
  back within the 10 s is never dropped, so nothing filled it. A primary
  notes each copy a passed-on write did not reach (`missed`, in memory)
  and, every healing tick (`catch_up_missed`, on every node), has it
  refilled from itself once it answers. Once per process start, as each
  shard's table becomes known, a node refills its own replica copies
  from their primary and queues its replicas for refill when it is the
  primary (`refill_own_replicas`): the primary may have restarted, or
  run 3.3.0, which answered writes its replicas did not all take. A
  refill reads the whole shard from the primary.
- **Reshard** (`reshard_as_authority`): `frozen` published (the six
  write paths answer 503), every document read from each shard's
  primary, the new table published (each node drops its copies of that
  collection: `reset_local_shards`, only from a published table), every
  document stored on its new shard's holders, `frozen` cleared.
- **Cleanup** removes a local `<coll>_s<n>` only when a published table
  (version ≥ 1) says this node does not hold it.
- A scatter-gather sub-query follows every batch (`fetch_all_rows`): it
  read the first 1,000 rows of each remote shard.

## A paused peer holds nothing (card #1088)

`faults cluster` writer-freeze: a writer replaced after a pause left the
cluster without commits for 30–40 s. Three causes, three fixes:

- **Election.** A candidate's promise to itself kept it from standing
  again, and from voting for another's higher term, for 4 s after a split
  vote. A promise to oneself now binds only a node that leads (its own
  vote is part of its lease); one to another node binds as before.
- **Catch-up.** A pulled entry skipped on purpose (a node-local
  collection, a shard's copy, what the full sync held) did not advance its
  origin's applied position, and a new writer waited its full 15 s for a
  head it already had. Every accepted entry advances it now, and
  `applied_positions` counts the snapshot floors.
- **Pulls.** `sync_with_peers` pulls peers together and waited for the
  slowest: a paused peer accepts the connection and never answers, so
  every pull from the others (and a new writer's majority acks) waited for
  its read timeout. Each connection and page now has a budget
  (`PEER_PAGE_BUDGET` 3 s, `PEER_PROBE_BUDGET` 1 s for a peer that
  stalled before), a stalled peer is left out (5 s, doubling to 30 s,
  reset when it answers), and a member silent for 5 s is not pulled.

Measured (seed 5): writer-crash 16.4 → 4.1 s, writer-freeze 40.0 → 8.6 s
without a commit. The harness fails a scenario past 12 s.

## Zones (card #1130)

A node's zone is `Node.zone` (`--zone`, `SOLIDB_ZONE`), sent with the
JSON cluster messages (`JoinRequest`, `JoinResponse`) and read with
`ClusterManager::node_zones`. A collection's `ZoneRouting`
(`solidb-types/src/shard.rs`) is in its `CollectionShardConfig` (JSON on
disk, in the `CreateCollection` log entry) and in its `ShardTable`. The
sync protocol's `ShardConfig` is bincode and does **not** carry it: a full
sync keeps the zones a node already has, and `adopt_table` writes a
table's zones into the local config. Do not add the field to the bincode
message (mixed versions would stop decoding).

- Routing: `ShardRouter::route_zoned` / `ZoneRouting::shard_of_key`. The
  zone is read off the key's prefix (`FR:…`), so a key alone finds its
  shard; shards `i*k..(i+1)*k` belong to the i-th zone of `names()`
  (sorted). Every routing site that has the config or the table must use
  `route_zoned`; plain `route` is for unzoned collections only.
- Keys: `ZoneRouting::key_for` on insert (`new_document_key`),
  `check_change` on update, replace and upsert.
- Placement: `distribution::compute_zoned` places each zone's shard range
  on that zone's nodes with `compute_assignments`; `placement_tick` grows
  replicas only inside the shard's zone, and promotes only among its holders
  (already in zone). A zone with no live node keeps its shards unassigned
  (503) rather than move them out.
- Residency: a shard's document writes are not in the sync log (the
  coordinator's local update/replace/delete used to log them, and every
  node stored and relayed those entries), and a full sync sends no shard's
  documents (sender and receiver both skip `<coll>_s<n>`). The driver
  refuses document commands on a sharded collection and runs queries that
  touch one through the coordinator. `faults zones` checks the data files
  of every node for another zone's marker.
- Not done: a write sent to a node of another zone transits it in memory;
  transactions and unique-value claims go to the one cluster-wide writer;
  queries do not prune by zone.

### Catalog updates and auto-index preferences

Named graphs and search views replicate through the document log for their
catalogs. The creation record for each collection can include an explicit
autoIndex boolean. Replaying a duplicate creation leaves later preferences
alone. FullSyncAutoIndex carries the override or clears it to inherit the
local default. Upgrade all peers before using this full sync protocol.

## Enabling sharding

Rebalancing moves documents between physical shards. A local collection with existing rows cannot switch routing without a separate migration. The initial local emptiness check holds all key locks. A transaction that staged an insert before routing changed must also recheck under its write locks at commit.

## Replication test coverage

The replication test coordinates a continuous reader with the replay task. Before each group of one commit marker and two writes, the reader acknowledges a fresh query. Every sample must total 200 and the final balance must reflect the last transfer. This removes a dependency on scheduler speed without reducing concurrency or the required sample count.
