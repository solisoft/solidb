# COLLECTION_REVISION

```sdbql
RETURN COLLECTION_REVISION("remediation_actions")
```

Supply one unqualified collection name in the current database, either a
string literal or a string expression such as `@collection`. The answer is
an opaque string. Compare only for equality. Never infer ordering, write
counts, a date or replication progress from it. Queries using this function
bypass the SDBQL result cache, including literal calls inside subqueries.

## Safely serving a persistent aggregate

1. On one node, read r1 for each input collection. Compute from current
   committed documents on that node, with the result cache disabled. Start a
   fresh read after r1. Avoid pre-existing cursors, snapshots, cached counts
   and asynchronously maintained projections.
2. Read r2 for each input on the same node. Discard the result on any error
   or difference. Otherwise store the aggregate and its tokens together.
   Include the database, filters, aggregate version and access scope in its
   identity. Keep published aggregates outside the input collections.
3. On every use, load the candidate, check current permissions and compare
   all its tokens with fresh reads. Fail closed on errors or missing tokens.
   If a write follows r2, this check rejects the old publication once the
   change is visible. The check itself observes one instant. A later write
   can race delivery to the client.

For example, with arrays of required and currently allowed scope IDs
supplied by trusted application code, compare the first result element
with the stored token and require the second to be true.

```sdbql
RETURN [COLLECTION_REVISION("remediation_actions"), @required ALL IN @allowed]
```

The token covers documents in that collection only. Independently validate
changes to roles, scope membership and any other dependencies. A revision
is no substitute for authorization. An empty required array satisfies ALL.

## Scope and concurrency

* Use the database-scoped executor outside transactions. Authenticated
  principals need read capability. Credential collections are refused.
  A non-admin subject to a row policy receives an error to avoid leaking
  hidden writes. This applies after resolving the name, including binds.
  As elsewhere in the embedded engine, an executor without a principal
  is trusted. Always attach the caller's principal for untrusted queries.
  The extra capability check can deny a custom HTTP role that grants
  database read but does not populate the executor's `can_read` flag.
* Supported targets are shared-layout, unsharded document and edge
  collections. Legacy, blob, columnar and logical sharded targets are
  unsupported. No distributed snapshot or cross-node freshness guarantee.
  A replica changes its token at local apply, potentially long after an
  origin acknowledged a write. Use an authoritative node for read-after-write.
* A batch records the physical keyspace IDs touched by document puts,
  deletes and range tombstones. KV publication covers API and SDBQL writes,
  transaction commits, bulk and raw imports, truncate, logical restore and
  replication apply. Multiple changes can produce a single transition.
  Staging and rollback publish nothing. Range maintenance, policy or shard
  configuration changes, identical rewrites and ambiguous I/O failures
  can invalidate conservatively. This tracks visible document storage,
  independently of durability and subsequent in-memory bookkeeping.
* Publication holds a shared guard per watched keyspace from before the
  store call through generation advancement. Reading the token takes that
  guard exclusively, including catalog and policy rechecks. A first read
  registers under an exclusive registry lock. Concurrent commits may group.
  Neither a scan nor opening a collection handle is needed. The work is
  expected O(1) in document count with a fixed number of metadata lookups.
  Lock waits and storage latency have no fixed upper bound.
* A fresh random UUIDv4 per observed keyspace on each engine opening and
  a non-wrapping counter prevent reuse subject to UUID collision probability.
  Checkpoint restores reopen the engine. Drop/recreate allocates a new
  keyspace. Replacing live files externally is unsupported.
* Per document key the writer checks the physical prefix. A single-keyspace
  batch records its ID inline. Publication adds a registry read lock and
  lookup, plus a shared lock and atomic increment per watched keyspace.
  Memory grows with observed keyspaces and the distinct IDs in a batch.
  Cross-keyspace range drops take the registry exclusively and visit the
  watchers. There are no extra WAL records or persistent revision writes.

## Verification and timings

```sh
cargo test --profile ci -p solidb-kv -p solidb-storage -p solidb-sdbql --lib
cargo test --profile ci -p solidb-sdbql --test collection_revision -- --include-ignored --nocapture --test-threads=1
cargo test --profile ci --test sdbql -- query_cache_invalidation_tests
```

Tests cover a paused publication, appended batches and unsynced writes,
an update between two partial reads, database and session isolation, CRUD,
SDBQL, bulk and raw insert, transaction staging, rollback and commit,
replication apply, truncate, recreation, restart, checkpoint restore,
permissions and cursor caching. Replication is exercised at local apply.
A live multi-node failover and the Tenacy screens have not been benchmarked.

Ryzen 7 255, CI profile, default local storage settings, no result cache.
One warm-up and 21 samples. Median and nearest-rank p95 are samples 11
and 20 in ascending order. For microsecond timings each sample averages
1,000 operations. The combined query uses individual executions with
prebound arrays, a viewer principal and the [reversed string workload](quantified-in.md).

| Operation | Median | p95 |
|---|---:|---:|
| Single insert before this change | 4.159 µs | 5.095 µs |
| Single insert before first revision read | 4.066 µs | 4.990 µs |
| Single insert after first revision read | 4.130 µs | 4.969 µs |
| Revision at 44,000 documents | 2.430 µs | 2.888 µs |
| Revision at 408,000 documents | 2.591 µs | 3.223 µs |
| Revision plus ALL IN, 408,000 documents and 42,260 IDs | 12.44 ms | 14.03 ms |

The baseline used the same first insert loop on the previous KV code.
The observed tracked versus untracked difference was 0.064 µs per insert
in one run. Small differences are within run-to-run noise. These synthetic
measurements exclude network, request decoding, authentication, fetching
permissions and computing or fetching the aggregate.

With [optional change history](collection-changes.md), the same token can
also identify keys to refresh. Enabling history serializes publications
on watched keyspaces and adds reads of the previous document state.
