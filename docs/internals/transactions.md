# Transactions, Isolation & Group Commit

## Reads a transaction has checked at commit (2.9.4)

At `repeatable_read` and `serializable` (`IsolationLevel::tracks_reads`) a
transaction's queries read through a tracked `Collection` handle
(`QueryExecutor::get_collection` → `ReadSet::track`), and the keyspace layer
records what passes (`storage/keyspace.rs`, `ReadTracker`): a `get` /
`multi_get` of a `doc:` key is a point read (key and revision, or absent);
an iterator, `for_each_ks`, split points, or a `get` of any other data key
marks the collection as read by range; metadata prefixes (`idx_meta:` …) are
ignored. `StorageEngine::commit_transaction` checks it
(`Collection::validate_reads`): point reads against the stored revision,
under the same key locks as the writes; a ranged collection against its
keyspace's write generation (`KsState`, bumped by
`Collection::invalidate_cached_queries`), holding that keyspace's commit gate
exclusively while other transaction commits hold it shared.

Rules that keep it sound:

- A read that answers from anywhere but the stored keys — a cached count, an
  in-memory index, another store — must call `Collection::note_range_read`
  (as `vector_search` and `COLLECTION_COUNT` do) or be refused with
  `QueryExecutor::refuse_untracked_read` (sharded).
- A columnar collection is read through `QueryExecutor::note_columnar_read`,
  called before the read: it marks the collection that backs it
  (`_columnar_<name>`) as read by range. Every columnar write moves that
  keyspace's write generation when it releases the shared write lock
  (`ColumnarCollection::wrote_on_release`, taken at each
  `shared_write_lock` site): a new write path that takes the lock must
  take it too, and a new SDBQL read of a columnar collection must note
  itself. Columnar inserts are still outside any transaction.
- A new data key prefix is ranged by default; only add it to
  `METADATA_KEY_PREFIXES` if reading it says nothing about the documents.
- `get_collection_for_write` hands out the untracked handle on purpose: what
  a write reads on its way is checked by the commit itself, and tracking it
  would turn every insert into a range read of its collection.
- A document write that does not reach `invalidate_cached_queries` is
  invisible to the range check.

### Staged write visibility inside a transaction

At every level, the executor's point reads (`key_fast_path`, `get_visible`)
return what the transaction staged (`staged_in_transaction`), and so do its
scans: once the transaction has staged a write to a collection
(`QueryExecutor::tx_wrote`), `scan_bounded` and `get_for_source_docs` lay the
staged documents over the stored ones in key order (`overlay_staged`), and
every path that answers from an index or from the stored bytes steps aside
for that scan, at the same guards as for a row policy
(`row_policy_applies(..) || tx_wrote(..)`). A new fast path needs that guard.
The one read that does not step aside is `FILTER v._key == x` (or `_id`, or `IN` a
list):
`QueryExecutor::rows_by_key`, called from the FOR scan in `clauses.rs`, reads by
key, which returns what was staged; without it a transfer's second `UPDATE`
scanned its collection (card #861).
Not overlaid: the functions that search an index (`FULLTEXT`, vector, geo),
graph traversals over the edge index, `AS OF` scans.

## Commits written in groups (2.9.4)

`StorageEngine::prepare_commit` does everything a commit does before its
write (locks, read checks, staging into the batch) and returns a
`PreparedCommit` that owns what it holds: key and unique-value locks, and the
commit gates as `HeldCommitGate` values rather than guards, so that it can
cross threads (`parking_lot`'s `send_guard` feature is on for the same
reason). `commit_transaction` writes it in place. `commit_transaction_grouped`
hands it to the `solidb-commit` thread (`storage/group_commit.rs`), which
merges the batches of every commit waiting (`KvBatch::append`), writes once,
then finishes each commit and wakes its connection.

Rules that keep it sound:

- What a prepared commit holds is released by the commit thread, never by the
  waiting task: a task needs a free worker to be polled, and a worker blocked
  on a key a suspended task held would wait for ever.
- A commit is visible, and its locks free, only after its group's write
  returned: nothing is acknowledged or readable before its fsync.
- The driver takes this path only under load (`commits_in_groups`, the same
  signal as `off_the_worker`): at one client the commit in place is 14 µs
  shorter than any hand-off.
- It relies on `SOLIDB_IO_POLL_INTERVAL` being low: once commits stop putting
  threads to sleep, workers stay busy and, at tokio's default, read arriving
  requests only every 61 tasks.

See also `SOLIDB_TX_LOCK_WAIT_MS`, `SOLIDB_TX_GROUP_COMMIT`, and
`SOLIDB_IO_POLL_INTERVAL` in `docs/internals/storage-engines.md`.

## Transactions and recreated collections

A staged document mutation pins the original keyspace in a ReadSet. Lower isolation levels keep these identities separate from their query reads. Both direct and grouped commit compare the pinned state with the resolved collection before publishing the batch. This relies on the distinct keyspace IDs of the shared layout.

## Lua transactions read their own writes

Lua collection handles resolve the live transaction before each get. The same get_tx_view path as the document API checks the pending operation list before reading storage.

## Transactional document reads

A shared transaction lock alone cannot detect an ordinary document write. After consulting staged operations, get_tx_view reads through the transaction tracker. The point check compares the stored revision or absence at commit. Read Committed retains its existing behavior.

### Reproducing the December 2026 failover measurements

Build the CI-profile server and release fault harness. Use an unused loopback
port range and a fresh directory. The run used development sources after
3.7.0. See the transactions page under Writer failover tests for results.

```sh
out=$(mktemp -d)
faults/target/release/solidb-faults cluster --engine solistore \
  --scenarios writer-crash,writer-cut,writer-freeze --nodes 3 --clients 4 \
  --warmup-secs 3 --settle-secs 5 --port 21783 --seed 123 \
  --bin target/ci/solidb --data "$out/nodes" --out "$out/report.jsonl"
```

The ledger check permits an unanswered transfer to be present or absent.
The HTTP reconciliation test uses a stable operation key and a lost reply.
It covers one writer. The cluster run checks confirmed transfers after
election, without replaying uncertain operations.
