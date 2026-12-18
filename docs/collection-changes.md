# Incremental refresh with COLLECTION_CHANGES

Available since SoliDB 3.10.0. The feature is off by default. To enable it on a node, run
`solidb --change-history 10000`. Embedded applications can call
`StorageEngine::set_change_history_limit(10000)` at startup. Changing the
limit invalidates outstanding collection revisions on that engine. The
setting is independent of request metrics.

```sdbql
RETURN COLLECTION_CHANGES("orders", @savedRevision)
```

A successful response has one object like this one.

```json
{
  "revision": "new-opaque-token",
  "inserted": ["o4"],
  "updated": ["o1"],
  "deleted": ["o2"],
  "reset_required": false
}
```

The token is interchangeable with [COLLECTION_REVISION](collection-revision.md)
on the same node, database and collection. An unchanged token yields three
empty lists and a false reset flag. The lists are disjoint, unique and sorted
by key. An insert followed by deletion cancels out. A delete followed by
reinsertion of an existing document is an update. Rewriting the same data
can count as an update. This API cannot recover old field values or
intermediate states. For historical documents at two times, use
`SNAPSHOT_DIFF` on a versioned collection.

## Updating a cached result

1. Build the first result between two equal revision reads. Save each
   document's contribution by key along with the total and the token.
2. On the same node, recheck access and ask for changes since that token.
   A disabled history raises an error. On any failure, do not serve stale
   results. A true `reset_required` means the arrays are unusable. Repeat
   the full build with fresh reads.
3. For removed and updated keys subtract their saved contributions.
   Fetch inserted and updated keys using current committed reads with
   result caching disabled. Reapply all filters and add new contributions.
   An update can move a row in or out of a group.
4. Read the revision again. Publish the new result, contributions and
   returned token together only if the tokens match and the previous
   cached version is still current. Otherwise discard this attempt.
   Verify the revision and permissions again at each use.

Use a separate check for every other input, including permissions and
time-dependent filters. Multiple collections have no common snapshot.
For non-invertible aggregates such as a minimum, keep enough supporting
state or recompute affected groups. A write can race a response after
validation.

## Visibility, retention and costs

The same authorization and scope restrictions as COLLECTION_REVISION
apply, including for bound names. Transactions cannot call this function.
Staged writes and rollbacks publish nothing. The revision and the change
set are read under one local publication guard. Replicas see writes only
at local apply. Never transfer tokens between replicas. SDBQL result caching
is bypassed.

History begins when a collection is watched by a revision read. The
configured limit counts retained distinct key changes across committed
batches per watched collection. Each changed key consumes one entry per
batch. Old batches are evicted whole. A batch with more document operations
than the limit, an unrepresentable key (including keys over 1024 bytes),
a range tombstone, a policy change or uncertain I/O can discard history for
all affected keyspaces. An expired or invalid token, restart, checkpoint
restore or collection recreation also requires a reset. Changes do not
survive restart. No additional WAL entries are written.

With tracking enabled the engine captures keys while building batches.
For watched collections it locks keyspaces in numeric order, reads the
previous existence of each touched key, writes the batch and publishes
its history before releasing the locks. Concurrent writes to the same
watched collection serialize. Memory scales with watched collections,
the configured limit, key lengths and concurrent batches. A lookup walks
the retained suffix and groups k events for u unique keys in
O(k log(u + 1)) time. Large deltas can block writers and exceed the
intermediate row budget. Use a conservative retention limit.

With tracking disabled, writers still check the configuration. They
allocate no history, copy no keys for the journal and perform no extra
document lookups. The existing shared publication guards remain in use.

## Verification

```sh
cargo test --locked --profile ci -p solidb-kv --lib revisions
cargo test --locked --profile ci -p solidb-sdbql --test collection_changes -- --include-ignored --nocapture --test-threads=1
python3 -B benchmarks/collection_changes.py /path/to/previous target/ci/solidb
```

The KV tests cover prebuilt and appended batches, concurrent writers with
opposite keyspace order, unsynced publication and ambiguous failure.
SDBQL tests cover authorization, cache exclusion, net changes, transaction
commit and rollback, bulk insertion, local replication apply, expiry,
truncate, recreation and restart. Distributed failover and production
contention were not measured.

## Local measurements

Ryzen 7 255, SoliStore, optimized CI builds. The HTTP comparison uses
a previous local 3.9.1 build and the candidate on separate temporary
databases. Each collection is watched before timing. The HTTP benchmark
rotates request order for three warm-ups and 21 samples with result caching
disabled. Times below are microseconds per document, median / p95.
The limit when enabled is 10,000.

| Workload | Previous build | History off | History on |
| --- | ---: | ---: | ---: |
| HTTP single insert | 328.47 / 512.11 | 315.13 / 494.81 | 274.15 / 400.41 |
| HTTP 500 inserts per request | 5.70 / 6.31 | 5.67 / 6.29 | 5.81 / 6.88 |
| Direct insert, groups of 500 | — | 3.78 / 3.97 | 4.41 / 4.99 |

Single-request latencies include scheduling and transport noise. The
direct test repeated with history off after the enabled run measured
3.84 / 4.13 µs. History adds about 0.6 µs per direct insert here. The
measurements do not guarantee zero overhead under production contention.

On a separate 400,000-document fixture, the server returned three changed
keys (one insert, one update, one delete) in 11.28 / 18.34 µs of engine
time. All 21 measured requests reported zero document visits and no result
cache hits, even when the client requested caching. Refreshing affected
documents and recomputing application totals are separate costs.

Run the reference example against a server started with history enabled.
