# Fault tests

What SoliDB keeps when it is killed in the middle of writing, and what its
transactions actually do. Bonfire card #792.

The harness starts a real `solidb` binary on a data directory of its own,
writes to it, kills it with `SIGKILL` (no shutdown path runs), starts it
again on the same directory and checks what is there. It is a workspace of
its own, like `benchmarks/compare`, and is not part of the server's build.

```bash
cd faults && cargo build --release
B=target/release/solidb-faults
$B crash --bin /path/to/solidb --engine solistore --durability full --cycles 20 --out crash.jsonl
$B probe-client-tx --bin /path/to/solidb
```

`--data DIR` (deleted first) and `--port N` (default 6900) place the server.
Its output is appended to `DIR.server.log`.

## The short pass, and CI

`faults/ci.sh <solidb> [<solidb-faults>] [<output dir>]` runs four kill
cycles on solistore `eventual` and on solistore `full`, then
five seconds of the isolation workload on each path (`cursor`, `sdbql` at
`read_committed` and `serializable`, and `doc`; RocksDB's runs went with
the engine after 3.3.0): 45
seconds on a workstation. It exits 1 when a run finds a violation or an
anomaly, or does not complete, and keeps that run's report, history and
server log. `FAULTS_SEED` repeats a run; `FAULTS_CYCLES` and `FAULTS_SECS`
lengthen it. `FAULTS_CLUSTER=1` adds the cluster scenarios
(about ten minutes; see `cluster` below), `FAULTS_SHARDS=1` the shard ones
(about five minutes; see `shards`).

The `faults` job of `.github/workflows/ci.yml` runs it on every push, on a
server built from that commit, and gates a release. The runs of
"Results" below are longer and made by hand, as is Elle's cycle search,
which needs a JVM.

## `crash`

Each cycle starts the server, runs the writers for a random 0.5 to 4 seconds
(`--min-ms`, `--max-ms`, `--seed`), kills the server while they write,
restarts it and checks everything every cycle so far has written.

**Writers:**
- **Transactions** (`--tx-writers`, 4), over the HTTP transaction API. Each
  one inserts three documents into `txdocs` and sets its writer's counter in
  `counters` to its sequence number, then commits. `--tx-isolation` picks the
  level: `read_committed` (the default) fsyncs the commit, `read_uncommitted`
  does not.
- **Single inserts** (`--single-writers`, 4), over the driver, outside any
  transaction, `--single-rate` per second each (2,000), into `singles`. That
  collection has a persistent index on `client` and a unique index on `uid`.

Each writer is sequential and stops at its first error. The harness records
how far it was acknowledged, and which request was in flight at the kill.

**Checks after each restart:**

| What | Holds when |
|---|---|
| Atomicity of a transaction | Each transaction present has all three of its documents. |
| Atomicity across collections | A writer's counter equals the last of its transactions present. |
| No holes | What survives of a writer is exactly its first *n* requests, for transactions and inserts alike. |
| Durability | Every acknowledged transaction and insert is present. `SOLIDB_DURABILITY=eventual` only allows a loss on a power failure, and this is a process kill. |
| Nothing invented | Nothing is present beyond what was sent or in flight. |
| Refusals | A request the server refused is absent. |
| Persistent index | The keys the index on `client` finds for a writer are exactly the documents in its key range; the index on `tx` finds three documents for a transaction present and none for the next one. |
| Unique index | It finds a sample of documents, nothing for the next sequence number, and refuses a second document with an existing `uid`. |
| Counts | `COLLECT WITH COUNT` equals the documents the writers' key ranges hold. |

Documents are read by key range (`d._key >= @lo AND d._key < @hi`), from the
document store; indexes are only ever compared with that.

**Output:** one JSON line per cycle, with what was acknowledged and in
flight, what is present, the restart time and every violation. The exit
status is 1 when there is one.

## Results

`results/2026-11-09/`: the published v2.9.0 binary on rocky-build2, 20 cycles
per configuration, `--seed 7`, one JSON line per cycle.

| Configuration | Transactions acknowledged | Inserts acknowledged | In flight at the kills | Violations |
|---|---|---|---|---|
| RocksDB, commit fsynced (`read_committed`) | 360,672 | 306,340 | 110 | 0 |
| RocksDB, commit not fsynced (`read_uncommitted`) | 422,581 | 306,350 | 100 | 0 |
| solistore `eventual`, commit fsynced | 391,162 | 306,211 | 115 | 0 |
| solistore `eventual`, commit not fsynced | 459,572 | 306,283 | 100 | 0 |
| solistore `full` | 369,109 | 306,364 | 114 | 0 |

A process kill lost nothing acknowledged on either engine, in either
durability mode, and left no transaction half applied. The requests in flight
landed or not, never partly.

## `isolation`

Concurrent transactions of reads and appends on a few hot lists, recorded
as a history in Elle's list-append format (`--history`), then checked for
what needs no cycle search:

| Anomaly | Meaning |
|---|---|
| `lost-append` | an append whose transaction committed is not in the final list |
| `aborted-read` | a value whose transaction failed is read, or kept |
| `incompatible-order` | two reads of a list where neither is a prefix of the other |
| `duplicate-elements`, `garbage-read` | a value twice in one read, or never appended |
| `internal` | a read after the transaction's own append does not end with it |

`--mode` picks the path: `doc` (HTTP transaction, documents read with `GET`
and written with `PUT` by key), `sdbql` (HTTP transaction, `FOR d … UPDATE d
WITH {vals: PUSH(d.vals, @v)}` through `…/query`) or `cursor` (the same
statement through `/cursor`, no transaction). `--keys` lists are in use at a
time; each is retired after `--max-writes` appends (32), as Jepsen does, so
the history stays small enough for Elle (`elle-cli --model list-append`),
which finds the cycles (G0, G1c, G2, write skew).

`results/2026-11-09/isolation/`: 10 clients, 8 active keys, 10 s, seed 11,
the published v2.9.0 binary (`solidb-*`) and a build of `main` with the fix
for card #796 (`solidb-guard-*`).

| Path | v2.9.0: committed appends lost | Fixed | Fixed: refused instead |
|---|---|---|---|
| `cursor` (no transaction) | 24,785 of 405,507 | 0 | — |
| `sdbql`, `read_committed` | 8,207 of 126,137 | 0 | 8,984 transactions (stale write) |
| `sdbql`, `serializable` | 8,112 of 125,047 | 0 | 8,844 transactions (stale write) |
| `doc`, `serializable` | 0 | 0 | — (about 70% of transactions refused on lock conflicts, both versions) |

The `internal` anomalies of the `sdbql` path (about 7,700 per run) are the
documented behaviour: a query in a transaction reads committed data, not the
transaction's own writes.

### The driver path (card #1180)

`--mode driver` runs the `sdbql` statements as queries inside transactions
of the MessagePack driver (`begin_transaction`, `commit`, one connection a
transaction). On a build of main, 2026-12-04, 8 s with 10 clients and 8
keys: serializable 11,058 committed and 13,753 refused (lock conflicts,
reads changed since, stale writes), repeatable_read 16,943 and
read_committed 40,004 committed, no anomaly at any level; a query sees its
transaction's own appends. The short pass (`ci.sh`) runs it at
serializable, and `elle.sh` checks its serializable and repeatable_read
histories each night.

### Elle

Every night (`.github/workflows/nightly.yml`, job `elle`; card #1180),
`faults/elle.sh` records a history for each path and level that promises
serializability — `sdbql` at `serializable` and `repeatable_read`, `doc` at
`serializable`, `cursor` — and has elle-cli 0.1.11 check it with
`-c serializable`; a `read_committed` history checked the same way is the
control, which Elle must find invalid. A failed check keeps its history and
Elle's output in the `elle-out` artifact, and the night opens an issue. By
hand: `faults/elle.sh BIN HARNESS JAR OUT` (`ELLE_SECS`, `ELLE_HEAP`).

The same histories through Elle's list-append checker (elle-cli 0.1.11,
`-c serializable`, run on 2026-11-10 in an `eclipse-temurin:21-jdk`
container; the JRE image lacks the `jdk.random` module and graphviz is absent,
hence `-b 0`):

```bash
java -Xmx40g -jar elle-cli-0.1.11-standalone.jar -m list-append -f json -v json \
  -c serializable -b 0 -d out/NAME NAME.history.json
```

Counts per anomaly, and the weakest models Elle rules out (`not`), are in
`results/2026-11-09/isolation/elle-summary.json`. On v2.9.0's `sdbql` runs
the cycle search timed out on about 100 components, so its counts are lower
bounds; the fixed runs had no timeout.

| Path | v2.9.0 | Fixed (#796) |
|---|---|---|
| `cursor` (no transaction) | not read committed: 1,509 `incompatible-order` (the lost appends) | **valid** |
| `doc`, `serializable` | **valid** | **valid** |
| `sdbql`, `read_committed` | not even read uncommitted: G0 504, G1c 1, lost-update 100, G-single 813, G2 262 | not cursor stability nor read atomic: lost-update 85, G-single 4,512, G2 3,541 |
| `sdbql`, `serializable` | not even read uncommitted: G0 560, G1c 1, lost-update 79, G-single 826, G2 235 | the same as `read_committed`: lost-update 88, G-single 4,512, G2 3,393 |

What it means:
- **Documents by key in a transaction** (`doc`: two-phase locks, no wait) are
  serializable in these histories, on both versions.
- **The #796 guard removed the dirty writes** (G0, G1c): the fixed `sdbql`
  path is read committed. It is no more than that, at any level:
  - a query in a transaction reads committed data without a lock, so the same
    key read twice in one transaction can return two values (G-single);
  - the guard checks the revision the `UPDATE` itself read, not one an
    earlier statement of the transaction read, so read-then-update is a lost
    update in Elle's sense (no append is lost: `PUSH` reads the latest list);
  - keys that are only read are never validated at commit (G2, write skew).
- `internal` stays the documented read-your-own-writes gap.

### After card #802 (2026-11-10)

`results/2026-11-10/isolation/`: a build of `main` with the read checks of
card #802, `--mode sdbql`, 10 clients, 8 active keys, 30 s, seed 11, run on a
16-core workstation; Elle as above.

| Level | Committed | Refused | Harness anomalies | Elle `-c serializable` |
|---|---|---|---|---|
| `serializable` | 215,631 | 248,356 | none | **valid** |
| `repeatable_read` | 184,666 | 213,246 | none | **valid** |
| `read_committed` | 264,470 | 166,646 | none | G-single 10,429, G2 5,856, lost-update 181, internal 4,760 |

At the two upper levels a transaction's reads are recorded and checked at
commit (`docs/transactions` on the site). The refusals are locks held by a
writer (about 70%), a read that changed (about 29%) and stale writes.
`read_committed` no longer shows the harness's own `internal` anomaly: a
query now reads by key what its transaction staged. Elle's `internal` there
is a key read twice at two versions.

### With locks that wait (2026-11-10, after 2.9.3)

A build of `main` whose transactions wait for a document lock (500 ms at
most; a deadlock is refused at once) and, at `read_committed`, evaluate an
`UPDATE` again on the current document once they hold it. Same workload,
15 s, same workstation.

| Mode, level | Committed | Refused | Harness anomalies | Elle `-c serializable` |
|---|---|---|---|---|
| `sdbql`, `serializable` | 107,295 | 122,316 | none | **valid** |
| `sdbql`, `repeatable_read` | 109,863 | 125,012 | none | **valid** |
| `doc`, `serializable` | 89,684 | 124,878 | none | **valid** |
| `sdbql`, `read_committed` | 144,008 | 3,426 | none | not run (the level allows anomalies) |

At `read_committed` 2.3% of the transactions are refused, all of them
deadlocks, where 39% were. The two upper levels do not wait for a write
lock, so their refusals are as before. In `doc` mode nearly every refusal
is two transactions that read a key and then both want to write it.

## `probe-client-tx`

Checks what the Rust client's transaction calls do against a real server: a
write between `begin_transaction` and `rollback`, and `begin_transaction` /
`commit` on a pool of four connections. Card #793 has what it found on
2.9.0.

## `cluster`

Failures and recoveries of a three-node cluster under load (`cluster.rs`).
Each scenario starts a fresh cluster of real processes on one host (ports
`--port`+1 to +3, every node given the others as `--peer`, one keyfile),
runs the load, injects the failure, restores the node, lets the load run on
(`--settle-secs`, 20), then stops it and checks every node.

```bash
$B cluster --bin /path/to/solidb --engine solistore --scenarios all --out cluster.jsonl
```

**Load**, sent to every node in turn, as clients behind a load balancer
that does not know a node is down:
- **transfers** (`--clients`, 6, and one more that stays on each node): a `serializable` transaction reads two
  of 20 accounts, moves an amount between them and records it in `ledger`;
- **events**: one writer per node inserts documents with a unique `uid`;
- **claims**: every 25 ms, each node's client inserts a user with the email
  of that slot into `users` (unique index on `email`): three nodes race for
  every value;
- **hot documents**: every 7 ms, each node's client replaces one of ten
  documents of `hot`, outside any transaction: the three nodes overwrite
  the same documents at once. Each replace drops a field of the one before.

**Scenarios:**

| Name | Failure | Recovery |
|---|---|---|
| `baseline` | none: the yardstick of the checks | — |
| `replica-crash` | SIGKILL of n3 | restarted after 10 s |
| `writer-crash` | SIGKILL of n1, the writer node | restarted after 45 s |
| `writer-freeze` | SIGSTOP of n1 for 45 s: a paused VM, a stalled disk | SIGCONT |
| `cluster-crash` | SIGKILL of the three at once | all restarted |
| `disk-loss` | SIGKILL of n3, its data directory deleted | restarted empty, same node id |
| `rolling-restart` | each node in turn stopped with SIGTERM | restarted, 5 s apart |
| `partition-all` | all three relays cut for 20 s while nodes stay alive | links healed (availability bound skipped) |
| `majority-loss` | SIGKILL of the writer and one replica for 15 s (1/3 survivor) | both restarted (availability bound skipped) |

**Checks**, once the load has stopped:

| What | Holds when |
|---|---|
| Convergence | Within 120 s every node holds the same documents in the four collections, and the same `hot` documents, field for field (through 3.10.0 a replica kept the fields a replace had dropped; through 3.1.2 each node kept the version that reached it last: card #1078). |
| No money made or lost | On every node the balances sum to 20,000. |
| Atomicity, no lost update | Each balance is 1,000 plus what the ledger present moved to it, minus what it moved away. |
| Durability | Every acknowledged transfer, event and claim is present. In `disk-loss`, writes acknowledged by the lost node that had not reached another one are counted (`lost_with_disk`) instead. |
| Refusals | Nothing refused is present. An answer that never came allows either. |
| Unique values | No email is held by two users. |
| Indexes and counts | `…/index/{c}/check` finds every index consistent, and `COLLECTION_COUNT` equals the documents held. |
| Recovery | In the last half of the time after the recovery, transfers sent to every node committed, and every node accepted events. |
| Availability | Never more than 12 s without a committed transfer. |

**Output:** one JSON line per scenario: counts per outcome, refusals
grouped by message, the longest time without a committed transfer, the time
to converge, every violation. A failed scenario keeps its data directories
and server logs under `--data`.

### Results, 2026-12-01

Before: `main` at b3d528c6 (writer = lowest live id), solistore,
`--seed 1`, workstation; `writer-*` failed n1, the writer then.

| Scenario | Transfers committed | Violations | What broke |
|---|---|---|---|
| `baseline` | 22,442 | 0 | — |
| `replica-crash` | 4,929 | 13 | balances against the ledger; 80 emails held twice; n1 and n3 never converge |
| `writer-crash` | 28,482 | 9 | balances against the ledger; 79 emails held twice |
| `writer-freeze` | 6,381 | 14 | two writers: sums of 20,246 / 19,162 / 18,855 on the three nodes, never converge; 801 emails held twice |
| `cluster-crash` | 22,254 | 12 | balances (sum 19,985); 82 emails held twice |
| `disk-loss` | 12,009 | 4 | what n3 wrote after its restart never reaches n1 and n2; n1 and n2 disagree on what n3 wrote before |
| `rolling-restart` | 30,662 | 20 | balances (sum 20,155); 175 emails held twice; `COLLECTION_COUNT` behind the documents on every node |

Cards #1079 (a restarting node believes it is alone), #1080 (the writer
takes over again before catching up), #1081 (two writers after a freeze),
#1082 (a node rebuilt after a disk loss is no longer replicated), #1083
(replication is not transitive), #1084 (`COLLECTION_COUNT` behind after a
clean restart); #1078 (writes applied in arrival order) shows in
`replica-crash` and `writer-freeze`.

After: the elected writer (lease from a majority, sticky, catches up
before it writes), commits acknowledged by a majority and fenced when no
majority had them (#1086), relayed replication, new logs numbered from the
clock, dead nodes still pulled from, empty nodes refusing writes until
their first full sync, counts that survive a write during shutdown. The
scenarios fail the writer `begin` names. `--seed 5` and `--seed 7`, all
seven: **0 violations**.

| Scenario | Transfers committed (seed 5 / 7) | Longest without a commit (seed 5 / 7) |
|---|---|---|
| `baseline` | 22,704 / 22,234 | 0.0 / 0.0 s |
| `replica-crash` | 18,648 / 5,778 | 2.0 / 0.5 s |
| `writer-crash` | 23,539 / 23,499 | 16.4 / 16.9 s |
| `writer-freeze` | 15,374 / 15,585 | 40.0 / 30.1 s |
| `cluster-crash` | 12,833 / 13,479 | 8.3 / 8.3 s |
| `disk-loss` | 17,292 / 18,206 | 2.5 / 2.5 s |
| `rolling-restart` | 19,632 / 21,196 | 4.0 / 4.0 s |

On the way, the runs found two more failures, fixed in the same change: a
node taken for dead was dropped from the replication peers (a paused node
dropped both others when it woke, and the cluster split for good), and a
node rebuilt from an empty directory took a write before its unique index
had arrived (an email held twice).

Availability since (card #1088), `--seed 5`, longest time without a
committed transfer: `writer-crash` 4.1 s (16.4 before), `writer-freeze`
8.6 s (40.0), `cluster-crash` 7.1 s, `rolling-restart` 4.6 s. A new writer
no longer waits its full catch-up for entries its peers skip on purpose,
two candidates of one term no longer hold each other back, and a paused
peer no longer holds every pull of the others (each connection and page
of a pull has a budget, and a silent or stalled peer is left out).

### Network faults, 2026-12-04 (card #1181)

`writer-cut`, `replica-cut`, `slow-links` and `flapping` put a relay
(`netproxy`) in front of every node: each advertises it and knows the
others by theirs, so the harness can cut or slow what nodes send each
other while clients still reach every node. One relay per node, so a cut
is one way: nobody reaches the node, which still reaches the others.

| Scenario | Violations | Note |
|---|---|---|
| `slow-links` (150 ms a chunk, 30 s) | 0 | |
| `flapping` (a replica cut 1.5 s in 3, ten times) | 0 | |
| `replica-cut` (20 s) | 1 | 14.5 s without a committed transfer, over the 12 s bound |
| `writer-cut` (45 s) | 1 | 45.2 s without a committed transfer: no failover |

Data stayed consistent in all four. The two availability findings were
card #1231, fixed: a writer whose lease still runs refuses candidates (its
promise to itself had lapsed, and an unreachable node got its vote); a
node that still hears a live leader votes for no one else; a failed
candidacy gives its term back (an isolated node's term climbed to 62 and
dethroned the writer when the link came back); a writer whose commits no
longer reach a majority steps down. After it, all eleven scenarios pass:
`writer-cut` and `replica-cut` with 0 violations, and they are back in
`--scenarios all`.

## `shards`

Shards and their replicas through failures and placement changes
(`shards.rs`). Each scenario starts n1..n3 (and n4 for `shard-scale-out`),
creates `items` with 6 shards and 2 copies of each, puts plain writes on
it through every node (`--writers` 6, each inserting its own keys at
`v = 1` or replacing one with the next version), changes or breaks
something, lets the load run on, then gives the cluster up to two minutes
to settle and checks every node.

```bash
$B shards --bin /path/to/solidb --engine solistore --scenarios all --out shards.jsonl
```

| Scenario | What happens |
|---|---|
| `shard-baseline` | nothing: the yardstick |
| `shard-scale-out` | n4 joins, then `POST /_api/cluster/rebalance` on every node |
| `shard-primary-crash` | SIGKILL of the node holding the most primaries, restarted 40 s later |
| `shard-scale-in` | `POST /_api/cluster/remove-node` for n3, then n3 is stopped |
| `shard-reshard` | `PUT …/properties` from 6 to 8 shards |
| `shard-reshard-writer-kill` | `numShards` 6 → 8 driven from a non-writer, SIGKILL of the elected writer 300 ms in | restarted after 20 s |
| `shard-disk-loss` | SIGKILL of the node holding the most primaries, data directory wiped | restarted empty, same node id |
| `shard-blobs-chaos` | replicated and sharded RF=2 binary files (32 KiB + multi-chunk 1.2 MiB) under SIGKILL + disk wipe of n2, plus B1 reshard refusal check | restarted empty, every file verified byte-for-byte on all nodes |
| `shard-double-restart` | SIGKILL + wipe of n2, restart, then second SIGKILL 500 ms later mid-recovery | restarted again, verifies `.started_empty` persistence and zero lost keys |
| `shard-stop-rebalance` | clean SIGTERM stop of n3 while uploading 32 KiB + 1.2 MiB blobs | verifies `{n1, n2}` RF=2 placement convergence and every local blob chunk via `/_internal/blob/replicate/.../chunk/{idx}` |
| `shard-columnar-chaos` | replicated (`rep_col`) and sharded RF=2 (`sh_col`) columnar collections under SIGKILL + disk wipe of n2 | direct zero-fallback physical shard byte comparison (`X-Shard-Direct`) before any `gather()`, `COLLECT` on all 3 nodes, zero missing/duplicate rows |
| `shard-timeseries-chaos` | replicated (`rep_ts` with `column_blocks` + periodic `blocks/seal`) and sharded RF=2 (`sh_ts`, both with-`_key` and no-`_key` batches) under SIGKILL + disk wipe of n2 | preserves `type == "timeseries"` on all 3 nodes, verifies exact RF=2 holder equality on all 6 physical shards, zero missing/duplicate points |
| `shard-rich-types-chaos` | replicated `edge` collection + document collection with HNSW vector index and fulltext index under SIGKILL + disk wipe of n2 | every acked edge/doc survives on all 3 nodes, vector search (`doc_key`) and `FULLTEXT(...)` find target doc on all 3 nodes |
| `shard-sql-delete-chaos` | `POST /sql`, direct HTTP `POST`/`PUT`/`DELETE /document/...`, and concurrent `DELETE /columnar/tmp_drop_col` under SIGKILL + disk wipe of n2 | zero lost SQL inserts/updates, zero resurrected deletes, concurrent columnar drop never stalls document replication |

**Checks:** every acknowledged key is returned once by queries through
every node, at its last acknowledged version or a later one sent; each
node's count matches what it returns; every node places the shards alike
(`…/sharding`); every copy of a shard holds the same keys at the same
versions, and only keys that route to it (`seahash(key) % shards`);
writes through every node succeed after the change; paging a cursor over
the whole collection returns as many rows as `LENGTH` counts. The
collection is read back in slices that fit one batch, because of that
last failure.

### Results, 2026-12-01

`main` at 28220400, solistore, `--seed 1`. Every scenario fails, the
baseline included:

| Scenario | Violations | What broke |
|---|---|---|
| `shard-baseline` | 12 | every shard's replica lacks 83–99 keys and holds 66–98 at an older version; each node misses ~170 acknowledged keys and returns ~160 stale ones |
| `shard-scale-out` | 14 | the nodes place the shards differently; n4 lacks shards it is given (404); up to 5,020 acknowledged keys unreadable |
| `shard-primary-crash` | 10 | promotions differ between nodes; 2,436–3,025 acknowledged keys unreadable; updates answer 404 |
| `shard-scale-in` | 10 | the new holder of s2 has none of its 784 documents; up to 3,355 keys unreadable |
| `shard-reshard` | 8 | 8 shards asked, 3 set (capped to the node count), answered 200; copies diverge |

Bonfire cards from this run: #1091 (a single-document write never
reaches the replicas), #1092 (adding a node and rebalancing loses data,
the nodes disagree on placement), #1093 (a primary's crash loses
acknowledged writes, each node promotes its own way), #1094 (remove-node
gives shards to a node without their data), #1095 (`numShards` 8 becomes
3 without an error), #1096 (paging a cursor over a sharded collection
loses rows).

After: a single-document write answered once every copy of its shard has
it; shard placement decided by the writer node alone, versioned and sent
to every node; new copies filled before they count; a failed primary
replaced by a replica; resharding with the collection's writes refused
meanwhile; every batch of a remote shard's sub-query read. `--seed 5`:
**0 violations** in all five.

| Scenario | Keys | Writes acknowledged / failed | Settled after |
|---|---|---|---|
| `shard-baseline` | 15,421 | 30,874 / 0 | 0.9 s |
| `shard-scale-out` | 18,311 | 36,570 / 0 | 1.2 s |
| `shard-primary-crash` | 24,911 | 46,481 / 3,441 | 1.6 s |
| `shard-scale-in` | 12,329 | 24,576 / 0 | 0.3 s |
| `shard-reshard` | 10,979 | 21,963 / 21 | 0.6 s |

The writes that fail are refused while a copy is lost and not yet
dropped (503), or while the collection is resharded (503).

## `corrupt`: damaged files (card #1179)

```
faults corrupt --bin target/release/solidb [--kinds torn-wal,flipped-wal,flipped-table|all] [--docs 3000]
```

For each kind of damage, on a fresh data directory: 3,000 documents
inserted one after the other into an indexed collection, each
acknowledged; then the server is stopped and a file damaged:

- `torn-wal`: after a SIGKILL, the log holding the documents loses up to
  200 of its last bytes, as a cut write leaves it;
- `flipped-wal`: after a SIGKILL, one byte of that log's second half is
  changed;
- `flipped-table`: after a clean stop, one byte of the largest table file
  is changed;
- `disk-full`: the server runs with files capped at 2 MB (`ulimit -f 2048`,
  `SIGXFSZ` ignored, through `Server::wrap`), so its writes fail as on a
  full disk while a client goes on inserting; then it runs again without
  the cap. Every acknowledged insert must be there, exactly as written; a
  refused one may be there or not, exact if there; the index whole.

The server must start again after a damaged log, serve the documents
written before the damage (a prefix of the insertions, each exactly as
written), find its index whole and take writes. A damaged table may keep
it from starting if it says so; if it starts, each document it serves is
the one written, and a read may fail. It never panics. Each kind prints
one JSON line: the logs, the damage, documents present, lost and failing.

### Results, 2026-12-04

| Damage | Lost | Reads failing | Verdict |
|---|---|---|---|
| `torn-wal` (166 bytes) | 1 (the last) | 0 | prefix kept, index whole |
| `flipped-wal` (byte 717,150 of 1,161,898) | 1,153 (all after the record) | 0 | prefix kept, index whole, writes taken |
| `flipped-table` (byte 471,315 of a 612 KB table) | 14 | 14 (checksum) | no value served wrong |
| `disk-full` (2 MB cap) | 0 of 2,708 acknowledged | 0 | the 200 inserts past the cap refused with `I/O error: File too large`, none present after; server alive; index whole |

A log is read up to its first record that fails its checksum: what was
acknowledged after a damaged record is lost with it. That is the
engine's contract (a bad sector in the log is a loss, not a wrong answer).

### Migrations a node dies in, 2026-12-04 (card #1181)

`shard-reshard-kill` (6 → 8 shards) and `shard-rebalance-kill` (n4 joins,
then a rebalance) SIGKILL n2 300 ms into the migration and restart it 20 s
later; the checks are the other shard scenarios'. First run on the build
server: 0 violations each (53 s and 73 s).

## A power loss: `power.sh`

`faults/power.sh <solidb> <lazyfs directory> [<output dir>]` runs `crash`
with the server's data directory on [LazyFS](https://github.com/dsrhaslab/lazyfs),
a FUSE filesystem that keeps what is written in a cache of its own until it
is fsynced. After each SIGKILL the harness has LazyFS drop that cache
(`lazyfs::clear-cache`): what was not fsynced is gone, as after a machine
that lost power. A `kill -9` alone leaves the page cache, so it never shows
what a power loss loses. LazyFS is external code and is not in this
repository: build it (its README; `cmake` and `libfuse3`) and give the
directory holding `lazyfs` and the libraries it loads.

Three configurations (RocksDB's was dropped with the engine, after 3.3.0).
Every night (`.github/workflows/nightly.yml`, job `power`; card #1179)
LazyFS is built from a pinned commit and the pass runs. Where the mode acknowledges before its fsync, the
acknowledged writes found missing are counted (`transactions_lost`,
`singles_lost` in each cycle's stats) instead of being violations; what is
left must still be a prefix of what was sent, and every other check holds.

| Configuration | Must lose nothing |
|---|---|
| solistore, `SOLIDB_DURABILITY=full` | transactions and single inserts |
| solistore, `eventual` | transactions (their commit is fsynced); not single inserts, SDBQL statements or columnar inserts, which are fsynced within `SOLIDB_DURABILITY_INTERVAL_MS` of their answer |
| solistore, `eventual`, transactions at `read_uncommitted` | nothing |

### Results, 2026-11-18

`main` after 2.14.0 with the ENGINE marker fix below, workstation, 20
cycles, `--seed 7` (card #863):

| Configuration | Cycles | Transactions acknowledged / lost | Inserts acknowledged / lost | Outcome |
|---|---|---|---|---|
| solistore `full` | 20 | 207,636 / 0 | 306,291 / 0 | no violation |
| solistore `eventual` | 20 | 217,425 / 0 | 306,257 / 31 | no violation |
| solistore `eventual`, `read_uncommitted` | 4 | 48,508 / 2,286 | 59,231 / 2,616 | **did not restart** at cycle 3: `corruption: bad table footer`, then `_admins` read as empty (card #971) |
| RocksDB `eventual` | 7 | 56,800 / 0 | 87,252 / 6 | **did not restart** at cycle 6: `CURRENT file does not end with newline` (card #972) |

What it found first, in every configuration: the `ENGINE` file that names a
data directory's engine was written without an fsync, after the engine had
created its files. A power loss soon after a directory was made left it
empty, and no start could open the directory. It is now written before the
engine opens, to a file of its own that is fsynced and renamed into place
(`storage/kv/select.rs`), and an empty one is read as absent.

Nothing showed half a transaction or an index that disagrees with the
documents in the cycles that restarted. Lost acknowledged writes are a tail,
never a hole.

In #792.

## `zones`: documents kept in their zone (card #1130)

```
faults zones --bin target/release/solidb [--scenarios a,b|all] [--writers N] [--seed N]
```

Five processes: n1 and n2 in zone `eu`, n3 and n4 in `us`, n5 in
`witness` (no value maps to it: it votes, never holds a zoned document).
`people` is zoned by `country` (FR, DE in `eu`; US, CA in `us`), 4 shards,
2 copies. Six writers insert and replace people through every live node in
turn, as a load balancer that knows nothing of zones; every document
carries its country's marker (`RESIDENCY-FR-<seed>`).

| Name | Failure |
|---|---|
| `zone-baseline` | none |
| `zone-node-crash` | SIGKILL of n2 (eu), restarted after 20 s |
| `zone-loss` | SIGKILL of n3 and n4 (all of `us`), restarted after 30 s |

**Checks**: every node reports one placement, with each shard's copies in
its zone; each node's physical shards hold only its zone's documents (the
witness none); the copies of a shard agree; every acknowledged document is
read through every node at its version; in `zone-loss`, `eu` writes go on
in the second half of the outage and no `us` write is acknowledged; and no
node's data files hold another zone's marker (the node's own markers must
be found, or the note says the search was blind).

The first run found two leaks, both fixed with the feature: the
coordinator logged a shard's updates in the sync log, which every node
stored (`sync_log/*.wal` of every node held every country), and a node
restarting asked a full sync that sent it every shard's documents.
