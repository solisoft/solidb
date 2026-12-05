# SoliDB against PostgreSQL, MongoDB, ArangoDB and SurrealDB

The harness behind the blog post [SoliDB against PostgreSQL, MongoDB, ArangoDB and SurrealDB](https://solidb.solisoft.net/blog/solidb-against-postgresql-mongodb-arangodb-surrealdb). It sends the same documents and the same queries to each database, checks every answer against the generator, and writes what it measured as JSON.

A second harness, the bank (`bank.sh`, [below](#transactions-the-bank-banksh)), measures transactions against PostgreSQL: durable transfers, lost money, and `kill -9`.

A third harness, the graph (`graph.sh`, [below](#the-graph-graphsh)), asks traversal and shortest-path questions of SoliDB, Neo4j, Memgraph and ArangoDB. Its first full-scale results, of 2026-11-14, are [below](#results-2026-11-14); Memgraph's were measured again on 2026-11-24 with [queries of its own](#results-2026-11-24-memgraph-with-queries-of-its-own), which changed two of its rows by orders of magnitude and put it ahead on one scenario. The same day the four were run on [a graph five times larger](#results-2026-11-24-a-graph-five-times-larger).

ArcadeDB, one server for documents, a graph, time series and vectors as SoliDB is, has a configuration in each script and [a section of its own](#arcadedb-arcadedb-in-every-script), with SoliDB 2.16.0 measured beside it the same night.

## What runs

| Configuration | Image | Client |
|---|---|---|
| `solidb-solistore` | `ghcr.io/solisoft/solidb:v2.7.3`, `SOLIDB_ENGINE=solistore` | `solidb-client`, native MessagePack driver |
| `solidb` (by name only, not in `all`) | the same image on its RocksDB engine | same |
| `postgres` | `postgres:18.6`, one `jsonb` column per document | `tokio-postgres`, prepared statements |
| `postgres-typed` | same server, real columns | same |
| `mongo` | `mongo:9.0.4` | official `mongodb` crate 3.10 |
| `arango` | `arangodb/arangodb:3.12` (3.12.4-3, Community) | HTTP API through `reqwest` |
| `surreal` | `surrealdb/surrealdb:v4.0.0`, SurrealKV on disk | official `surrealdb` crate 4.0, WebSocket |

- **Pinning:** every image is pinned by digest in `run.sh`.
- **Recorded with each result:**
  - the exact `docker run` command;
  - the digest;
  - the server's version;
  - the text of every query, in `queries`.

**Durability.** No configuration fsyncs on every commit, except the `-durable` ones, which repeat the writes with that guarantee.
- `solidb-solistore-durable`: `SOLIDB_DURABILITY=full`.
- `postgres-durable`: `synchronous_commit=on`, PostgreSQL's default.
- `mongo-durable`: `{w: 1, j: true}`.
- `arango-durable`: `waitForSync`.
- `surreal-durable`: `sync=every`, SurrealDB's default.
- SoliDB on RocksDB has no per-write fsync mode, so it has no durable line.

**Foreign keys.** `solidb-solistore-fk` and `postgres-typed-fk` declare that an order's `customer_id` refers to a customer (SoliDB: `create_foreign_key`, served by `idx_customer_id`; PostgreSQL: `FOREIGN KEY (customer_id) REFERENCES customers (key) ON DELETE RESTRICT`) and run only the writes: `load`, `insert`, `update`. They are not in `all`. The line to compare each with is the same configuration without `-fk`, restricted to the same phases: `PHASES=load,insert,update ./run.sh solidb-solistore postgres-typed`. `update` changes an order's status, not its customer, so it shows what a key costs a write that does not touch the reference.

`results/2026-11-13-fk/` holds that comparison: SoliDB on a build of the `feat/foreign-keys` branch (2.9.5 plus foreign keys, `--features engine-solistore`, the manifest's release profile), PostgreSQL 18.6, the four configurations one after the other on rocky-build2 with nothing else running. Medians of three runs:

| Operations per second | `solidb-solistore` | `-fk` | `postgres-typed` | `-fk` |
|---|---|---|---|---|
| load, 8 connections | 468,173 | 437,413 | 297,445 | 223,249 |
| insert, c=1 | 41,402 | 39,402 | 33,001 | 29,087 |
| insert, c=32 | 159,927 | 150,174 | 141,266 | 104,942 |
| update, c=1 | 39,671 | 39,254 | 25,489 | 25,050 |
| update, c=32 | 177,374 | 181,767 | 103,409 | 91,273 |

The runs of `insert` at c=32 spread widely on both engines (SoliDB: 131,537 to 172,579 without the key, 124,856 to 169,197 with), falling from the first run to the third; read that line as "no difference shown". Not measured: parent deletes running beside child inserts, which is where SoliDB's per-database gate would show.

**Configuration beyond defaults:**
- **PostgreSQL:** `shared_buffers=4GB`, `effective_cache_size=12GB`, `max_connections=200`, `--shm-size 1g`.
- **ArangoDB:** told the container's memory and cores (`ARANGODB_OVERRIDE_DETECTED_*`). Without that, it sizes its caches from the host's.
- **Every other engine:** its defaults.

## Data and scenarios

**Data** (`src/data.rs`):
- 1,000,000 orders of about 500 bytes of JSON each:
  - a customer, a status, an amount, an ISO `created_at` over two years, a country;
  - three tags, three line items and an address.
- 100,000 customers.
- Indexes on `customer_id`, `created_at` and `status`, created before the load.

**Order of the run:**
1. **Load.** The first 10% of the orders come from one connection, the rest from eight, in batches of 1,000.
2. **Check.** Before anything is timed, every read is checked against the generator 50 times. A wrong answer stops the run instead of counting as a fast one.
3. **Series:**

| Scenario | What |
|---|---|
| `get` | one order by key |
| `by_customer` | every order of a customer (≈10) |
| `aggregate` | count and total amount per status, over the whole collection |
| `recent` | the 20 most recent orders in a one-day window |
| `join` | the same 20, each with its customer's name |
| `insert` | one new order |
| `update` | one order's status |

**What the client does with the rows.** In `by_customer`, `recent` and `join`, every adapter deserializes the rows into the same Rust structs (`Order`, `JoinRow` in `src/engines/mod.rs`), through the serde support its client documents:

| Engine | How |
|---|---|
| SoliDB | `query_as::<Order>` |
| PostgreSQL jsonb | `Json<Order>` |
| PostgreSQL typed | the columns, with `Json<T>` for the nested ones |
| MongoDB | a `Collection<Order>`, and `aggregate(…).with_type::<JoinRow>()` |
| ArangoDB | the cursor body as `{result: Vec<Order>}` |
| SurrealDB | `take::<Vec<Order>>` |

- **Why the same structs:** each engine pays for the same decoding, which a generic JSON tree would not give. The cost of building a `serde_json::Value` grows with every field an engine adds to a row: system fields, record ids.
- **Not decoded:** the identifier, which every engine names and types differently, is returned but skipped.
- **`get` is the exception:** it reads the whole document as `serde_json::Value` everywhere, because SoliDB's client has no typed `get`.
- **Before 2026-11-09:** the queries were decoded into `serde_json::Value` everywhere, except PostgreSQL typed, which read the columns.

**Timing and order:**
- **Concurrency:** each series runs at concurrency 1 and 32; `aggregate` runs at 1 only.
- **Duration:** 5 s of warm-up, then 3 measured runs of 20 s. The report takes the median.
- **Reads first:** every read runs before any write, so all engines read the same million documents.

**Failures.** If a series takes a database down (the container is limited to 16 GB, and is killed past it), the failure is recorded under `aborted`.
- `run.sh` records the container's state in `<config>.container.json`.
- It then restarts the database on the same data, and the harness resumes after that series.

## Running it

Linux with Docker or rootful podman. The CPU sets in `run.sh` assume 16 cores: four for the database and eight for the harness. Adjust `DB_CPUS` and `CLIENT_CPUS` to the machine (`lscpu -e=CPU,CORE`).

```sh
cargo build --release
./solidb-image.sh                       # the SoliDB image, from the release binary
./run.sh all                            # about three hours
DOCS=10000 CUSTOMERS=1000 WARM=1 SECS=2 RUNS=1 ./run.sh all   # a quick pass
python3 report.py ~/bench/results/<date>
```

With podman, set `DOCKER="sudo podman"`.

**Published results.** The blog post reports `results/2026-11-09/`:
- **The other databases:** one run of every configuration.
- **SoliDB:** the published 2.9.0 image (the digest `run.sh` pins), measured right after the release with the same harness binary.
- **`solidb-7d39337/`:** SoliDB in the same run as the others, on a build of `main` at `7d39337` before the release. It is within 5% of 2.9.0 on every series but the load of the 100,000 customers, which takes under a tenth of a second.
- **`results/2026-11-08/`:** the first run, on SoliDB 2.7.3, before the clients decoded rows into structs.

## Transactions: the bank (`bank.sh`)

A reply to the blog post asked the right question: "Speed don't matter. Correctness does. Is SoliDB ACID compliant?" The bank measures both at once against PostgreSQL. It moves money between accounts in transactions, with every commit fsynced, and checks that none appears or disappears. It also kills the database with `SIGKILL` in the middle of the transfers. The harness is `src/bank/` (`solidb-bank`), run by `bank.sh` on the same machine, limits and pinned images as the rest.

**A transfer** is one transaction:
- take 1 to 100 from a random account, only if it holds that much;
- give it to another account;
- insert a ledger row `w{worker}-{seq}`.

Every account starts at 1,000. A transfer refused by the concurrency control (a lock held, a serialization failure, a stale write) is retried with the same backoff on both databases. The first retry goes at once, then after a random wait of up to 0.2, 0.4 … 10 ms, at most 200 times.

**Series:**
- 10,000 accounts at 1 and 32 clients: little contention;
- 10 accounts at 32 clients: every transfer contends.

Each series gets 5 s of warm-up and 20 s measured, three times. The tables show the median run, with the range in parentheses.

| Configuration | Requests per transfer | How it moves money |
|---|---|---|
| `postgres-update` | 5: `BEGIN`, two `UPDATE`s, `INSERT`, `COMMIT` | READ COMMITTED. `UPDATE … SET balance = balance - $2 WHERE id = $1 AND balance >= $2`, then the credit. Both rows are updated in account order, so two transfers never deadlock. |
| `postgres-serializable` | 6 | SERIALIZABLE. Read both balances, decide in the client, write both in account order. |
| `postgres-function` | 1: `SELECT transfer(…)` | `postgres-update`'s statements in a PL/pgSQL function, one statement and its own transaction. Rows still updated in account order; a debit that finds too little money after the credit raises, which rolls the credit back. The counterpart of `run_transaction`. |
| `postgres-naive` | 6 | The same read-then-write at READ COMMITTED. It is not safe, and is here as the control: it shows the checks catch lost updates. 10 accounts only. |
| `solidb-*-query` | 5 HTTP: begin, three queries, commit | `FOR a IN accounts FILTER a._key == @k FILTER a.balance >= @x UPDATE a WITH {balance: a.balance - @x} IN accounts`, the credit the same way, `INSERT` the ledger row. |
| `solidb-*-doc` | 7 HTTP | `GET` both accounts (shared locks), `PUT` both (exclusive locks), `POST` the ledger row. |
| `solidb-main-run` | 1 over the native driver: `run_transaction` | The same three statements sent in one request: the server begins the transaction, runs them, commits. The debit and the credit are marked `require_rows`, so a debit that matches nothing rolls the transaction back. After 2.9.2, on a build of `main`. |
| `solidb-2.9.2-driver` | 5 over the native driver: begin, two queries, an insert, commit | The `query` statements (ending in `RETURN 1`, whose rows say whether the debit matched) through `solidb-client`'s MessagePack driver. Needs 2.9.2, the first version that runs a query that writes inside a driver transaction. |

**HTTP and the driver.** Up to 2.9.1 the native driver's transactions took document writes by key and read-only queries only, so a conditional debit could only go through HTTP, the API the Soli framework's model transactions also use. 2.9.2 stages a query that writes in a driver transaction, with the same lost-update guard, and the `driver` mode measures that.

**Durability.**
- **PostgreSQL:** `synchronous_commit=on`, its default.
- **SoliDB:** solistore with `SOLIDB_DURABILITY=full`.

Both fsync every commit before acknowledging it, and both let concurrent commits share an fsync.

**Checks**, after every run and after every restart:

| What | Holds when |
|---|---|
| Money | the balances add up to accounts × 1,000 |
| No overdraft | no balance is negative |
| Acknowledged transfers | each balance is 1,000 plus what the acknowledged transfers moved |
| Ledger | each balance is 1,000 plus what the stored ledger rows moved: no transfer is half applied |
| Durability | every acknowledged transfer has its ledger row, and no other row exists |
| Consistent reads | an auditor sums every balance in one statement every 10 ms while transfers run, and always sees the full total |

A transfer whose commit got no answer (the server was killed) is looked up after the restart and counted as landed or not. Either outcome is allowed.

### Results, 2026-11-09

`results/2026-11-09/bank/` (PostgreSQL 18.6; SoliDB 2.9.0 and 2.9.1) and `results/2026-11-09/bank-2.9.2/` (SoliDB 2.9.2), all on the published images. `bank-driver/` is the same driver mode on a build of `main` before the 2.9.2 release, within 2% of it. `bank-run/` is a build of `main` after 2.9.2, with `run_transaction` and the driver changes listed below, not yet released.

| Configuration | Accounts | Clients | Transfers/s | p50 | p99 | Conflicts per commit | DB CPU per commit | Checks | Audits off |
|---|---:|---:|---:|---:|---:|---:|---:|---|---:|
| postgres-update | 10,000 | 1 | 10,555 (10,516–10,836) | 92 µs | 120 µs | 0.00 | 41 µs | ok | 0 of 6,819 |
| postgres-update | 10,000 | 32 | 67,383 (66,810–68,246) | 428 µs | 1,377 µs | 0.00 | 87 µs | ok | 0 of 6,524 |
| postgres-update | 10 | 32 | 8,339 (8,239–8,876) | 890 µs | 44.3 ms | 0.00 | 540 µs | ok | 0 of 6,817 |
| postgres-serializable | 10,000 | 1 | 8,361 (8,317–8,419) | 118 µs | 142 µs | 0.00 | 56 µs | ok | 0 of 6,819 |
| postgres-serializable | 10,000 | 32 | 46,138 (44,970–46,388) | 648 µs | 1,614 µs | 0.01 | 138 µs | ok | 0 of 6,475 |
| postgres-serializable | 10 | 32 | 7,663 (7,526–7,669) | 115 µs | 109.0 ms | 1.03 | 134 µs | ok | 0 of 6,816 |
| postgres-function | 10,000 | 1 | 21,674 (21,671–22,656) | 44 µs | 65 µs | 0.00 | 24 µs | ok | 0 of 6,817 |
| postgres-function | 10,000 | 32 | 113,920 (112,588–114,407) | 262 µs | 556 µs | 0.00 | 54 µs | ok | 0 of 6,525 |
| postgres-function | 10 | 32 | 10,406 (9,770–11,465) | 831 µs | 34.4 ms | 0.00 | 476 µs | ok | 0 of 6,814 |
| postgres-naive (control) | 10 | 32 | 7,477 (7,448–16,749) | 1,233 µs | 47.4 ms | 0.00 | 744 µs | **3 of 3 runs**; money +13,513, +26,399, +31,921 | 6,816 of 6,817 |
| solidb-main-run | 10,000 | 1 | 9,919 (9,901–9,947) | 110 µs | 145 µs | 0.00 | 103 µs | ok | 0 of 5,357 |
| solidb-main-run | 10,000 | 32 | 61,828 (61,746–61,984) | 483 µs | 1,100 µs | 0.02 | 113 µs | ok | 0 of 3,671 |
| solidb-main-run | 10 | 32 | 15,648 (15,645–15,706) | 134 µs | 43.9 ms | 1.21 | 138 µs | ok | 0 of 5,706 |
| solidb-main-driver | 10,000 | 1 | 7,322 (6,547–7,603) | 124 µs | 185 µs | 0.00 | 110 µs | ok | 0 of 5,677 |
| solidb-main-driver | 10,000 | 32 | 44,825 (44,777–44,839) | 680 µs | 1,396 µs | 0.01 | 138 µs | ok | 0 of 3,708 |
| solidb-main-driver | 10 | 32 | 9,719 (9,685–9,722) | 177 µs | 73.3 ms | 1.31 | 167 µs | ok | 0 of 6,006 |
| solidb-2.9.2-driver | 10,000 | 1 | 7,563 (7,540–7,579) | 128 µs | 178 µs | 0.00 | 109 µs | ok | 0 of 5,629 |
| solidb-2.9.2-driver | 10,000 | 32 | 38,518 (37,767–38,597) | 798 µs | 1,424 µs | 0.01 | 161 µs | ok | 0 of 4,016 |
| solidb-2.9.2-driver | 10 | 32 | 9,369 (9,366–9,376) | 206 µs | 73.2 ms | 1.37 | 183 µs | ok | 0 of 6,189 |
| solidb-2.9.2-query | 10,000 | 1 | 4,061 (3,805–4,126) | 238 µs | 346 µs | 0.00 | 203 µs | ok | 0 of 5,927 |
| solidb-2.9.2-query | 10,000 | 32 | 19,561 (19,534–19,662) | 1,573 µs | 3,097 µs | 0.01 | 348 µs | ok | 0 of 4,016 |
| solidb-2.9.2-query | 10 | 32 | 5,189 (5,189–5,212) | 547 µs | 102.6 ms | 2.17 | 626 µs | ok | 0 of 6,111 |
| solidb-2.9.1-query | 10,000 | 1 | 3,989 (3,750–4,091) | 241 µs | 352 µs | 0.00 | 227 µs | ok | 0 of 5,741 |
| solidb-2.9.1-query | 10,000 | 32 | 19,189 (19,164–19,236) | 1,606 µs | 3,143 µs | 0.01 | 357 µs | ok | 0 of 3,982 |
| solidb-2.9.1-query | 10 | 32 | 5,121 (5,117–5,124) | 554 µs | 103.9 ms | 2.19 | 647 µs | ok | 0 of 6,165 |
| solidb-2.9.1-doc | 10,000 | 1 | 3,458 (3,455–3,460) | 285 µs | 366 µs | 0.00 | 225 µs | ok | 0 of 6,028 |
| solidb-2.9.1-doc | 10,000 | 32 | 18,874 (18,778–18,889) | 1,619 µs | 3,295 µs | 0.02 | 345 µs | ok | 0 of 4,029 |
| solidb-2.9.1-doc | 10 | 32 | 2,865 (2,841–2,865) | 462 µs | 203.2 ms | 2.94 | 711 µs | ok | 0 of 6,627 |
| solidb-2.9.0-query | 10,000 | 1 | 4,068 (3,831–4,182) | 241 µs | 336 µs | 0.00 | 204 µs | ok | 0 of 5,882 |
| solidb-2.9.0-query | 10,000 | 32 | 19,433 (19,412–19,483) | 1,587 µs | 3,109 µs | 0.01 | 351 µs | **3 of 3 runs**; money −54, +48, +517; up to 13 accounts wrong | 3,778 of 4,058 |
| solidb-2.9.0-query | 10 | 32 | 5,199 (5,171–5,216) | 544 µs | 103.6 ms | 2.16 | 622 µs | **3 of 3 runs**; money +1,854, +901, +2,054; up to 10 accounts wrong | 6,099 of 6,151 |
| solidb-2.9.0-doc | 10,000 | 1 | 3,510 (3,494–3,510) | 281 µs | 361 µs | 0.00 | 220 µs | ok | 0 of 6,029 |
| solidb-2.9.0-doc | 10,000 | 32 | 18,927 (18,866–18,962) | 1,614 µs | 3,278 µs | 0.02 | 343 µs | ok | 0 of 4,010 |
| solidb-2.9.0-doc | 10 | 32 | 2,888 (2,868–2,920) | 450 µs | 193.3 ms | 2.91 | 699 µs | ok | 0 of 6,626 |

**Correctness:**
- **SoliDB 2.9.0 lost and invented money** in all six runs of its SDBQL path, even among 10,000 accounts. This is card #796: an `UPDATE` computed from the document a query read overwrote a write that landed in between. It is fixed in 2.9.1, which passed every check in all 18 of its runs, and so did 2.9.2, over HTTP and over the driver.
- **The document-API path was correct on both versions**, and so were both PostgreSQL idioms.
- **The control** lost or invented money in every run, so the checks do catch a lost update.
- **Consistent reads:** the auditor never saw a wrong total on either database, except after money had actually been lost. Once a total is wrong it stays wrong.

**Speed.** Over HTTP (2.9.1), PostgreSQL is ahead on every series:

| Series | PostgreSQL ahead by |
|---|---|
| One client | 2.6× (10,555 against 3,989 transfers/s) |
| 32 clients | 3.5× |
| 10 hot accounts | 1.6× |

- **Where the cost is.** SoliDB spends 4 to 5 times more database CPU per transfer. A `perf` profile (of 2.9.0, at 32 clients) puts it in the five HTTP requests: the HTTP stack takes about 20% of the CPU, the kernel about 21% (TCP on loopback, and the fsyncs), and the authorization middleware about 8%. The locks and the transaction bookkeeping take under 1%.
- **Under contention.** SoliDB's transaction locks refuse at once rather than wait. At 10 accounts that makes 2.2 rolled-back attempts per committed transfer, and a p99 of 104 ms against PostgreSQL's 44 ms.

Over the driver (2.9.2), the same statements commit about twice as often:

| Series | SoliDB 2.9.2, driver | PostgreSQL | |
|---|---:|---:|---|
| One client | 7,563 (p50 128 µs) | 10,555 (p50 92 µs) | PostgreSQL 1.4× ahead |
| 32 clients | 38,518 | 67,383 | PostgreSQL 1.75× ahead |
| 10 hot accounts | **9,369** | 8,339 | SoliDB 1.12× ahead |

- **What is left.** A line-tables profile of the driver path puts half of the server's CPU at 32 clients in the commit. About 20–25% of it is solistore's group commit, whose waiters spin and yield while the leader fsyncs (card #798). The responses' `send` calls take 18%, and the queries 12%. At one client the commit is 70 µs of the 128.
- **The follow-up** is card #797: the group commit, running the driver's commit and key-bound staged queries off the async workers, skipping the commit-time re-read, and a one-request transaction.

In one request each, the transfer is one round trip instead of five: `run_transaction` for SoliDB (a build of `main` after 2.9.2), a PL/pgSQL function for PostgreSQL (`postgres-function`). Compared with PostgreSQL's five round trips SoliDB would look level, but that is the wrong comparison:

| Series | SoliDB, one request | PostgreSQL, one request | |
|---|---:|---:|---|
| One client | 9,919 (p50 110 µs) | 21,674 (p50 44 µs) | PostgreSQL 2.2× ahead |
| 32 clients | 61,828 (p99 1.1 ms) | 113,920 (p99 556 µs) | PostgreSQL 1.8× ahead |
| 10 hot accounts | **15,648** | 10,406 | SoliDB 1.5× ahead |
| DB CPU per transfer | 103–138 µs | 24–476 µs | |

With the round trips out of the way, what is left is the cost of a transaction itself: SoliDB spends 2 to 4 times PostgreSQL's CPU on one, most of it in the commit (70 µs of a single client's 110). Under contention SoliDB keeps the lead in throughput, its locks refusing at once and the transfer retried where PostgreSQL's wait in line, but PostgreSQL's tail is the shorter one (p99 34 ms against 44).

- **The same build without it** (`solidb-main-driver`, five round trips) is 16% faster than 2.9.2 at 32 clients (44,825 against 38,518). Its commit no longer holds the async worker during the fsync, and a staged query that reaches documents only by key runs inline instead of going through the blocking pool.
- **What a profile left out of reach:** the commit is still most of a transfer at one client. solistore's group commit spends CPU spinning while another commit fsyncs (card #798). Letting those waiters sleep on one shared condition variable cut 18% of the CPU per transfer but slowed one client and stalled one run. That needs per-group wake-ups instead, so it is not in this build.

**Crash.** For each configuration, 32 clients transfer among 10,000 accounts. The container is killed with `SIGKILL` after a random 1 to 4 s (seed 1), then started again on the same data and checked. That is 20 times, about 42 s of transfers.

| Configuration | Kills | Transfers acknowledged | In flight at the kill (landed) | Acknowledged, then lost | Ready again (median) | Violations |
|---|---:|---:|---:|---:|---:|---:|
| `crash-postgres` (`synchronous_commit=on`) | 20 | 2,861,750 | 258 (129) | 0 | 408 ms | 0 |
| `crash-postgres-async` (`synchronous_commit=off`) | 20 | 3,657,389 | 110 (0) | 25,517 | 458 ms | 40 |
| `crash-solidb` (2.9.1, `SOLIDB_DURABILITY=full`) | 20 | 786,337 | 277 (137) | 0 | 271 ms | 0 |
| `crash-solidb-eventual` (2.9.1, `eventual`, commit still fsynced) | 20 | 787,233 | 298 (104) | 0 | 272 ms | 0 |

What the crash runs show:
- **No acknowledged transfer lost.** Durable PostgreSQL and SoliDB in both modes kept every acknowledged transfer. None was half applied, and money was conserved. A transfer in flight at the kill landed or did not, and both happened.
- **`synchronous_commit=off` loses commits, as documented.** PostgreSQL lost the last few hundred milliseconds of acknowledged transfers at each kill, but never part of one: its balances always matched its surviving ledger.
- **`crash-solidb-eventual` measured the same thing as `crash-solidb`** (corrected 2026-11-10). We first read it as a test of commits acknowledged before their fsync. It is not: these transactions begin at `read_committed`, whose commit SoliDB fsyncs in either durability mode; `SOLIDB_DURABILITY` decides only for writes outside a transaction and for `read_uncommitted` commits. `crash-solidb-unsynced` (below, 2026-11-10) is the test that line was meant to be. A power failure, LazyFS below the filesystem, is still to do in card #792.

### Results, 2026-11-10: SoliDB 2.9.3

On the published 2.9.3 image (`ghcr.io/solisoft/solidb@sha256:c5de9e7b…`). `results/2026-11-10/bank/` is `bank.sh solidb-2.9.3`: the three modes one after another on one server. `bank-run/` is `run_transaction` alone on a fresh server, the way `postgres-function` was measured.

| Configuration | Accounts | Clients | Transfers/s | p50 | p99 | Conflicts per commit | DB CPU per commit | Checks |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| solidb-2.9.3-run, fresh server | 10,000 | 1 | 11,945 (10,945–11,955) | 68 µs | 129 µs | 0.00 | 80 µs | ok |
| solidb-2.9.3-run, fresh server | 10,000 | 32 | 68,903 (68,844–69,106) | 434 µs | 953 µs | 0.02 | 98 µs | ok |
| solidb-2.9.3-run, fresh server | 10 | 32 | 16,204 (16,138–16,207) | 129 µs | 41.9 ms | 1.18 | 124 µs | ok |
| solidb-2.9.3-run, after query and driver | 10,000 | 1 | 10,374 (10,347–10,393) | 109 µs | 139 µs | 0.00 | 100 µs | ok |
| solidb-2.9.3-run, after query and driver | 10,000 | 32 | 68,467 (68,325–68,765) | 436 µs | 978 µs | 0.02 | 98 µs | ok |
| solidb-2.9.3-run, after query and driver | 10 | 32 | 16,164 (16,115–16,200) | 130 µs | 42.0 ms | 1.19 | 125 µs | ok |
| solidb-2.9.3-driver | 10,000 | 1 | 7,036 (7,032–7,041) | 152 µs | 194 µs | 0.00 | 125 µs | ok |
| solidb-2.9.3-driver | 10,000 | 32 | 49,283 (49,179–49,340) | 616 µs | 1,283 µs | 0.01 | 121 µs | ok |
| solidb-2.9.3-driver | 10 | 32 | 10,160 (10,088–10,162) | 173 µs | 70.1 ms | 1.29 | 157 µs | ok |
| solidb-2.9.3-query | 10,000 | 1 | 4,133 (3,872–4,233) | 235 µs | 334 µs | 0.00 | 197 µs | ok |
| solidb-2.9.3-query | 10,000 | 32 | 20,135 (20,127–20,152) | 1,551 µs | 3,034 µs | 0.01 | 327 µs | ok |
| solidb-2.9.3-query | 10 | 32 | 5,303 (5,277–5,314) | 540 µs | 100.8 ms | 2.14 | 623 µs | ok |

- **One request each**, fresh servers on both sides: PostgreSQL's function commits 1.8× as many transfers at one client (21,674 against 11,945) and 1.65× at 32 (113,920 against 68,903); SoliDB commits 1.56× as many among 10 hot accounts (16,204 against 10,406). DB CPU per transfer: 80 / 98 / 124 µs against 24 / 54 / 476 µs.
- **The order matters at one client.** Run after the HTTP and driver modes on the same server, `run_transaction` commits 10,374/s (p50 109 µs) instead of 11,945 (p50 68 µs); the other series do not move. Cause not established.
- **Over the driver, 2.9.3 against 2.9.2:** 49,283 against 38,518 at 32 clients, 10,160 against 9,369 among hot accounts, but 7,036 against 7,563 at one client (p50 152 against 128 µs, CPU 125 against 109 µs). That regression is not explained yet.
- `ab-fresh/`: `run_transaction` on the published image and on the `798-2` build it was released from, alternating, fresh servers, 2 × 12 s: the published image is as fast or faster (12,702 against 11,818 at one client in steady state, 70,473 against 66,217 at 32).

**Crash on 2.9.3** (`results/2026-11-10/crash/`, `SOLIDB_CRASH` set to the 2.9.3 image). `crash-solidb-unsynced` begins its transactions at `read_uncommitted` on `SOLIDB_DURABILITY=eventual`: the only commit SoliDB acknowledges before its fsync (`bank.sh` passes `--isolation read_uncommitted`).

| Configuration | Kills | Transfers acknowledged | In flight at the kill (landed) | Acknowledged, then lost | Ready again (median) | Violations |
|---|---:|---:|---:|---:|---:|---:|
| `crash-solidb` (`full`) | 20 | 827,338 | 217 (93) | 0 | 272 ms | 0 |
| `crash-solidb-eventual` (commit still fsynced) | 20 | 824,962 | 272 (120) | 0 | 272 ms | 0 |
| `crash-solidb-unsynced` (`read_uncommitted`, `eventual`) | 20 | 943,758 | 163 (30) | 0 | 323 ms | 0 |

A commit acknowledged before its fsync lost nothing to a process kill: it is acknowledged once written to the kernel, where PostgreSQL's `synchronous_commit=off` acknowledges while the WAL record is still in its own memory (25,517 lost above). A power failure is still untested.

**Fsynced single writes** (`run.sh solidb-solistore-durable postgres-durable`, `results/2026-11-10/`, the same morning): inserts at 32 clients 86,890 (86,040–88,772) against PostgreSQL's 88,307 (76,449–102,017), p99 546 µs against 1,985; updates 88,243 against 49,506. `load-check/`: 2.9.0 and 2.9.3 alternately, one run each, to check a slower fsynced load seen once (317,598 docs/s with 8 loaders): 2.9.0 368,504 and 385,070, 2.9.3 381,557 and 385,815, so no regression; inserts at 32 clients 86,964 and 87,448 against 92,058 and 89,906.

**Write skew** (`write_skew.sh`, output in `results/2026-11-10/write-skew.txt`): two transactions at `serializable`, each taking one of two on-call doctors off call through a query if both are on call, both commit. Through documents read by key, the second write gets a `409` and one doctor stays on call.

**Locks that wait** (`results/2026-11-10/lock-wait/`; a build of `main` after 2.9.3, `797-e`, against the one before it, `797-b`, alternating, fresh servers, 2 × 12 s each, twice). Up to 2.9.3 a document lock another transaction holds is refused at once and the transfer retried after a backoff. After it, the transaction waits for the lock (500 ms at most, `SOLIDB_TX_LOCK_WAIT_MS`), a deadlock is refused at once, and at `read_committed` an `UPDATE` whose document changed while it waited is evaluated again on the current one. From this measurement on, the SoliDB harness writes the two accounts in account order, as the PostgreSQL harness always did. 10 accounts, 32 clients, every commit fsynced:

| Mode | Locks refuse at once | Locks wait | PostgreSQL |
|---|---:|---:|---:|
| `run` (one request) | 16,990/s, p99 42 ms, 1.1 refusals per commit | **27,330/s, p50 292 µs, p99 5.4 ms, none refused** | `postgres-function` 10,406/s, p99 34 ms |
| `driver` (five round trips) | 10,930/s, p99 68 ms, 1.17 | **17,440/s, p99 8.5 ms, none** | `postgres-update` 8,339/s |
| `query` (HTTP) | 5,715/s, p99 114 ms, 1.9 | **8,610/s, p99 17 ms, none** | |

Among 10,000 accounts nothing changes (`run` 77,400 against 77,500 at 32 clients, 13,530 against 13,500 at one; p99 at 32 clients 750 µs against 845).

The order matters, and only once locks wait (`hot-series/`, the 10-account series alone, 10 s, twice, with the harness of before and the ordered one). In either order a server that refuses at once does the same (`run` 11,860 and 11,840/s). A server that waits, given the two accounts in the transfer's own order, has two transfers between the same pair deadlock: `run` 11,440/s (0.72 refusals per commit, p99 14 ms), `driver` 7,260/s against 10,370, `query` 3,650/s against 5,430, so fewer transfers than refusing at once, with a tail two to four times shorter. In account order: 22,940, 17,400 and 9,100/s, none refused. (The series alone measures lower than after the two 10,000-account series, on both builds.)

**Commits in place on a quiet server** (`results/2026-11-11/commit-handoff/`; a build of `main`, `797-k`, against `797-e`, alternating, fresh servers, 2 × 12 s each, twice; the second run of each is given, the first of a fresh server writes a WAL file it has not written before and is slower on both: 10,230 and 14,150/s). Since 2.9.3 a driver commit leaves its async worker for its fsync (`block_in_place`), so the worker's other connections go on. With one client there are none, and leaving cost a thread wake-up per commit and the next request on another core: 14 of a transfer's 64 µs. The commit now stays on its worker while few driver connections are active and leaves from more than two per worker thread (counted per 4 ms, averaged; back under one and a half). The same build reads a stored document without bincode and plans a lone `FILTER d._key == …` without listing the indexes.

| Mode | Accounts | Clients | `797-e` | `797-k` | PostgreSQL |
|---|---:|---:|---:|---:|---:|
| `run` (one request) | 10,000 | 1 | 13,920/s, p50 58 µs, p99 119 µs | **18,460/s, p50 51 µs, p99 80 µs** | `postgres-function` 21,674/s, p50 44 µs |
| `run` | 10,000 | 32 | 77,720/s, p50 389 µs | 80,630/s, p50 376 µs | 113,920/s |
| `run` | 10 | 32 | 28,010/s | 28,630/s | 10,406/s |
| `driver` (five round trips) | 10,000 | 1 | 7,290/s, p50 147 µs, p99 188 µs | **9,730/s, p50 99 µs, p99 151 µs** | `postgres-update` 10,555/s |
| `driver` | 10,000 | 32 | 51,780/s | 54,050/s | 67,383/s |
| `driver` | 10 | 32 | 17,840/s | 18,170/s | 8,339/s |
| `query` (HTTP) | 10,000 | 1 | 4,080/s | 4,130/s | |
| `query` | 10,000 | 32 | 20,580/s | 21,270/s | |
| `query` | 10 | 32 | 8,760/s | 8,990/s | |

HTTP commits are not concerned (they run on the blocking pool). Where the two ways cross (`bare-metal.txt`: no container, server on 8 CPUs, `run`, 10,000 accounts; `f` always leaves, `k` decides): 1 client 13,280 → 19,410/s, 2: 21,920 → 24,260, 4: 31,990 → 33,650, 8: 53,000 → 55,210, 12: 62,680 → 70,230, 16: 68,770 → 69,740, then equal within the 1% between two passes of one binary (20: 74,260 and 74,210; 32: 85,490 and 85,430; 64: 97,050 and 96,940). A server where some commits stay and some leave does worse than either (25,000/s at four clients against 33,000 and 31,000), which is why the choice is made for the server, from an average, and not per commit. PostgreSQL remains 1.17× ahead at one client and 1.41× at 32 in one request.

**Commits in groups** (`results/2026-11-11/group-commit/`; a build of `main` with the group committer on a solistore with `WriteBatch::append` and the group insert below, `gci`, against the same solistore without the committer, `sgrp3`; alternating, fresh servers, 2 × 12 s each, twice). Under load a driver connection prepares its commit and hands it to one thread, which writes every commit waiting as one batch with one fsync; no connection thread sleeps through an fsync. The server also looks at its sockets every 4 tasks instead of tokio's 61 (`SOLIDB_IO_POLL_INTERVAL`): without that the grouped commits were slower over five round trips (56,000/s at 32 clients against 61,000), requests that had arrived waiting to be read.

| Mode | Accounts | Clients | Before | Grouped | PostgreSQL |
|---|---:|---:|---:|---:|---:|
| `run` | 10,000 | 1 | 18,290/s | 18,510/s | 21,674/s |
| `run` | 10,000 | 32 | 85,820/s, p50 350 µs, p99 636 µs | **108,620/s, p50 245 µs, p99 747 µs** | 113,920/s |
| `run` | 10 | 32 | 28,320/s, p99 5.3 ms | **35,070/s, p99 4.3 ms** | 10,406/s |
| `driver` | 10,000 | 1 | 9,670/s | 9,670/s | 10,555/s |
| `driver` | 10,000 | 32 | 57,170/s, p50 525 µs, p99 968 µs | **71,740/s, p50 406 µs, p99 1,031 µs** | 67,383/s |
| `driver` | 10 | 32 | 18,050/s | 19,780/s | 8,339/s |

`bare-metal.txt`: the committer and the socket interval apart, 1 to 64 clients. With tokio's interval the committer gives 103,500/s at 32 clients in one request (88,800 without) and loses over five round trips; at 4 or 2, 121,800–124,100 and 75,600–79,100. Without the committer the interval moves nothing by more than 2%. Reads and single updates at interval 4 against 61: point reads at 32 clients 746,000 → 843,000/s, index reads and sorted pages unchanged in throughput with a longer p99 (240 → 350 µs, 415 → 545 µs), one client within 1%.

`crash-run/`, `crash-driver/`: `CRASH_MODE=run` and `driver` (`bank.sh crash-solidb crash-solidb-eventual`), so that the killed commits are grouped ones: 80 `kill -9`, 14.8 million transfers acknowledged, no violation.

**The leader of a small fsynced group inserts it** (`results/2026-11-11/solistore-group-insert/`; solistore, same SoliDB): 32 clients 80,800 → 86,430/s in one request, 53,370 → 58,180 over five round trips. It is the `Before` column above.

**Sorted reads, planner** (`results/2026-11-10/sorted-read-planner/`, `797-b` against `797-c`, one client): the plan of an index-ordered read opens its collection once, clones only the index it chose, and does not look for an index to narrow a filter that is only a range on the sort field. The join 13,003 → 13,485/s (median 76–77 → 73–74 µs; PostgreSQL 71 µs), the 20 most recent 14,707 → 14,971/s, ten documents by index 24,980 → 25,175/s.

### Results, 2026-11-10: ArangoDB 3.12.4

`results/2026-11-10/bank-arango/`. The same transfer, checks and machine, on ArangoDB 3.12.4-3 (Community) through its HTTP API. Both collections are created with `waitForSync` and every transaction asks for it too (the two do not add up: the rates are the same without the collections' flag). Two transactions that write one document do not wait: the second is refused with error 1200 and retried.

| Configuration | Requests per transfer | How it moves money |
|---|---|---|
| `arango-stream` | 5 HTTP: begin, two queries, an insert, commit | A stream transaction. The debit and the credit are AQL under `x-arango-trx-id`, the debit `FILTER a.balance >= @x … RETURN 1`. |
| `arango-js` | 1 HTTP | The same three statements in a JavaScript transaction (`POST /_api/transaction` with an `action`). |

Transfers per second, median of three runs (range), every check clean on every run:

| Series | `arango-stream` | `arango-js` | DB CPU per transfer |
|---|---|---|---|
| 10,000 accounts, 1 client | 2,011 (1,999–2,184), p50 452 µs | 2,283 (2,282–2,310), p50 427 µs | 628 / 605 µs |
| 10,000 accounts, 32 clients | 9,296 (9,238–9,426), p99 6.9 ms | 8,347 (8,225–8,407), p99 8.5 ms | 612 / 700 µs |
| 10 accounts, 32 clients | 2,173 (2,143–2,225), 3.9 refusals per commit | 3,053 (3,047–3,157), 3.0 refusals per commit | 2,159 / 2,025 µs |

Against it, measured the same day on a build of `main` (f4e2f35e, `results/2026-11-10/transaction-cpu-1/`), not in the same pass: SoliDB's `run_transaction` does 13,983, 77,411 and 16,905 transfers a second on the three series (65 to 111 µs of DB CPU each), and its five HTTP requests about 4,000, 20,000 and 5,300.

**Crash** (`crash-arango`, stream transactions, 32 clients, SIGKILL of the container): four runs, 70 kills, 1,618,985 transfers acknowledged.
- In 69 of them every acknowledged transfer was there after the restart, none half applied, and the server answered again within about 0.4 s.
- Once (the first run, its tenth kill, about four seconds after the server had finished recovering from the ninth) ArangoDB did not start again: `FATAL … unable to initialize RocksDB engine: Corruption: SST file is ahead of WALs in CF default` (`crash-arango.server.log`). Three more runs of 20 kills each, one of them with the same seed, did not reproduce it. One occurrence, reported as seen: the kill and the restart are the commands used for PostgreSQL and SoliDB.

### Running it

```sh
cargo build --release --bin solidb-bank
DOCKER="sudo podman" ./bank.sh all                        # about 45 minutes
WARM=1 SECS=3 RUNS=1 CYCLES=2 DOCKER="sudo podman" ./bank.sh all   # a quick pass
python3 bank_report.py ~/bench/results/<date>/bank
```

`bank.sh solidb-2.9.2` measures the 2.9.2 image over HTTP and over the driver; `ONLY_MODES="driver run"` limits a configuration to those modes; `SOLIDB_MAIN=<image> bank.sh solidb-main` does the same for an unreleased build. For profiling, `BANK_STEPS=1` prints the mean time of each step of a driver transfer, and `--audit-ms 0` turns the auditor off. `bank.sh solidb-2.9.0` measures the 2.9.0 image. That version's transactional query reads only `bind_vars` (`bindVars` was ignored until 2.9.1), so the harness sends `bind_vars`, which both versions read.

## The graph (`graph.sh`)

A third harness asks graph questions: who is within one, two or three hops of a person, who among them matches a filter or bought a product, and how long the shortest path between two people is. It loads the same generated graph into each database, asks the same six questions in each database's own query language, and checks every answer against its own copy of the graph. The harness is `src/graph/` (`solidb-graph`), run by `graph.sh`.

### What runs

| Configuration | Image | Client | Query language |
|---|---|---|---|
| `solidb` | `ghcr.io/solisoft/solidb:v2.10.3`, `SOLIDB_ENGINE=solistore` | `solidb-client`, native MessagePack driver, query cache off | SDBQL traversals and `SHORTEST_PATH` |
| `neo4j` | `neo4j`, Community | `neo4rs` 0.8, Bolt | Cypher |
| `memgraph` | `memgraph/memgraph`, Community, `latest` on 2026-11-14 | `neo4rs` 0.8, Bolt | Cypher |
| `arango` | `arangodb/arangodb` 3.12.4-3 | HTTP API through `reqwest`, `/_api/cursor` | AQL traversals |
| `postgres` (by name only, not in `all`) | `postgres` 18.6 | `tokio-postgres`, prepared statements | SQL: joins, and a recursive CTE for the shortest path |
| `arcadedb` (by name only, not in `all`) | `arcadedata/arcadedb` 26.11.1 | HTTP API through `reqwest`, `/api/v1/query` | openCypher and its SQL, whichever answers a scenario fastest: see [its results](#results-2026-11-24-arcadedb) |

**PostgreSQL is not in `./graph.sh all`.** It has an adapter (`src/graph/engines/postgres.rs`), but it is not a graph database, and it was left out of the comparison on 2026-11-14. `./graph.sh postgres` still runs it.

**The rules are those of the document benchmark:**
- the same machine, rocky-build2, with one database running at a time;
- each database in a container limited to `--cpuset-cpus 0-3,16-19` and `--memory 16g` (`--memory-swap` the same, so no swap), the harness on `8-15,24-31` through `taskset`;
- each database through its own protocol and client, as in the table;
- the container's `inspect` output kept beside the result. The `docker run` command is printed to the terminal; unlike `run.sh`, `graph.sh` does not write it to a file;
- **nothing compiling on the machine while a database is measured.** rocky-build2 also compiles (`rbuild`), and a build that starts during a measurement falsifies it, even at `nice 19`. The two share a lock: a run is `flock -o ~/.bench.lock ./graph.sh <configuration>`, one configuration per lock so that the builds waiting get in between, and `rbuild` takes the same lock before it compiles. On 2026-11-24 a run of the larger graph was started without it, builds ran through it, and it was thrown away whole.

**Pinning.** The Neo4j, Memgraph, ArangoDB and PostgreSQL images are pinned by digest in `graph.sh`; the versions in the table are the comments beside those digests. The SoliDB image is named by tag (`v2.10.3`), not by digest, unlike in `run.sh`. The Neo4j version behind its digest is not written in `graph.sh`; the result's `server_version` holds it. `Cargo.lock` as committed has no entry for `neo4rs`: the manifest asks for `0.8`, and the exact version is the one the first build resolves.

### The data

`src/graph/data.rs`. Everything is a function of the vertex numbers through a fixed hash, so two runs with the same sizes load the same graph, and the harness can hold all of it in memory.

| | Default | What |
|---|---|---|
| People | 1,000,000 (`PEOPLE`) | numbered from 0; each has `n`, a `country` among 20, an `age` from 18 to 77 |
| Products | 10,000 (`PRODUCTS`) | numbered from 0; each has `n` |
| `knows` | about ten per person | directed, person to person, with `since` (a year, 2000 to 2024) and `weight` (1 to 9) |
| `bought` | at most three per person | person to product, no attribute |

- **Degree.** Each person draws 2 to 18 targets, uniformly, so ten on average. A draw that falls on the person, or twice on the same target, is dropped: there is no self-loop and no parallel edge, and the out-degree is at most the number drawn.
- **Locality.** Four draws in five go to one of the 2,000 people whose numbers follow the person's own (wrapping at the end).
- **Hubs.** One draw in five goes to person `people × u³`, `u` uniform in [0, 1): low numbers are known by many, and the in-degree is skewed toward them.
- **Purchases.** Each person draws 0 to 3 products, uniformly among all, duplicates dropped.
- **Exact counts.** The number of edges and of purchases after the duplicates are dropped is printed at the start of a run and written to the result (`edges`, `purchases`). It is not quoted here for the default size, which has not been run.

`weight` and `age` are loaded and read by no scenario.

**The load.** People, then products, then `knows`, then `bought`, from eight connections in batches of 2,000 rows, one request per batch. The indexes a lookup by number needs exist before the load; so do the edge indexes, in every engine that has them (see [Settings and indexes](#settings-and-indexes)).

### The six scenarios

Every scenario but `shortest` returns one row, `(count, sum of n)`, over a set of **distinct** people that never includes the start. `shortest` returns a number of edges.

| Scenario | What it asks |
|---|---|
| `hop1` | The people the start knows. |
| `hop2` | The people within two hops of the start, following `knows` forward: at one hop or at two. |
| `hop3` | The same within three hops. |
| `filtered` | The people exactly two edges away whose second edge has `since >= @year` and who live in `@country`. A person who is also a direct neighbour counts. The year is drawn from 2005 to 2019, the country among the 20. |
| `fof_bought` | The people within two hops who bought a given product. For half of the parameter sets the product is one that somebody within two hops bought, when there is one; for the others it is drawn among all products, and the answer is often empty. |
| `shortest` | The number of edges on a shortest path, by hops, from one person to another, following `knows` forward. The target is chosen exactly 2, 3 or 4 hops away, in turn, so a path always exists. |

**Parameters.** For each scenario the harness prepares 2,000 parameter sets, deterministically, with the answer the graph gives for each. Every worker cycles through the same 2,000, starting at a different offset.

**Timing.** Each scenario runs at concurrency 1 and 8 (`CONCURRENCY`): 5 s of warm-up, then 3 measured runs of 20 s (`WARM`, `SECS`, `RUNS`). A request is timed from the call into the client to the decoded answer. All six scenarios are reads; nothing is written after the load.

**The query each database receives.** Copied from the adapters; the same text is written to the result under `queries`. SoliDB and ArangoDB receive a person as `"people/<n>"` and a product as `"products/<n>"`; the others receive the number.

`hop1`, `hop2`, `hop3` — `{d}` is 1, 2 or 3, written into the text:

| Engine | Query |
|---|---|
| SoliDB | `FOR v IN 1..{d} OUTBOUND @start knows COLLECT AGGREGATE c = COUNT(), s = SUM(v.n) RETURN [c, s]` |
| Neo4j | `MATCH (a:Person {n: $n})-[:KNOWS*1..{d}]->(b) WHERE b <> a WITH DISTINCT b RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s` |
| Memgraph, `hop1` | `MATCH (a:Person {n: $n})-[:KNOWS]->(b) RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s` |
| Memgraph, `hop2`, `hop3` | `MATCH (a:Person {n: $n})-[:KNOWS *BFS ..{d}]->(b) RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s` |
| ArangoDB | `FOR v IN 1..{d} OUTBOUND @start knows OPTIONS { uniqueVertices: "global", order: "bfs" } COLLECT AGGREGATE c = COUNT(1), s = SUM(v.n) RETURN [c, s]` |
| ArcadeDB, `hop1` | `MATCH (a:Person {n: $n})-[:KNOWS]->(b) RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s` (openCypher) |
| ArcadeDB, `hop2`, `hop3` | `SELECT count(*) AS c, ifnull(sum(n), 0) AS s FROM (TRAVERSE out('KNOWS') FROM (SELECT FROM Person WHERE n = :n) MAXDEPTH {d} STRATEGY BREADTH_FIRST) WHERE n <> :n` (its SQL) |
| PostgreSQL, `hop1` | `SELECT count(*), coalesce(sum(dst), 0)::bigint FROM knows WHERE src = $1` |
| PostgreSQL, `hop2` | `WITH h1 AS (SELECT dst FROM knows WHERE src = $1), h2 AS (SELECT k.dst FROM knows k JOIN h1 ON k.src = h1.dst) SELECT count(*), coalesce(sum(n), 0)::bigint FROM (SELECT dst AS n FROM h1 UNION SELECT dst FROM h2) u WHERE n <> $1` |
| PostgreSQL, `hop3` | `WITH h1 AS (SELECT dst FROM knows WHERE src = $1), h2 AS (SELECT DISTINCT k.dst FROM knows k JOIN h1 ON k.src = h1.dst), h3 AS (SELECT k.dst FROM knows k JOIN h2 ON k.src = h2.dst) SELECT count(*), coalesce(sum(n), 0)::bigint FROM (SELECT dst AS n FROM h1 UNION SELECT dst FROM h2 UNION SELECT dst FROM h3) u WHERE n <> $1` |

`filtered`:

| Engine | Query |
|---|---|
| SoliDB | `LET ns = (FOR v, e IN 2..2 OUTBOUND @start knows OPTIONS { uniqueVertices: "path" } FILTER e.since >= @year AND v.country == @country RETURN DISTINCT v.n) RETURN [LENGTH(ns), SUM(ns)]` |
| Neo4j, Memgraph, ArcadeDB | `MATCH (a:Person {n: $n})-[:KNOWS]->(m)-[e:KNOWS]->(b) WHERE e.since >= $year AND b.country = $country AND b <> a WITH DISTINCT b RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s` |
| ArangoDB | the same text as SoliDB |
| PostgreSQL | `SELECT count(*), coalesce(sum(n), 0)::bigint FROM ( SELECT DISTINCT p.n FROM knows a JOIN knows b ON b.src = a.dst JOIN people p ON p.n = b.dst WHERE a.src = $1 AND b.since >= $2 AND p.country = $3 AND b.dst <> $1) u` |

`fof_bought`:

| Engine | Query |
|---|---|
| SoliDB | `LET buyers = (FOR b IN INBOUND @product bought RETURN b.n) LET ns = (FOR v IN 1..2 OUTBOUND @start knows FILTER v.n IN buyers RETURN v.n) RETURN [LENGTH(ns), SUM(ns)]` |
| Neo4j | `MATCH (a:Person {n: $n})-[:KNOWS*1..2]->(b)-[:BOUGHT]->(:Product {n: $product}) WHERE b <> a WITH DISTINCT b RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s` |
| Memgraph | `MATCH (a:Person {n: $n}), (p:Product {n: $product}) WITH a, p MATCH (a)-[:KNOWS *BFS ..2]->(b)-[:BOUGHT]->(p) RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s` |
| ArangoDB | `LET buyers = (FOR b IN 1..1 INBOUND @product bought RETURN b.n) LET ns = (FOR v IN 1..2 OUTBOUND @start knows OPTIONS { uniqueVertices: "global", order: "bfs" } FILTER v.n IN buyers RETURN v.n) RETURN [LENGTH(ns), SUM(ns)]` |
| ArcadeDB | `MATCH (a:Person {n: $n}), (p:Product {n: $product}) MATCH (a)-[:KNOWS*1..2]->(b) WHERE b <> a AND (b)-[:BOUGHT]->(p) WITH DISTINCT b RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s` |
| PostgreSQL | `WITH h1 AS (SELECT dst FROM knows WHERE src = $1), h2 AS (SELECT k.dst FROM knows k JOIN h1 ON k.src = h1.dst) SELECT count(*), coalesce(sum(u.n), 0)::bigint FROM (SELECT dst AS n FROM h1 UNION SELECT dst FROM h2) u JOIN bought b ON b.person = u.n AND b.product = $2 WHERE u.n <> $1` |

`shortest`:

| Engine | Query |
|---|---|
| SoliDB | `FOR v, e, p IN SHORTEST_PATH @from TO @to OUTBOUND knows RETURN LENGTH(p.edges)` |
| Neo4j, ArcadeDB | `MATCH (a:Person {n: $from}), (b:Person {n: $to}) MATCH p = shortestPath((a)-[:KNOWS*..15]->(b)) RETURN length(p) AS l` |
| Memgraph | `MATCH (a:Person {n: $from}), (b:Person {n: $to}) WITH a, b MATCH (a)-[r:KNOWS *BFS ..15]->(b) RETURN size(r) AS l` |
| ArangoDB | `LET p = (FOR v IN OUTBOUND SHORTEST_PATH @from TO @to knows RETURN 1) RETURN LENGTH(p) - 1` |
| PostgreSQL | `WITH RECURSIVE r(id, d) AS ( SELECT $1::int, 0 UNION SELECT k.dst, r.d + 1 FROM r JOIN knows k ON k.src = r.id WHERE r.d < 6) SELECT min(d)::bigint FROM r WHERE id = $2` |

**Memgraph's texts are its own since 2026-11-24.** Until then it received Neo4j's for the hops and for `fof_bought`, and for the shortest path `MATCH p = (a:Person {n: $from})-[:KNOWS *BFS ..15]->(b:Person {n: $to}) RETURN size(relationships(p)) AS l`. Its plans said what those cost it, and [the results of that day](#results-2026-11-24-memgraph-with-queries-of-its-own) give the plans and the figures. Neo4j's texts were not reviewed the same way.

SoliDB's `hop` and `fof_bought` queries pass no `OPTIONS`: an SDBQL traversal is breadth-first with global vertex uniqueness by default (`TraversalOptions` in `src/sdbql/ast.rs`), which ArangoDB is asked for explicitly.

### What is checked

The harness holds its own copy of the graph and computes the answer to every prepared request itself (`within`, `filtered`, `fof_bought` and `someone_at` in `data.rs`). What it compares is `(count, sum of the people's numbers)`, or the path length.

- **Before timing.** The first 50 parameter sets of a scenario are asked once. A wrong answer or an error skips the scenario: the result holds `{"scenario": …, "skipped": "wrong answer: …"}` (or `"error: …"`) with the first mismatch, and no timing.
- **During timing.** Every answer of every run is compared the same way. Each run reports `wrong` and `errors`, and `first_problem` holds the first of either.
- **What that does not cover.** A wrong answer during a timed run is counted in `wrong`, and its latency still enters `ops_per_sec` and the percentiles: a run with `wrong` above zero is to be read as wrong, not as a throughput. An error is not counted as an operation, and is followed by a 10 ms pause. A request with no answer within 120 s counts as an error and ends its worker for that run.
- **A sum can hide a wrong set** only if another set of the same size has the same sum; the check is `(count, sum)`, not the list of people.

### Settings and indexes

What `graph.sh` passes beyond the limits above:

| Configuration | Settings |
|---|---|
| `solidb` | `SOLIDB_ENGINE=solistore`; everything else at its defaults, so `SOLIDB_DURABILITY` is `eventual` |
| `neo4j` | heap 4 GB, initial and maximum (`NEO4J_server_memory_heap_initial__size`, `_max__size`); page cache 8 GB (`NEO4J_server_memory_pagecache_size`). The two share the container's 16 GB. |
| `memgraph` | `--memory-limit=14000`, `--storage-snapshot-interval-sec=0`, `--storage-wal-enabled=false`, `--log-level=WARNING`; no volume |
| `arango` | `ARANGODB_OVERRIDE_DETECTED_TOTAL_MEMORY=16G`, `ARANGODB_OVERRIDE_DETECTED_NUMBER_OF_CORES=8` (the eight CPUs of the set). Without them it sizes itself from the host. |
| `postgres` | `shared_buffers=4GB`, `effective_cache_size=12GB`, `max_connections=200`, `synchronous_commit=off`, `--shm-size 1g`; `ANALYZE` after the load |
| `arcadedb` | `arcadedb.server.mode=production`, `arcadedb.txWalFlush=0` (no flush at commit; production mode would set 1), `arcadedb.maxPageRAM=8192` (its page cache, inside the JVM heap, which the image sizes at 75% of the container: 12 GB), the Bolt plugin loaded |

How each engine finds a start vertex and its edges:

| Engine | Start vertex | Edges |
|---|---|---|
| SoliDB | the document key, `people/<n>` | the indexes of the edge collection, below |
| Neo4j | `CREATE INDEX person_n … FOR (p:Person) ON (p.n)`, and the same on `Product`, awaited with `db.awaitIndexes` | the adapter creates no index on relationships |
| Memgraph | `CREATE INDEX ON :Person(n)`, `CREATE INDEX ON :Product(n)` | the adapter creates no index on relationships |
| ArangoDB | the document key | the edge index an edge collection (`type: 3`) carries from its creation |
| PostgreSQL | `people (n)` primary key | `knows`: primary key `(src, dst)` and an index on `(dst)`; `bought`: primary key `(person, product)` and an index on `(product)` |
| ArcadeDB | `CREATE INDEX ON Person (n) UNIQUE` and the same on `Product`, after `CREATE PROPERTY Person.n LONG`: an index on an undeclared property has string keys | none: a vertex record holds its edge lists |

**SoliDB's edge indexes.** `Database::create_edge_indexes` (`src/storage/database.rs`), called when an edge collection is created, gives it four persistent indexes: `_edge_from_idx` on `_from`, `_edge_to_idx` on `_to`, `_edge_out_idx` on `[_from, _to]` and `_edge_in_idx` on `[_to, _from]`. The entries of the two-field indexes say where an edge leads, so a traversal can read a vertex's neighbours from them without the edge documents. Three things to know:

- **The two-field indexes are not in 2.10.3.** That release creates only `_edge_from_idx` and `_edge_to_idx`. The two-field indexes, and the cache described under [Known limits](#known-limits-and-fairness), are on the `perf/traversal` branch, in no tagged release on 2026-11-14. The default image of `graph.sh` therefore runs without either; measuring them means building an image from that branch and passing it as `SOLIDB_IMAGE`.
- **The adapter adds two more.** `engines/soli.rs` also creates `idx_from` on `_from` and `idx_to` on `_to` on both edge collections. `create_index` refuses a name already taken, not a field already indexed, so as the code reads the collection carries a second single-field index on each end, and SoliDB's load maintains all of them. This was read in the code, not observed on a running server.
- **The server version is not in SoliDB's result.** The adapter's `version` returns the placeholder `see meta.server_version`, and `graph.sh` passes no `meta` to this harness. The image is in `solidb.container.json`.

### Running it

Linux with Docker or rootful podman, as for `run.sh`; adjust `DB_CPUS` and `CLIENT_CPUS` to the machine.

```sh
cargo build --release --bin solidb-graph
DOCKER="sudo podman" ./graph.sh all                 # solidb, neo4j, memgraph, arango, one after another
DOCKER="sudo podman" ./graph.sh solidb neo4j        # only those
DOCKER="sudo podman" ./graph.sh postgres            # PostgreSQL, by name
PEOPLE=20000 PRODUCTS=500 WARM=1 SECS=3 RUNS=1 ./graph.sh all   # a smoke pass
ONLY=hop3,shortest ./graph.sh solidb                # some scenarios only
```

| Variable | Default | What |
|---|---|---|
| `PEOPLE`, `PRODUCTS` | 1000000, 10000 | size of the graph |
| `CONCURRENCY` | `1,8` | connections per series |
| `WARM`, `SECS`, `RUNS` | 5, 20, 3 | warm-up, length of a measured run, number of runs |
| `POOL` | 2000 | parameter sets per scenario, which every worker cycles through |
| `ONLY` | all six | scenarios, comma-separated |
| `WRITES` | unset | edge updates a second from one more connection, while the series are timed |
| `ARCADE_FLAVOR` | `http` | which text ArcadeDB gets for each scenario: `http` (the fastest of its two languages for each), `cypher`, `sql`, or `bolt` (as `http`, its Cypher through Bolt) |
| `ALSO_FLAVORS` | unset | flavors to time again on the graph just loaded, each in one short pass (3 s of warm-up, one run of 10 s), written to `<config>.<flavor>.json`; skipped when the main pass failed |
| `SOLIDB_IMAGE` | `ghcr.io/solisoft/solidb:v2.10.3` | the SoliDB image |
| `DB_CPUS`, `CLIENT_CPUS`, `DB_MEM` | `0-3,16-19`, `8-15,24-31`, `16g` | the container's limits and the harness's CPUs |
| `OUT` | `~/bench/results/graph-<date>` | where the results go (`BENCH_ROOT` moves `~/bench`) |

One database takes 13 to 15 minutes at the default size (13 of them are the series, the rest its load) and 16 to 22 at five million people (`PEOPLE=5000000 PRODUCTS=50000 POOL=10000`), load included.

**What is written**, per configuration, in `OUT`:

| File | Holds |
|---|---|
| `<config>.json` | the result, below |
| `<config>.log` | the harness's output: the size of the graph, the load time, one line per run |
| `<config>.container.json` | `docker inspect` of the container, taken before the load |
| `<config>.server.log` | the database's log |
| `<config>.disk_bytes` | size of the data directory after the run. Memgraph has no volume, so its figure is that of an empty directory. |
| `<config>.memory` | what the container's cgroup held when the run ended, in bytes: `anon` (the processes' own memory), `file` (the file cache charged to the container), `shmem` (the part of `file` that is shared memory and no file's) and `peak` (the most it held of all of it together, at any time since it started). Written since 2026-11-24. |

The data directory is deleted after each configuration. A configuration that fails is named at the end and makes `graph.sh` exit non-zero; the others still run.

**The JSON:**
- `engine`, `flavor`, `server_version`;
- `people`, `products`, `edges`, `purchases`;
- `load`: `secs`, `vertices_secs`, `edges_per_sec` (edges and purchases over the time after the vertices);
- `warm_secs`, `measure_secs`, `runs`, `pool`;
- `queries`: the text of each scenario's query, as sent;
- `series`: one entry per scenario, concurrency and run, with `ops`, `secs`, `ops_per_sec`, `p50_us`, `p90_us`, `p99_us`, `max_us`, `errors`, `wrong`, `first_problem` and `db_cpu_cores` (CPU the container's cgroup used, per second of the run); or the `skipped` entry of a scenario that failed its check.

There is no report script for this harness yet; `report.py` and `bank_report.py` do not read these files.

### Results, 2026-11-14

`results/2026-11-14-graph/`: the default size (1,000,000 people, 9,985,098 edges, 1,499,179 purchases among 10,000 products), three runs of 20 s per series after 5 s of warm-up, on rocky-build2 under the rules above. Neo4j Community 2026.10.2, Memgraph 3.14.0, ArangoDB 3.12.4-3. SoliDB is a build of the code that became 2.10.4 (image `localhost/solidb-perf:graph`, built on the machine from the `perf/traversal` branch before the release). The published image `ghcr.io/solisoft/solidb:v2.10.4` (`sha256:2e3f1a16…`) was measured afterwards, read-only: `published-2.10.4/`, within 4% of the figures below and ahead of the three others on the twelve series (`hop3` at one client: 2,968 a second, 11% over Memgraph; load 22.2 s, run with `SOLIDB_GRAPH_CACHE_MB=2048` and `SOLIDB_WRITE_BUFFER_SIZE=2GB`. Its files are those of its last pass, made after the three others; `first-pass/` holds its pass of the same run as the others, on an earlier commit of the branch, and `write-buffer-64mb/` the pass of the final commit with the default write buffer.

Requests per second, median of the three runs (p50 in parentheses). No request returned a wrong answer and no scenario was skipped, on any engine.

| One client | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 61,500 (16 µs) | 19,134 (52 µs) | 11,289 (83 µs) | 10,477 (95 µs) |
| `hop2` | 28,341 (35 µs) | 12,066 (82 µs) | 6,837 (144 µs) | 2,527 (396 µs) |
| `hop3` | 2,917 (339 µs) | 2,674 (367 µs) | 1,621 (621 µs) | 313 (3.2 ms) |
| `filtered` | 14,174 (69 µs) | 12,686 (78 µs) | 6,940 (141 µs) | 1,656 (594 µs) |
| `fof_bought` | 6,854 (146 µs) | 244 (4.0 ms) | 2,844 (349 µs) | 428 (2.3 ms) |
| `shortest` | 22,324 (36 µs) | 0.6 (1.8 s) | 8,309 (104 µs) | 7,578 (112 µs) |

| Eight clients | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 323,272 (23 µs) | 76,294 (101 µs) | 37,438 (207 µs) | 30,295 (249 µs) |
| `hop2` | 150,343 (50 µs) | 52,092 (147 µs) | 28,481 (272 µs) | 9,648 (809 µs) |
| `hop3` | 16,213 (485 µs) | 13,200 (598 µs) | 8,164 (966 µs) | 1,324 (6.0 ms) |
| `filtered` | 74,274 (103 µs) | 55,131 (140 µs) | 29,014 (267 µs) | 6,721 (1.2 ms) |
| `fof_bought` | 35,730 (215 µs) | 1,396 (5.6 ms) | 14,469 (534 µs) | 2,102 (3.8 ms) |
| `shortest` | 112,449 (56 µs) | 2.4 (3.3 s) | 31,701 (234 µs) | 25,957 (273 µs) |

Load, eight connections, indexes included: SoliDB 23.5 s, ArangoDB 26.9 s, Neo4j 49.6 s, Memgraph 101.5 s. SoliDB's figure is with a 2 GB write buffer (`SOLIDB_WRITE_BUFFER_SIZE`, set in `graph.sh`); with the server's default of 64 MB the same load takes 46.2 s (`write-buffer-64mb/`, whose query figures are within 4% of these) and with 1 GB 29.8 s.

How to read them:
- **SoliDB leads the twelve series and the load.** The narrowest leads are `hop3` at one client, 9% over Memgraph, and `filtered` at one client, 12%. The load leads only with the larger write buffer: at the default, ArangoDB loads in 27 s where SoliDB takes 46. Three earlier passes of that series on earlier commits of the branch had SoliDB 3 to 5% behind.
- **SoliDB answers from memory here.** After the warm-up, most of what a query needs was read by an earlier one and kept (see "Known limits"): the benchmark only reads, over 2,000 sets of parameters per scenario. With nothing kept (smoke passes on 20,000 people, before the kept maps existed), the same branch took 130 µs for `hop2` and 1.1 ms for `hop3` at one client. With writes arriving while it reads, see the mixed run below.
- **Memgraph's `shortest` and `fof_bought`** are the queries of `engines/bolt.rs`, which may not be the ones a Memgraph user would write: `*BFS` from one end for the first, a variable-length pattern followed by a purchase for the second. **They were not**: see [2026-11-24](#results-2026-11-24-memgraph-with-queries-of-its-own), where the same two rows read 14,271 and 10,280 a second at one client, and "SoliDB leads the twelve series" above no longer holds.
- **Where the released version stood.** On smoke passes of 2.10.3 (20,000 people): `hop2` 560 µs, `hop3` 7.3 ms, `shortest` 10.8 ms at one client. On 2.10.2 a shortest path on 100,000 edges ran into the query time limit. Not measured at full scale.

### Results, 2026-11-14: with 1,000 edge updates a second

`results/2026-11-14-graph/writes-1000/`: the same run with `WRITES=1000`. One more connection sets the weight of 1,000 edges a second (a random person's edge each time) while every series is timed. No scenario reads the weight, so the answers are still checked: none was wrong, and every engine kept up with the 1,000 updates. SoliDB is the same branch, a few commits later: a single write now forgets only what it touches of the kept neighbourhoods, where it used to empty them.

| One client | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 59,642 (16 µs) | 17,152 (57 µs) | 11,054 (86 µs) | 8,659 (112 µs) |
| `hop2` | 26,397 (37 µs) | 10,155 (97 µs) | 6,506 (153 µs) | 2,103 (476 µs) |
| `hop3` | 2,648 (373 µs) | 2,540 (388 µs) | 1,482 (677 µs) | 280 (3.6 ms) |
| `filtered` | 13,240 (74 µs) | 12,346 (80 µs) | 6,592 (150 µs) | 1,291 (761 µs) |
| `fof_bought` | 6,400 (155 µs) | 227 (4.3 ms) | 2,459 (403 µs) | 396 (2.5 ms) |
| `shortest` | 16,890 (48 µs) | 0.6 (1.8 s) | 7,524 (117 µs) | 6,238 (140 µs) |

| Eight clients | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 265,213 (24 µs) | 69,676 (109 µs) | 38,668 (200 µs) | 28,509 (261 µs) |
| `hop2` | 128,942 (54 µs) | 47,753 (160 µs) | 28,382 (272 µs) | 8,682 (902 µs) |
| `hop3` | 14,861 (523 µs) | 12,314 (611 µs) | 7,735 (1.0 ms) | 1,171 (6.7 ms) |
| `filtered` | 70,840 (108 µs) | 52,380 (147 µs) | 27,704 (279 µs) | 5,611 (1.4 ms) |
| `fof_bought` | 33,754 (226 µs) | 1,260 (5.8 ms) | 13,376 (579 µs) | 1,927 (4.1 ms) |
| `shortest` | 82,860 (73 µs) | 2.3 (3.3 s) | 30,507 (243 µs) | 24,428 (288 µs) |

SoliDB still leads the twelve series, with narrower margins where they were narrow: `hop3` at one client by 4%, `filtered` at one client by 7%. (Memgraph's column is of the texts it had then. With [its own](#results-2026-11-24-memgraph-with-1000-edge-updates-a-second), SoliDB leads ten of the twelve.) Against its own read-only figures it loses 3 to 10% on most series, 18% on `hop1` at eight clients and 24 to 26% on `shortest`. What this run does not cover: more than 1,000 writes a second (on 20,000 people, 5,000 a second cost SoliDB 15 to 40%), inserts and deletes of edges rather than updates, writes in batches (a batch still empties the collection's kept maps), and writes to the vertices.

### Results, 2026-11-24: Memgraph with queries of its own

`results/2026-11-24-graph/memgraph-queries/`: Memgraph alone, the same image, settings, size and protocol as on 2026-11-14, with the texts `engines/bolt.rs` has given it since that day (in [the tables above](#the-six-scenarios)). A reader of the post had answered that a shortest path at 0.6 a second could only be a mistake of ours. It was.

**What Memgraph's plans said** (`EXPLAIN` and `PROFILE` through `mgconsole`, on the loaded graph):

- **`shortest`.** As published, the plan is `ScanAllByLabelProperties (a)`, `BFSExpand`, `Filter (b)`, and the profile names the expansion `SingleSourceShortestPath` with 999,887 hits: a search from the start that reaches every person, 1.65 s, and a filter that keeps one. Naming both ends in a first `MATCH` gives the same plan. With `WITH a, b` between that `MATCH` and the expansion, the operator is `STShortestPath`, a search from both ends, which Memgraph uses only when the target is bound before the expansion (`ExpandVariable::MakeCursor` in its `src/query/plan/operator.cpp`): 1.4 ms for the same two people, seven hops apart.
- **`fof_bought`.** As published, the plan starts from the product, expands to its buyers (152 for the product profiled), walks back one to two `KNOWS` from each of them (`ExpandVariable (b)<-[:KNOWS]-(a)`, 17,130 hits) and filters on the start: 6.6 ms. With the person and the product found first and carried through a `WITH`, the walk leaves from the person (106 people within two hops) and the purchase is an `Expand` to a node already known: 0.15 ms.
- **The hops.** Memgraph already planned `[:KNOWS*1..d]` followed by `WITH DISTINCT b` as one walk that reaches each person once (`PruningBFSExpand`, 1,032 hits for 1,031 people at three hops), not as an enumeration of paths. Its `*BFS` expansion does the same without the `Filter` and the `Distinct` above it, and one hop is a plain pattern.

Each candidate was timed on one connection through `mgconsole`, 4,000 random starts, best of three passes, per request: `hop1` 46.8 µs as published, 45.5 with `*BFS`, 43.2 as a plain pattern; `hop2` 80.2 and 74.5; `hop3` 364 and 353; `fof_bought` 4,127 as published, 111 with `exists(...)` on the purchase, 108 as two `MATCH` clauses with `WITH DISTINCT b` between them, 90 with the text kept. Every form returned the rows of the one it replaces, over those starts and over 303 starts taken among the hubs, 20 of which are on a cycle of at most three edges: the `*BFS` expansion never returns its start, which is why the new texts carry no `b <> a`.

Requests per second, median of the three runs (p50 in parentheses). Memgraph's column is of 2026-11-24, the three others are those of [2026-11-14](#results-2026-11-14), unchanged. Its `filtered` row, whose text did not change, is the check that the two days compare: 12,754 against 12,686 at one client, 55,114 against 55,131 at eight. No request returned a wrong answer (23,247,939 checked).

| One client | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 61,500 (16 µs) | 20,248 (49 µs) | 11,289 (83 µs) | 10,477 (95 µs) |
| `hop2` | 28,341 (35 µs) | 12,613 (79 µs) | 6,837 (144 µs) | 2,527 (396 µs) |
| `hop3` | 2,917 (339 µs) | 2,747 (359 µs) | 1,621 (621 µs) | 313 (3.2 ms) |
| `filtered` | 14,174 (69 µs) | 12,754 (77 µs) | 6,940 (141 µs) | 1,656 (594 µs) |
| `fof_bought` | 6,854 (146 µs) | **10,280** (97 µs) | 2,844 (349 µs) | 428 (2.3 ms) |
| `shortest` | 22,324 (36 µs) | 14,271 (60 µs) | 8,309 (104 µs) | 7,578 (112 µs) |

| Eight clients | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 323,272 (23 µs) | 84,847 (90 µs) | 37,438 (207 µs) | 30,295 (249 µs) |
| `hop2` | 150,343 (50 µs) | 54,422 (140 µs) | 28,481 (272 µs) | 9,648 (809 µs) |
| `hop3` | 16,213 (485 µs) | 13,013 (608 µs) | 8,164 (966 µs) | 1,324 (6.0 ms) |
| `filtered` | 74,274 (103 µs) | 55,114 (140 µs) | 29,014 (267 µs) | 6,721 (1.2 ms) |
| `fof_bought` | 35,730 (215 µs) | **46,534** (166 µs) | 14,469 (534 µs) | 2,102 (3.8 ms) |
| `shortest` | 112,449 (56 µs) | 60,651 (115 µs) | 31,701 (234 µs) | 25,957 (273 µs) |

How to read them:
- **SoliDB leads ten series, Memgraph two.** Memgraph answers `fof_bought` 50% faster at one client and 30% at eight. Against what was published for it, that row is 42 and 33 times higher, and `shortest` about 24,000 times.
- **SoliDB's narrowest leads** are `hop3` at one client, 6% (it was 9%), and `filtered` at one client, 11%. On `shortest` it is 56% ahead at one client and 85% at eight.
- **The hops moved little**: 6% and 11% on `hop1`, 5% and 4% on `hop2`, 3% and −1% on `hop3`, at one and eight clients. Memgraph had not been enumerating paths.
- **Memory.** `memgraph.memory`: the container held 2.04 GB when the run ended, and 4.70 GB at most.
- **This re-run was started without the lock** of "The rules" (18:34 to 18:49 UTC). It was checked afterwards: no compilation ran on the machine in that window, the three runs of every series are within 2.2% of each other, and `filtered` is where it was ten days earlier. Everything below was run under the lock.

### Results, 2026-11-24: Memgraph with 1,000 edge updates a second

`results/2026-11-24-graph/memgraph-writes/`: Memgraph alone with `WRITES=1000`, its new texts, the image, settings and size of [the mixed run of 2026-11-14](#results-2026-11-14-with-1000-edge-updates-a-second), whose three other columns are repeated here unchanged. Every one of the 36 runs applied its 20,000 updates; 22,002,727 answers were checked and none was wrong.

| One client | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 59,642 (16 µs) | 19,874 (49 µs) | 11,054 (86 µs) | 8,659 (112 µs) |
| `hop2` | 26,397 (37 µs) | 11,786 (84 µs) | 6,506 (153 µs) | 2,103 (476 µs) |
| `hop3` | 2,648 (373 µs) | 2,596 (381 µs) | 1,482 (677 µs) | 280 (3.6 ms) |
| `filtered` | 13,240 (74 µs) | 12,077 (82 µs) | 6,592 (150 µs) | 1,291 (761 µs) |
| `fof_bought` | 6,400 (155 µs) | **10,019** (99 µs) | 2,459 (403 µs) | 396 (2.5 ms) |
| `shortest` | 16,890 (48 µs) | 13,443 (64 µs) | 7,524 (117 µs) | 6,238 (140 µs) |

| Eight clients | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 265,213 (24 µs) | 79,960 (95 µs) | 38,668 (200 µs) | 28,509 (261 µs) |
| `hop2` | 128,942 (54 µs) | 50,864 (150 µs) | 28,382 (272 µs) | 8,682 (902 µs) |
| `hop3` | 14,861 (523 µs) | 12,119 (627 µs) | 7,735 (1.0 ms) | 1,171 (6.7 ms) |
| `filtered` | 70,840 (108 µs) | 52,696 (146 µs) | 27,704 (279 µs) | 5,611 (1.4 ms) |
| `fof_bought` | 33,754 (226 µs) | **45,140** (170 µs) | 13,376 (579 µs) | 1,927 (4.1 ms) |
| `shortest` | 82,860 (73 µs) | 57,109 (121 µs) | 30,507 (243 µs) | 24,428 (288 µs) |

With writes too, SoliDB leads ten series and Memgraph two: `fof_bought` by 57% at one client and 34% at eight. `hop3` at one client is a lead of 2% (2,648 against 2,596) and `filtered` at one client of 10%. The writer costs Memgraph 2 to 7% of its read-only figures (`shortest` 6%), where it costs SoliDB 3 to 10% on most series and a quarter on `shortest`. Memory: 2.05 GB at the end, 4.76 GB at most.

### Results, 2026-11-24: a graph five times larger

`results/2026-11-24-graph/5m/`: `PEOPLE=5000000 PRODUCTS=50000 POOL=10000`, which generates 5,000,000 people, 49,913,241 edges and 7,498,811 purchases among 50,000 products. Nothing else changes: the four images and their settings are those of 2026-11-14 (SoliDB is the published `ghcr.io/solisoft/solidb:v2.10.4`, with the same 2 GB per kept map and 2 GB write buffer), Memgraph's texts are the new ones, the containers have 4 cores and 16 GiB, and each series is three runs of 20 s after 5 s of warm-up. The pool of parameter sets grows with the graph, so that the starts cover the same share of it. One database at a time under the lock, 19:29 to 20:42 UTC. The same reader had asked whether a larger graph had been tried.

Requests per second, median of the three runs (p50 in parentheses). 85,447,892 answers were checked and none was wrong, on any engine.

| One client | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 55,255 (17 µs) | 19,098 (52 µs) | 11,087 (85 µs) | 9,302 (107 µs) |
| `hop2` | 26,219 (37 µs) | 11,104 (89 µs) | 6,472 (153 µs) | 2,065 (485 µs) |
| `hop3` | 2,451 (392 µs) | 2,428 (410 µs) | 1,430 (702 µs) | 247 (4.1 ms) |
| `filtered` | 4,159 (71 µs), see below | **11,207** (88 µs) | 6,409 (154 µs) | 1,398 (708 µs) |
| `fof_bought` | 5,941 (167 µs) | **9,543** (104 µs) | 2,471 (401 µs) | 384 (2.6 ms) |
| `shortest` | 18,671 (41 µs) | 12,130 (64 µs) | 7,156 (117 µs) | 6,874 (121 µs) |

| Eight clients | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| `hop1` | 320,547 (24 µs) | 84,534 (91 µs) | 39,430 (197 µs) | 29,260 (258 µs) |
| `hop2` | 142,961 (52 µs) | 51,427 (150 µs) | 28,578 (272 µs) | 8,336 (945 µs) |
| `hop3` | 14,370 (545 µs) | 12,085 (656 µs) | 7,312 (1.1 ms) | 1,134 (7.0 ms) |
| `filtered` | 71,347 (108 µs) | 53,252 (145 µs) | 28,730 (271 µs) | 5,930 (1.3 ms) |
| `fof_bought` | 29,836 (258 µs) | **44,948** (172 µs) | 12,879 (607 µs) | 1,915 (4.1 ms) |
| `shortest` | 98,420 (59 µs) | 50,680 (117 µs) | 30,982 (233 µs) | 24,600 (281 µs) |

| | SoliDB | Memgraph | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|
| Load (at 1M) | 137.1 s (22.2) | 507.5 s (102.5) | 232.8 s (49.6) | 153.5 s (26.9) |
| Memory of its processes at the end | 16.57 GB | 8.96 GB | 9.82 GB | 5.20 GB |
| File cache charged to it at the end | 0.46 GB | 0 | 4.07 GB | 5.01 GB |
| Most the container held | 17.18 GB, its limit | 10.59 GB | 13.91 GB | 14.09 GB |
| On disk after the run (at 1M) | 21.2 GB (6.7) | nothing | 7.2 GB (5.2) | 5.0 GB (1.7) |

How to read them:
- **SoliDB leads eight series, Memgraph three, and one is level.** Memgraph leads `fof_bought` by 61% at one client and 51% at eight (50% and 30% at a million people), and `filtered` at one client by the protocol's median. `hop3` at one client is 2,451 against 2,428, 1%. Where SoliDB leads, it is by 19% (`hop3` at eight clients) to 3.8 times (`hop1` at eight).
- **SoliDB's `filtered` at one client is not one figure.** Its three runs are 331, 4,159 and 14,126 a second, and the median is the middle one, a run during which it was still reading people from disk (p50 71 µs, p99 5.8 ms). The third is 26% above Memgraph and 4% under SoliDB's own figure at a million people. The first run of four other series at one client is low the same way: `hop2` 20,292 then 26,264 and 26,219, `hop3` 481 then 2,451 and 2,514, `fof_bought` 5,375 then 5,941 and 5,950, `shortest` 12,342 then 18,746 and 18,671. Five seconds of warm-up at one client do not fill what SoliDB keeps of a graph this size; the series at eight clients, which follow, vary by 5% at most. The other three engines' first runs are within 5% of their median, except ArangoDB's `hop3` at one client (219, then 247 and 253).
- **SoliDB filled its container.** Its processes held 16.57 GB at the end, of the 17.18 GB (16 GiB) allowed, and the container reached that limit at some point of the run: what was left for the file cache was 0.46 GB, for 21.2 GB on disk. No request failed. Memgraph, which holds the whole graph in memory, held 8.96 GB. This is with the settings of the published run: a block cache of 6 GB (the server's own choice for 16 GiB), a 2 GB write buffer and up to 2 GB per kept map, a limit that is per map and not for the server. Which of them held what was not measured, nor what SoliDB does on this graph with less.
- **Each engine against itself at a million people** (SoliDB against the published image's figures there, Memgraph against its column of the same day): SoliDB −1% to −17% outside `filtered` at one client; Memgraph 0 to −16%; Neo4j +5% to −14%; ArangoDB −3% to −21%. A graph five times larger costs the four of them about the same.
- **Load** takes 4.7 times (Neo4j) to 6.2 times (SoliDB) what a fifth of the graph took. SoliDB still loads first.

What this size does not show: a graph larger than what Neo4j and ArangoDB can hold in memory (7.2 GB and 5.0 GB on disk, in 16 GiB), a run with writes, more than 10,000 starts per scenario, and a warm-up long enough for SoliDB's one-client series to be steady. SoliDB is the image of 2026-11-14, on purpose; 3.0 was not measured here.

### Results, 2026-11-24: ArcadeDB

`results/2026-11-24-graph/arcadedb/`: `./graph.sh arcadedb` at the default size, under the lock, the image and settings of [What runs](#what-runs-1) and [Settings and indexes](#settings-and-indexes). Its column beside the four others, which are those of 2026-11-14 (Memgraph's of 2026-11-24): requests per second, median of the three runs (p50 in parentheses). 16,187,403 answers were checked and none was wrong.

| One client | SoliDB | Memgraph | ArcadeDB | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|---:|
| `hop1` | 61,500 (16 µs) | 20,248 (49 µs) | 22,546 (44 µs) | 11,289 (83 µs) | 10,477 (95 µs) |
| `hop2` | 28,341 (35 µs) | 12,613 (79 µs) | 8,062 (123 µs) | 6,837 (144 µs) | 2,527 (396 µs) |
| `hop3` | 2,917 (339 µs) | 2,747 (359 µs) | 1,338 (741 µs) | 1,621 (621 µs) | 313 (3.2 ms) |
| `filtered` | 14,174 (69 µs) | 12,754 (77 µs) | 7,600 (128 µs) | 6,940 (141 µs) | 1,656 (594 µs) |
| `fof_bought` | 6,854 (146 µs) | 10,280 (97 µs) | 4,099 (244 µs) | 2,844 (349 µs) | 428 (2.3 ms) |
| `shortest` | 22,324 (36 µs) | 14,271 (60 µs) | 12,602 (64 µs) | 8,309 (104 µs) | 7,578 (112 µs) |

| Eight clients | SoliDB | Memgraph | ArcadeDB | Neo4j | ArangoDB |
|---|---:|---:|---:|---:|---:|
| `hop1` | 323,272 (23 µs) | 84,847 (90 µs) | 77,291 (99 µs) | 37,438 (207 µs) | 30,295 (249 µs) |
| `hop2` | 150,343 (50 µs) | 54,422 (140 µs) | 33,137 (227 µs) | 28,481 (272 µs) | 9,648 (809 µs) |
| `hop3` | 16,213 (485 µs) | 13,013 (608 µs) | 5,609 (1.4 ms) | 8,164 (966 µs) | 1,324 (6.0 ms) |
| `filtered` | 74,274 (103 µs) | 55,114 (140 µs) | 29,099 (257 µs) | 29,014 (267 µs) | 6,721 (1.2 ms) |
| `fof_bought` | 35,730 (215 µs) | 46,534 (166 µs) | 17,295 (439 µs) | 14,469 (534 µs) | 2,102 (3.8 ms) |
| `shortest` | 112,449 (56 µs) | 60,651 (115 µs) | 51,334 (129 µs) | 31,701 (234 µs) | 25,957 (273 µs) |

How to read them:
- **ArcadeDB is third on most rows**: ahead of Neo4j on ten series of twelve (behind it on `hop3`, by 17% and 31%), ahead of Memgraph on `hop1` at one client (by 11%), behind SoliDB on all twelve, by 1.7 times (`fof_bought` at one client) to 4.5 times (`hop2` at eight).
- **Load: 245.8 s**, the slowest of the five (SoliDB 23.5 s, Memgraph 101.5 s). It is not its best: the purchases go one batch at a time because concurrent batches conflict (see [ArcadeDB](#arcadedb-arcadedb-in-every-script)), the edges are created through Cypher (`UNWIND … MATCH … CREATE`), and its own importer was not tried.
- **Its texts were chosen at full size.** `ALSO_FLAVORS="cypher sql"` ran each scenario in one language only on the same loaded graph (`arcadedb.cypher.json`, `arcadedb.sql.json`, one run of 10 s): Cypher answers `hop1` 27% faster than its SQL and `filtered` 31%, SQL answers `hop2` 29% faster than Cypher and `hop3` 68%; `fof_bought` and `shortest` are within 1% of each other in the two.
- **A first pass** (`arcadedb-first-texts/`) had `fof_bought` in the SQL that reads each purchase's product: 3,583 a second at one client and 14,191 at eight; the text it has now is 14% and 22% faster. Its five other rows are within 6% of this pass, which is what two starts of the same server differ by here.
- **Memory and disk.** The container held 14.7 GB at most, of which 12.4 GB is the JVM's heap, mapped from shared memory at the size the image gives it whatever it holds; `anon` is 0.46 GB. 1.85 GB on disk, where ArangoDB has 1.7 GB, Neo4j 5.2 GB and SoliDB 6.7 GB.
- **What was read of its plans**, on 200,000 people: the profiles of its Cypher for one and three hops, the filtered traversal, `fof_bought` and the shortest path, and of its SQL for three hops and `fof_bought`. Two things in them decided a text: its Cypher hops expand every path (`EXPAND PATH … [DFS]`) before keeping the distinct people, and its Cypher `fof_bought` with the product matched after the walk expanded every purchase of every person reached.

### Licences

The licence texts were read on 2026-11-14, to check that publishing benchmark results is allowed. None of those read restricts it.

| Software | Licence |
|---|---|
| Neo4j Community | GPLv3 |
| Memgraph Community | BSL 1.1 |
| ArangoDB | BSL 1.1. Its community licence PDF could not be read, so that document is not covered by the statement above. |
| PostgreSQL, the client crates | permissive (the PostgreSQL licence, Apache 2.0, MIT) |
| ArcadeDB | Apache 2.0, read on 2026-11-24 |
| SoliDB | the O'Saasy licence (`LICENCE.md`); its Rust client is MIT |

### Known limits and fairness

- **Cypher asks for paths; SoliDB and ArangoDB do not.** `[:KNOWS*1..3]` matches every path of one to three relationships that repeats no relationship, and `DISTINCT b` reduces them to people afterwards. SoliDB and ArangoDB walk breadth-first with global vertex uniqueness and reach each person once. Memgraph does not enumerate them: its planner turns that text into one walk that reaches each person once (`PruningBFSExpand`, examined on 2026-11-24), and since that day it receives its `*BFS` expansion. Whether Neo4j's planner avoids the enumeration was not examined, and no procedure-based alternative (APOC) was tried.
- **Memgraph's queries were read against its plans; the others' were not.** On 2026-11-24 two of its texts turned out to cost it 40 and 24,000 times what another text costs. Nobody looked at Neo4j's or ArangoDB's plans, or at SoliDB's, with the same question.
- **`fof_bought` is not the same plan everywhere.** SoliDB and ArangoDB first collect the product's buyers, then filter the traversal with `v.n IN buyers`; Neo4j's text extends each path by a `BOUGHT` relationship; Memgraph's walks from the person and checks, for each one reached, an edge to the product it already holds; PostgreSQL joins. SoliDB's and ArangoDB's texts were not searched for a better form.
- **Memgraph runs in memory, with snapshots and the WAL off.** Nothing it loads reaches the disk. The other three store the graph on disk and read it through a cache sized within the same 16 GB.
- **The shortest-path query differs between Neo4j and Memgraph.** Neo4j gets `shortestPath` with `*..15`; Memgraph gets its `*BFS` expansion with the same bound, both ends carried through a `WITH` so that it searches from both. They are different operators. ArangoDB's and SoliDB's `SHORTEST_PATH` are given no bound. PostgreSQL's recursive CTE stops at depth 6 and returns the least depth; the targets are at most four hops away, so the bounds do not change an answer.
- **SoliDB keeps what a traversal reads, and a read-only benchmark favours that.** On the `perf/traversal` branch (module `neighbourhoods` in `src/sdbql/executor/execution/graph.rs`), SoliDB keeps between queries, per collection:
  - where each expanded vertex's edges lead, one map per edge collection and direction (and a second kind that also holds each edge's key);
  - the vertex documents a traversal read, one map per set of fields read.

  A map is valid for one write generation of its collection: any committed write to that collection makes the whole map stale, and the next query starts an empty one. Maps are filled as queries expand vertices, not built ahead. Each map holds at most `SOLIDB_GRAPH_CACHE_MB` (default 256; `0` turns the cache off) by its own estimate of entry sizes; past that, new entries are not kept and nothing is evicted. The limit is per map, not for the whole server.

  This benchmark writes nothing after the load, and its 2,000 parameter sets repeat, so once the maps hold those neighbourhoods and vertices SoliDB can answer from them without reading storage. That is the position an in-memory graph database is in, and the result says nothing about SoliDB on a graph that is written while it is read. The mixed runs above are with 1,000 updates a second. No run with `SOLIDB_GRAPH_CACHE_MB=0` has been made; `graph.sh` does not pass that variable through, so such a run needs the `docker run` line edited.
- **The other engines' caches are warmed by the same repetition.** Every engine sees the same 2,000 requests (10,000 on the larger graph) again and again, and whatever it caches stays warm. How much each gains was not measured.
- **Concurrency stops at 8.** The document benchmark goes to 32; this one runs 1 and 8 by default.
- **Durability plays no part.** Nothing is written during the timed runs. The load is timed and reported, but the engines load under different guarantees (SoliDB's background fsync, Memgraph with no log, PostgreSQL with `synchronous_commit=off`, the others at their defaults), so `load` is not a like-for-like figure.
- **One client library for two servers.** Neo4j and Memgraph are both driven through the `neo4rs` crate. No other Bolt driver was tried.
- **Two sizes.** A million people with about ten `knows` edges each, and [five million](#results-2026-11-24-a-graph-five-times-larger). At five million SoliDB's container reached its 16 GiB, with 21.2 GB on disk; Neo4j's and ArangoDB's data (7.2 GB and 5.0 GB) still fit in theirs, so nothing here measures those two on a graph larger than their memory.

## Time series (`ts.sh`)

The same points and the same five questions against SoliDB, QuestDB and
TimescaleDB, one database at a time, in a container with 4 cores (8 threads)
and 16 GB as everywhere on this page; the client is `solidb-ts`
(`src/ts/`), pinned to other cores.

### The data and the scenarios

1,000 series, one point every 10 seconds for 24 hours: 8,640,000 points
`{series, ts, v}`, loaded in time order from 8 connections in batches of
5,000. Then, at 1 and at 8 clients, 5 s of warm-up and three runs of 20 s
per scenario (the table gives the median run):

| Scenario | What one request asks |
|---|---|
| `range` | count and sum of one series over one hour (360 points) |
| `bucket` | the five-minute averages of one series over six hours (72 rows from 2,160 points) |
| `last` | the latest point of one series |
| `window_all` | count and sum of every series over ten minutes (60,000 points) |
| `insert` | one new point, acknowledged |

Every answer is compared with what the generator computes for it; a
scenario whose first answers are wrong is not timed. None was.

### How each database is used

- **SoliDB** (solistore engine): a `timeseries` collection, persistent
  indexes on `[series, ts]` and `[ts]`, column blocks on `ts`, `series`,
  `v` (`PUT …/blocks`), sealed before the readings (`POST …/blocks/seal`);
  SDBQL over the driver with bind variables. `SOLIDB_TS_BLOCKS=0` runs it
  without the blocks.
- **QuestDB** 10.2.0: `SYMBOL` series, designated timestamp, partitions by
  hour, WAL table; writes over the InfluxDB line protocol on HTTP, reads
  over the PostgreSQL wire with prepared statements, `SAMPLE BY` and
  `LATEST ON`. The harness waits for the WAL to be applied before reading.
- **TimescaleDB** 2.32.0 on PostgreSQL 17.11: a hypertable on `ts`, an index
  on `(series, ts DESC)`, prepared statements, `time_bucket`,
  `synchronous_commit = off`, 4 GB of shared buffers, `ANALYZE` after the
  load.

The exact statements are in each result file (`queries`).

### Results, 2026-11-15

SoliDB is a build of `main` after 2.10.4 (column blocks), not a published
image; its column is a fifth pass, the next day (see "What changed
between the passes"). Requests per second, median of three runs; in
bold the highest of the row.

| scenario | clients | SoliDB | QuestDB | TimescaleDB | p99 µs (S / Q / T) | DB cores (S / Q / T) |
|---|---|---|---|---|---|---|
| range | 1 | **44,200** | 21,040 | 6,510 | 25 / 102 / 184 | 1.1 / 7.9 / 0.9 |
| range | 8 | **211,765** | 62,763 | 27,420 | 88 / 735 / 351 | 5.2 / 7.8 / 7.5 |
| bucket | 1 | **9,693** | 6,598 | 1,200 | 122 / 258 / 1,019 | 0.9 / 8.0 / 1.0 |
| bucket | 8 | **55,174** | 14,105 | 6,779 | 263 / 4,613 / 1,403 | 6.0 / 7.9 / 7.8 |
| last | 1 | **73,110** | 55,114 | 43,336 | 16 / 20 / 26 | 1.1 / 7.8 / 0.6 |
| last | 8 | **393,825** | 338,912 | 159,400 | 33 / 49 / 62 | 6.3 / 7.0 / 6.0 |
| window_all | 1 | **39,369** | 35,839 | 306 | 28 / 32 / 3,487 | 1.1 / 7.9 / 1.0 |
| window_all | 8 | **177,183** | 129,426 | 1,232 | 106 / 571 / 6,866 | 5.2 / 7.5 / 8.0 |
| insert | 1 | **68,779** | 45,147 | 25,437 | 18 / 29 / 64 | 1.2 / 7.7 / 0.8 |
| insert | 8 | **291,008** | 250,359 | 82,846 | 109 / 124 / 190 | 5.9 / 7.2 / 6.6 |

Load: QuestDB 6.65 M points/s (1.3 s), SoliDB 1.74 M (5.0 s, the sealing
of blocks included), TimescaleDB 1.17 M (7.4 s). On disk after the run, the
points of the `insert` scenario included: TimescaleDB 3.2 GB, QuestDB
4.0 GB, SoliDB 6.8 GB (5.3 GB of tables, 1.2 GB of log not yet flushed;
`solidb.disk_detail`). Each inserted what its rate allowed: about 28 M
points in QuestDB's directory, 32 M in SoliDB's, 16 M in TimescaleDB's.
After the shorter run below, which inserts nothing, and with the first
pass's build: 2.1, 0.6 and 4.6 GB.

What the table says, and what it does not:

- SoliDB leads the ten rows. QuestDB loads 3.8 times faster and takes
  less disk.
- `last` is read from the column blocks here, because the readings follow
  a load and a seal: every point is in a block. With points arriving, the
  newest are outside the blocks and the `[series, ts]` index answers, as
  it did in the fourth pass: 59,453 and 308,119 requests/s, which at 8
  clients is 10% under QuestDB's figure.
- SoliDB's processor use went up with the third pass: a connection that
  was just answered stays awake for its next request, so one client keeps
  a core busy (1.1) where it used half of one.
- Without column blocks SoliDB 2.10.4 answered `range` at 925/s, `bucket`
  at 163/s and `window_all` at 9.7/s (one 10 s run each, same data): the
  blocks are what this table measures on those three rows.
- QuestDB keeps its workers spinning: it uses its 8 threads at one client.
  The other two use one core there.
- A point inserted is in SoliDB's and TimescaleDB's answers at once; in
  QuestDB's once its WAL is applied.
- The readings follow a load and a seal: no point arrives while a reading
  runs, so nothing is outside the blocks. Under ingestion the newest points
  (up to about 1,500) are read as documents.

### What changed between the passes

The first pass had SoliDB at 9.3 GB on disk, 1.09 M points/s loaded, and
behind QuestDB on `last` and `insert` at 8 clients (289,577 and 204,467).

- **Disk.** 3.1 GB of the directory was dead log: solistore kept a retired
  WAL file, at its full length, to write over, and with the 2 GB write
  buffer of this benchmark a WAL is 1.5 GB. Above a 256 MiB buffer SoliDB
  no longer keeps one. Found with `<cfg>.disk_detail`, which `ts.sh` now
  writes.
- **An index that was only written.** With column blocks every question
  that names no series is answered from the blocks, and what no block
  covers is read by key. The adapter no longer creates the index on `ts`
  alone when blocks are on (`SOLIDB_TS_INDEX=1` does; without blocks it is
  always created). Same answers and rates, load 1.07 → 1.20 M points/s.
- **Workers that slept between requests.** On `insert` at 8 clients the
  server used 3.5 of its 8 threads and made one futex call per request,
  86% of them tokio's workers parking and waking each other. A connection
  answered within 40 µs now stays awake that long for its next request,
  while the active connections are no more than the workers. `insert` at 8
  clients 218,524 → 271,524, `last` 285,331 → 306,936, every row at one
  client up 2 to 9%; the p99 of `range` and `window_all` at 8 clients went
  from 67 and 72 µs to 88 and 103. The main benchmark at 32 clients, where
  connections outnumber workers, is unchanged within a run's noise (one
  10 s run per row: get 822k both ways, index reads and joins −2 to −5%,
  inserts and updates +4 to +16%).

- **The load.** Three things. A `timeseries` collection now takes the
  write path that stores documents without decoding them, which only
  plain collections took; a document given no key gets one made for it,
  and the write no longer reads that key back first; and the blocks are
  sealed several at a time, on several threads, when whole blocks wait:
  1.9 of the load's 6.5 s were spent waiting for one sealing thread after
  the last insert. A block's columns are also read from the stored bytes
  instead of decoded documents. Load 1.17 → 1.74 M points/s, `insert` at
  one client 63,040 → 68,779, at 8 clients 271,524 → 291,008.

- **`last`.** The newest point of a series is the last row of its run in
  a block: when the blocks hold every document it is read there, with no
  index walked and no document read (59,453 → 73,110 and 308,119 →
  393,825). Two points of the series at the newest instant, or points not
  yet sealed, and the index answers.

Not in these figures: solistore applying a batch's entries to its memtable
in key order (its pull request 17, merged, not released), measured at +18% on the
load before the sealing change.

Tried and not kept: tasks that only yield, one per worker (the p99 of
`range` and `window_all` tripled); fewer workers as a default
(`SOLIDB_WORKER_THREADS=6` gives the same `insert` at 8 clients and costs
13 to 17% on reads at 32 clients; it remains as a setting); compaction and
sealing threads at a lower priority (no effect); smaller write buffers (the
load halves).

### With values that round (`TS_VALUES=thirds`)

The values above are whole numbers, whose sums are exact in floating point
whatever the method. SoliDB's `SUM` is exact by construction and the blocks
keep exact subtotals, so the fair question is what happens when sums round.
Same data with every value divided by three, the three aggregations, three
runs of 20 s:

| scenario | clients | SoliDB | QuestDB | TimescaleDB |
|---|---|---|---|---|
| range | 1 | **40,967** | 18,280 | 6,719 |
| range | 8 | **204,137** | 50,137 | 28,070 |
| bucket | 1 | **9,677** | 6,292 | 1,236 |
| bucket | 8 | **53,547** | 14,698 | 6,883 |
| window_all | 1 | **36,284** | 36,082 | 308 |
| window_all | 8 | **180,358** | 127,314 | 1,236 |

`window_all` at one client is a tie; the rest keeps its order. (A version of
the blocks that kept float subtotals, usable only when exact, answered
`window_all` at 3,732/s here.) Results in
`results/2026-11-15-timeseries/thirds/`.

### Running it

```bash
cargo build --release --bin solidb-ts
./ts.sh all                       # the three, one after another
TS_VALUES=thirds ./ts.sh all      # with values whose sums round
SERIES=100 HOURS=2 WARM=1 SECS=3 RUNS=1 ./ts.sh all    # a smoke pass
```

Results: `results/2026-11-15-timeseries/` (per database: the JSON with every
run, the client log, the container's description, the size on disk).
InfluxDB 3 Core, on the list of card #795, is not wired in.

## Columnar (`col.sh`)

One wide table of events and four analytical questions against SoliDB and
ClickHouse, one database at a time, in a container with 4 cores (8 threads)
and 16 GB; the client is `solidb-col` (`src/col/`), pinned to other cores.
DuckDB runs inside the harness, on the databases' cores (see below).

### The data and the scenarios

10,000,000 rows `{ts, user, country, device, amount, bytes}`: one row every
100 ms, 100,000 users, 50 countries, 5 devices, amounts that are quarters of
whole numbers. Loaded from 8 connections, 20,000 rows at a time, as JSON
over HTTP on both sides. Then, at 1 and at 4 clients, 5 s of warm-up and
three runs of 20 s per scenario (the table gives the median run):

| Scenario | What one request asks |
|---|---|
| `filter_agg` | count and sum of the amounts of one country (200,000 rows) |
| `group_all` | per country, the count and the sum of bytes (every row, 50 groups) |
| `window_group` | per device, the count and the sum of bytes over a twentieth of the time span (500,000 rows) |
| `top_users` | the ten users with the largest total amount (every row, 100,000 groups) |

Every answer is compared with the generator's; none was wrong.

### How each database is used

- **SoliDB** (solistore engine): a columnar collection created over HTTP,
  rows inserted through `…/columnar/events/insert`, SDBQL over the driver
  with bind variables.
- **ClickHouse** 26.10.4: `MergeTree ORDER BY (country, ts)`, the two string
  columns `LowCardinality`, `INSERT … FORMAT JSONEachRow` over HTTP,
  `OPTIMIZE TABLE … FINAL` after the load, SQL over HTTP with the values
  written in it, defaults otherwise. The order suits `filter_agg`.

### Results, 2026-11-15

SoliDB is a build of `main` after 2.10.4 with columnar blocks, not a
published image. Requests per second, median of three runs.

| scenario | clients | SoliDB | ClickHouse | DuckDB | p50 ms (S / C / D) | DB cores (S / C) |
|---|---|---|---|---|---|---|
| filter_agg | 1 | **697** | 562 | 212 | 1.4 / 1.7 / 4.7 | 1.0 / 2.0 |
| filter_agg | 4 | **2,616** | 1,307 | 230 | 1.5 / 2.9 / 17.9 | 3.9 / 5.9 |
| group_all | 1 | **239** | 47.0 | 153 | 4.0 / 20.8 / 6.5 | 7.2 / 7.2 |
| group_all | 4 | **231** | 50.3 | 168 | 20.8 / 79.0 / 24.0 | 6.3 / 7.9 |
| window_group | 1 | **991** | 120 | 640 | 1.0 / 8.3 / 1.5 | 1.4 / 4.1 |
| window_group | 4 | **3,196** | 193 | 1,397 | 1.2 / 20.2 / 2.6 | 4.3 / 7.4 |
| top_users | 1 | **39.1** | 20.4 | 19.9 | 25.5 / 48.6 / 50.2 | 6.5 / 7.4 |
| top_users | 4 | **49.3** | 21.1 | 23.4 | 94.5 / 187.3 / 169.7 | 6.7 / 7.9 |

Load: DuckDB 1.9 s (5.18 M rows/s, its appender, in process), SoliDB 7.1 s
(1.41 M rows/s), ClickHouse 7.2 s (1.38 M rows/s), the last two as JSON
over HTTP. SoliDB 2.10.4 answered each of the four at 0.4 requests/s on one
million rows (2.4 s a query, one 5 s run each) and loaded 344,000 rows/s.

What the table says, and what it does not:

- SoliDB leads the eight rows: over ClickHouse by 24% (`filter_agg` at 1
  client) to 16 times (`window_group` at 4), over DuckDB by 38%
  (`group_all` at 4) to 11 times (`filter_agg` at 4).
- DuckDB loads 3.7 times faster than either server, through an interface
  the servers do not have.
- `group_all` and `window_group` were measured twice. The first SoliDB
  build read a block's rows one by one for a key of strings and compared
  every row of every block with the bounds of the window: 53 and 189
  requests/s at one client, behind DuckDB on both. It now adds a block's
  columns into arrays indexed by the string's code, and lets a block's
  smallest and largest value answer a comparison for the whole block.
- Disk is not compared: at the end of the run SoliDB's rows were still in
  its write buffer and log (its directory held 320 MiB of pre-allocated
  log), ClickHouse's directory 1.5 GB with its own log tables.
- SoliDB keeps every block decoded in memory, with the ids of its rows:
  1.4 GB of resident memory for these ten million rows, and no ceiling on
  it yet.
- Four questions, one table, one order for ClickHouse's table, default
  settings. No join, no window function, no table larger than memory.

### DuckDB

`./col.sh duckdb` runs DuckDB 2.0.0 inside the harness, through the `duckdb`
crate's bundled build: no container and no network between a question and
its answer, the harness pinned to the databases' cores, 8 threads and 16 GB
set in DuckDB itself, rows loaded with its appender from 8 connections, the
table checkpointed after the load, prepared statements. Same four
questions, same checks, no wrong answer. Its processor time is not
measured (it is the harness's own process).

Its first figures here were 4 to 14 times lower (`top_users` at 1.4
requests/s) and were published as not vouched for. The cause was this
benchmark's build: `debug = 1` in `[profile.release]` reaches build scripts
as `DEBUG`, which `libduckdb-sys` reads as "build DuckDB's Debug type",
assertions and verification passes included. `Cargo.toml` now turns debug
info off for that one package; the figures above are from the Release type.

### With amounts that round (`COL_VALUES=thirds`)

Quarters add up exactly in floating point; thirds do not. Three runs of
20 s for SoliDB and DuckDB, one of 10 s for ClickHouse:

| scenario | clients | SoliDB | ClickHouse | DuckDB |
|---|---|---|---|---|
| filter_agg | 1 | **700** | 567 | 173 |
| filter_agg | 4 | **2,489** | 1,314 | 185 |
| group_all | 1 | **240** | 46.9 | 153 |
| group_all | 4 | **232** | 50.2 | 168 |
| window_group | 1 | **996** | 121 | 640 |
| window_group | 4 | **3,227** | 193 | 1,357 |
| top_users | 1 | **21.7** | 20.4 | 18.8 |
| top_users | 4 | **26.7** | 20.9 | 22.2 |

`top_users` is the row that depends on it: SoliDB keeps a plain sum and the
total of what its additions rounded away per user, which together are the
exact sum, and falls back to exact accumulators when that total itself
rounds. A compilation ran on the host for 20 s early in SoliDB's pass
(during `filter_agg`); its figures there match the pass above. Results in
`results/2026-11-15-columnar/thirds/`.

### Running it

```bash
cargo build --release --bin solidb-col
./col.sh all
COL_VALUES=thirds ./col.sh all
ROWS=1000000 WARM=1 SECS=5 RUNS=1 ./col.sh all    # a smaller pass
```

## SoliDB 2.7.2, and why its image was rebuilt

The first run also measured SoliDB 2.7.2, before the fixes this benchmark led to in 2.7.3 (the two-sided range read as one interval, the full-scan COLLECT that streams). Those figures are in `results/2026-11-08/solidb-2.7.2/`.

The published `ghcr.io/solisoft/solidb:v2.5.0` through `v2.7.2` images do not start.
- **The cause:** the release binary is built on `ubuntu-latest` (glibc 2.39), and the Dockerfile's base, `debian:bookworm-slim`, has glibc 2.36.
- **The workaround:** `solidb-image.sh` builds the 2.7.2 run's image from the official release binary, checked against the SHA-256 GitHub records, on `debian:trixie-slim`.
- **Fixed in 2.7.3.** That release ships a working image, which `run.sh` uses by default.

## Vector search (`vec.sh`)

The same vectors and the same nearest-neighbour searches against SoliDB,
PostgreSQL with pgvector and LanceDB (card #979). `solidb-vec` generates
the vectors (clustered around 100 centres, normalised), computes the exact
ten nearest neighbours of every query by brute force, plain and within one
of ten categories, then measures each engine: recall@10 over every query,
then requests/s and latency at each `ef` and concurrency. A faster search
with a lower recall is not faster at the same thing: read the two together.

- **SoliDB**: documents `{id, cat, emb}`, an HNSW index on `emb` created
  after the load, `VECTOR_SEARCH` over the driver with `ef` (and a
  `filter` on `cat`).
- **pgvector**: `items(id, cat, emb vector(dim))`, an HNSW index with
  `vector_cosine_ops` built after the load, an index on `cat`,
  `hnsw.ef_search` per search and `hnsw.iterative_scan = relaxed_order`.
- **LanceDB**: a library in its client's process, measured by
  `vec_lance.py` on what `solidb-vec --engine dump` writes; IVF_HNSW_SQ, a
  prefilter on `cat`. From Python: at several threads it measures its
  client as much as its engine.

SoliDB and LanceDB run in a systemd scope with the limits of pgvector's
container (`DB_CPUS`, `DB_MEM`, no swap).

```bash
cargo build --release --bin solidb-vec
SOLIDB_BIN=../../target/release/solidb LANCE_PYTHON=python3 ./vec.sh all
N=20000 DIM=64 QUERIES=200 SECS=3 RUNS=1 ./vec.sh all     # a smoke pass
```

Results: `results/2026-11-18-vec-1m/` (1,000,000 × 128, the blog post's
figures) and `results/2026-11-18-vec-prelim/` (300,000 × 128, before the
fixes of cards #983 and #984), each with its notes.

## ArcadeDB (`arcadedb`, in every script)

ArcadeDB is one server for documents, a graph, time series and vectors, as SoliDB is, so it was given a place in the five harnesses above: `./run.sh arcadedb` and `arcadedb-durable`, `./bank.sh arcadedb` and `crash-arcadedb`, `./graph.sh arcadedb`, `./ts.sh arcadedb`, `./vec.sh arcadedb`. It is in no `all`: each is run by name. Version 26.11.1, image `arcadedata/arcadedb@sha256:22a04989…`, Apache 2.0. The blog post is [SoliDB against ArcadeDB](https://solidb.solisoft.net/blog/solidb-against-arcadedb).

**How it is run, everywhere:**
- over its HTTP API (`/api/v1/query` for reads, `/api/v1/command` for writes and scripts, basic authentication, keep-alive connections), in its SQL, in openCypher where that is faster, and over the line protocol for time series points;
- `arcadedb.server.mode=production`, `arcadedb.maxPageRAM=8192`. Its page cache lives inside the JVM heap, which the image sizes at 75% of the container (12 GB of the 16), and the collector maps that heap from shared memory: after the graph run the container's `anon` reads under 0.5 GB and its `shmem` 12.4 GB;
- `arcadedb.txWalFlush=0` where the others run without an fsync at commit, and `2`, an fsync, in `arcadedb-durable` and in the bank (production mode alone would set 1, a flush without fsync). The server's log says which one it took;
- properties declared with their types before any index: an index on an undeclared property has string keys;
- its root password must have eight characters, so the scripts give it `benchbench1`.

**SoliDB's column** in the tables below is 2.16.0, the latest image published (`ghcr.io/solisoft/solidb:v2.16.0`; 3.0.0 has no image), measured the same night with the same harness binaries: `./run.sh solidb-solistore solidb-solistore-durable`, `./graph.sh solidb`, `./ts.sh solidb`, `./bank.sh solidb-main crash-solidb` on that image, and `./vec.sh solidb` on the server binary taken out of it, since that script runs SoliDB in a systemd scope. Every configuration ran alone, one after the other, under the machine's benchmark lock, in the night of 2026-11-24 to 25.

**Where the results are.** `results/2026-11-24-arcadedb/`: `docs/`, `bank/`, `ts/`, `vec/`, `vec-post/` and `vec-post-30/` are the passes the tables report, `solidb-2.16.0/` is SoliDB's side, and each first pass that was set aside keeps its files under the name of what was wrong with it (`bank-plain-audit/`, `ts-not-compacted/`, `vec-flat/`, `vec-flat-post/`). The graph is in `results/2026-11-24-graph/arcadedb/`, with its own first passes beside it (`arcadedb-failed-load/`, `arcadedb-first-texts/`).

### What reading its plans and its documentation changed

Each of these was found after a first pass, and each first pass would have published a figure that was ours and not ArcadeDB's.

- **Graph, the load.** Eight loaders send batches of 2,000 edges. A batch of purchases writes the edge lists of most of the 10,000 products, so two batches sent together are always in conflict: one commits, the other is sent again. At a million people one batch was given up after 20 attempts, and the pass was thrown away (the hops were right, `fof_bought` was wrong 16 times at one client). Purchases now go one batch at a time and a batch that loses is sent again up to 500 times. ArcadeDB's load figure is therefore one writer's for 13% of the edges, and no importer of its own was tried.
- **Graph, `fof_bought`.** Seven texts were timed on 200,000 people, the same answers from all. Matching the person and the product first and asking for the purchase as a pattern on the product held (`… WHERE b <> a AND (b)-[:BOUGHT]->(p)`) takes 369 µs a request; the SQL sent in the first pass (`… WHERE n <> :n AND out('BOUGHT').n CONTAINS :product`, which reads the product of every purchase) 461. Its profile of the hops in Cypher shows `EXPAND PATH … [DFS]`, every path and then the distinct people, which is why two and three hops go in SQL (`TRAVERSE … STRATEGY BREADTH_FIRST`).
- **Bank, the auditor.** The harness sums every balance while transfers run, and the total must be the one loaded. A `SELECT sum(balance) … FROM accounts` reads each page as it stands when the scan reaches it. With 10,000 accounts, on several pages, 5,839 totals of 6,144 were wrong at one client (`bank-plain-audit/`), and on a trial as many in a transaction begun at `REPEATABLE_READ`. With 10 accounts none was, and none on a trial with 1,000, which is how a small pass missed it. The read that is right locks the type for its transaction (`BEGIN; LOCK TYPE accounts; …`), transfers wait for it, and that is the auditor's read in the figures below. No transfer was ever lost or doubled, with either read.
- **Time series, the layout.** Points land in a mutable part that the server seals into blocks once a minute, and its documentation says to run `COMPACT TIMESERIES TYPE` after a bulk load and to cut blocks at the width of the buckets most asked for (`COMPACTION_INTERVAL`): "only sealed blocks are answered from their statistics". The first pass did neither (`ts-not-compacted/`). SoliDB's adapter seals its own blocks after the load, so ArcadeDB's now compacts, with blocks cut at five minutes and the default number of shards. The adapter's header has what each layout gave on a trial.
- **Documents, the join.** Its SQL has no JOIN. One statement with a subquery per order scans the customers for each (14.8 ms on 5,000 customers, read in its profile); a script of three statements reads the 20 orders, their customers through the index, and joins the two lists (0.6 ms). The script is what is sent. Eight and 32 buckets per type instead of one were tried for the concurrent inserts, on 200,000 documents: no difference (4,527 and 4,389 inserts a second at 32 clients, 4,660 with one).
- **Vectors, the index.** Its index is one layer by default, which its documentation recommends under 100,000 vectors; above, it recommends `addHierarchy: true`. The first pass had the default: recall@10 of 0.467 at `ef` 40 (`vec-flat/`). With the layers, 0.719, and a search 19% to 33% faster.
- **Vectors, the filtered search.** Its documented form hands the search the records it may return (`filter: (SELECT @rid FROM items WHERE cat = :cat)`). A filter that keeps less than 20% of the vectors (`vectorIndex.prefilterMaxSelectivity`) is then scored record by record, with no walk of the graph: exact, and 160 ms a search for a category of 100,000. With that setting lowered to 5%, on a trial, the search walks the graph and takes 112 ms, the time going to the subquery that lists the category. So the form was measured beside another one, which asks the plain search for more neighbours than wanted and keeps those of the category (`ARCADE_FILTER=post`): see [the vectors](#arcadedb-on-vectors-vecsh) below.

### ArcadeDB on documents (`run.sh`)

`results/2026-11-24-arcadedb/docs/` and `solidb-2.16.0/docs/`: a million orders, the scenarios and timings of [Data and scenarios](#data-and-scenarios). Requests per second, median of three runs of 20 s (p50 in parentheses). ArcadeDB answered 13,051,376 requests and SoliDB 107,944,489; none was wrong and none failed.

| | SoliDB 2.16.0 | ArcadeDB |
|---|---:|---:|
| load, 8 connections (documents/s) | 489,239 | 148,029 |
| `get`, 1 client | 64,751 (15 µs) | 25,306 (38 µs) |
| `get`, 32 clients | 811,340 (37 µs) | 77,602 (407 µs) |
| `by_customer`, 1 client | 24,602 (40 µs) | 8,967 (110 µs) |
| `by_customer`, 32 clients | 222,469 (136 µs) | 34,992 (903 µs) |
| `recent`, 1 client | 14,517 (67 µs) | 5,337 (186 µs) |
| `recent`, 32 clients | 125,002 (251 µs) | 22,351 (1.4 ms) |
| `join`, 1 client | 13,368 (74 µs) | 2,974 (331 µs) |
| `join`, 32 clients | 75,867 (414 µs) | 10,531 (3.0 ms) |
| `insert`, 1 client | 40,923 (23 µs) | 5,883 (161 µs) |
| `insert`, 32 clients | 146,239 (147 µs) | 6,569 (4.8 ms) |
| `update`, 1 client | 41,938 (23 µs) | 7,878 (128 µs) |
| `update`, 32 clients | 209,424 (120 µs) | 9,067 (2.8 ms) |
| `aggregate`, 1 client | 24.6 (40.4 ms) | 20.1 (49.2 ms) |
| **with an fsync at every commit** | `solidb-solistore-durable` | `arcadedb-durable` |
| load, 8 connections (documents/s) | 384,001 | 141,201 |
| `insert`, 1 client | 23,431 (39 µs) | 4,232 (227 µs) |
| `insert`, 32 clients | 81,184 (295 µs) | 7,023 (4.5 ms) |
| `update`, 1 client | 23,701 (38 µs) | 5,191 (179 µs) |
| `update`, 32 clients | 96,906 (290 µs) | 10,315 (2.6 ms) |

How to read them:
- **SoliDB is ahead on every row**: 2.6 to 4.5 times on the reads at one client, 5.6 to 10.5 times on them at 32, 5.3 to 23 times on the writes, 3.3 times on the load. The closest row is the aggregate over the million orders, 40.4 ms against 49.2.
- **ArcadeDB's writes do not gain from clients**: 5,883 inserts a second from one and 6,569 from 32, 7,878 updates and 9,067. Its reads gain 3.1 to 4.2 times from 32 clients on four cores (eight threads), SoliDB's 5.7 to 12.5 times.
- **An fsync at every commit costs ArcadeDB 28% and 34% at one client and nothing at 32** (7,023 inserts against 6,569, 10,315 updates against 9,067: at 32 clients something else than the disk bounds its writes). It costs SoliDB 43% at one client and 44% to 54% at 32.
- **Spread.** SoliDB's three runs of `insert` at 32 clients gave 173,598, 138,909 and 146,239, as on earlier passes of this harness; ArcadeDB's `update` at 32 gave 9,067, 9,135 and 7,752.
- **On disk after the load**: SoliDB 411 MB, ArcadeDB 739 MB.
- **The two clients are not the same kind.** SoliDB is driven through its native driver (MessagePack on a socket), ArcadeDB through HTTP and JSON, the API its documentation presents first. Its PostgreSQL wire protocol, its gRPC API and its Java API were not tried.

### ArcadeDB in the bank (`bank.sh`)

`results/2026-11-24-arcadedb/bank/` and `solidb-2.16.0/bank/`: the transfers, checks and series of [Transactions: the bank](#transactions-the-bank-banksh), every commit fsynced on both (`txWalFlush=2`, `SOLIDB_DURABILITY=full`). ArcadeDB has two modes: `script`, the three statements between `BEGIN` and `COMMIT` in one `sqlscript` command, and `session`, an HTTP transaction of five requests. Beside each is SoliDB's mode of the same shape. Transfers per second, median of three runs of 20 s (p50; p99).

| | 10,000 accounts, 1 client | 10,000 accounts, 32 clients | 10 accounts, 32 clients |
|---|---:|---:|---:|
| **One request per transfer** | | | |
| SoliDB `run` (driver) | 16,637 (56 µs; 92 µs) | 99,148 (269 µs; 1.0 ms) | 31,660 (252 µs; 4.8 ms) |
| ArcadeDB `script` (HTTP) | 4,996 (167 µs; 1.7 ms) | 10,242 (2.8 ms; 4.9 ms) | 8,724 (2.3 ms; 13.0 ms) |
| **Five requests per transfer** | | | |
| SoliDB `driver` | 8,742 (103 µs; 172 µs) | 64,186 (447 µs; 1.1 ms) | 18,466 (415 µs; 8.2 ms) |
| SoliDB `query` (HTTP) | 4,108 (239 µs; 335 µs) | 20,898 (1.4 ms; 3.2 ms) | 8,610 (953 µs; 17.6 ms) |
| ArcadeDB `session` (HTTP) | 3,648 (232 µs; 1.8 ms) | 9,270 (3.1 ms; 5.8 ms) | 3,410 (3.0 ms; 86.2 ms) |

| Crash (`kill -9` while 32 clients transfer) | Kills | Transfers acknowledged | Acknowledged, then lost | Accounts off | Ready again (median) |
|---|---:|---:|---:|---:|---:|
| `crash-solidb` | 20 | 860,522 | 0 | 0 | 221 ms |
| `crash-arcadedb` | 20 | 111,260 | 0 | 0 | 1,376 ms |

How to read them:
- **Both keep the money.** Every check of the harness holds on both in every run: the total, no overdraft, each balance against the acknowledged transfers and against the ledger, and no acknowledged transfer lost in 20 kills each.
- **ArcadeDB's audit is right only with the lock** (see [above](#what-reading-its-plans-and-its-documentation-changed)): with the plain `SELECT sum(balance)`, 89% to 99% of the audits saw a wrong total in each of the four series at 10,000 accounts (5,839 of 6,144 in the first). With `LOCK TYPE accounts` none of 35,464 did. That read makes transfers wait: the p99 of a transfer at one client goes from 265 µs to 1.7 ms, and the series lose 2% to 12% (`bank-plain-audit/` has the figures without it). SoliDB's auditor is one query with no lock, and none of its 43,664 audits was off.
- **One request per transfer**: SoliDB 3.3 times ArcadeDB at one client, 9.7 times at 32, 3.6 times when every transfer contends.
- **Five requests, both over HTTP**: 13% apart at one client (4,108 against 3,648), 2.3 and 2.5 times at 32 clients. Over its driver SoliDB is 2.4, 6.9 and 5.4 times ArcadeDB's session.
- **How each handles two transfers on one account.** ArcadeDB refuses the second at its commit (`ConcurrentModificationException`, retried by the harness): 0.08 conflicts per commit in `script` on 10 accounts, 2.97 in `session`, whose transactions stay open across five requests. SoliDB makes the second wait for the lock (`SOLIDB_TX_LOCK_WAIT_MS`): 0.00 conflicts per commit in every series.
- **After a kill** ArcadeDB answers again in 1.4 s (median of 20), SoliDB in 0.2 s.

### ArcadeDB on the graph (`graph.sh`)

ArcadeDB's column beside Memgraph's, Neo4j's and ArangoDB's is [above](#results-2026-11-24-arcadedb), where SoliDB's is the image of 2026-11-14. This is the same pass beside SoliDB 2.16.0 of the same night (`solidb-2.16.0/graph/`): a million people, requests per second, median of three runs (p50; p99). 50,680,811 answers checked for SoliDB and 16,187,403 for ArcadeDB, none wrong.

| | SoliDB 2.16.0, 1 client | ArcadeDB, 1 client | SoliDB 2.16.0, 8 clients | ArcadeDB, 8 clients |
|---|---:|---:|---:|---:|
| `hop1` | 60,364 (16 µs; 21 µs) | 22,546 (44 µs; 54 µs) | 334,824 (23 µs; 33 µs) | 77,291 (99 µs; 196 µs) |
| `hop2` | 26,784 (37 µs; 60 µs) | 8,062 (123 µs; 195 µs) | 143,510 (53 µs; 112 µs) | 33,137 (227 µs; 548 µs) |
| `hop3` | 2,840 (348 µs; 719 µs) | 1,338 (741 µs; 1.4 ms) | 15,842 (497 µs; 1.0 ms) | 5,609 (1.4 ms; 3.4 ms) |
| `filtered` | 14,290 (68 µs; 116 µs) | 7,600 (128 µs; 224 µs) | 73,836 (104 µs; 211 µs) | 29,099 (257 µs; 649 µs) |
| `fof_bought` | 6,770 (147 µs; 214 µs) | 4,099 (244 µs; 434 µs) | 34,620 (221 µs; 469 µs) | 17,295 (439 µs; 1.1 ms) |
| `shortest` | 20,623 (39 µs; 184 µs) | 12,602 (64 µs; 267 µs) | 110,522 (56 µs; 298 µs) | 51,334 (129 µs; 558 µs) |

- **SoliDB is ahead on the twelve series**, by 1.6 times (`shortest` at one client) to 4.3 times (`hop1` and `hop2` at eight).
- **Load**: 15.3 s against 245.8 s, which is not ArcadeDB's best (one writer for the purchases, no importer tried).
- **Disk**: ArcadeDB 1.85 GB, SoliDB 4.67 GB (6.7 GB for the image of 2026-11-14).

### ArcadeDB on time series (`ts.sh`)

`results/2026-11-24-arcadedb/ts/` and `solidb-2.16.0/ts/`: 8,640,000 points of 1,000 series, the scenarios of [Time series](#time-series-tssh). ArcadeDB has a `TIMESERIES TYPE` with the series as a tag, written over the InfluxDB line protocol, read in SQL (its plans push the three aggregates down to the storage) and through its `latest` endpoint for `last`. Requests per second, median of three runs of 20 s (p50); every answer checked, none wrong.

| | SoliDB 2.16.0 | ArcadeDB | ArcadeDB, first pass: no interval, not compacted |
|---|---:|---:|---:|
| load (points/s) | 1,882,352 (4.6 s) | 2,464,069 (3.5 s) | 3,676,950 (2.3 s) |
| `range`, 1 client | 42,840 (23 µs) | 785 (1.3 ms) | 534 (2.0 ms) |
| `range`, 8 clients | 199,048 (37 µs) | 1,163 (6.8 ms) | 837 (9.4 ms) |
| `bucket`, 1 client | 9,323 (107 µs) | 182 (5.6 ms) | 198 (5.2 ms) |
| `bucket`, 8 clients | 51,822 (148 µs) | 262 (30.3 ms) | 308 (26.0 ms) |
| `window_all`, 1 client | 36,783 (27 µs) | 2,731 (364 µs) | 868 (1.1 ms) |
| `window_all`, 8 clients | 161,606 (44 µs) | 3,042 (2.5 ms) | 1,226 (6.3 ms) |
| `last`, 1 client | 68,271 (14 µs) | 5,402 (50 µs) | 17,011 (50 µs) |
| `last`, 8 clients | 379,478 (20 µs) | 20,243 (100 µs) | 68,551 (103 µs) |
| `insert`, 1 client | 66,015 (14 µs) | 26,838 (36 µs) | 26,458 (37 µs) |
| `insert`, 8 clients | 283,469 (22 µs) | 84,265 (86 µs) | 84,908 (86 µs) |

How to read them:
- **ArcadeDB loads faster**: 2.46 million points a second against 1.88, its compaction included (1.2 s of the 3.5) as SoliDB's sealing is in its 4.6 s. Without the compaction, 3.68 million. SoliDB's load was already behind QuestDB's (6.65 million, above).
- **SoliDB answers every question faster**: 55 and 171 times on an hour of one series, 51 and 198 times on its five-minute averages, 13 and 53 times on ten minutes of every series, 2.5 and 3.4 times on single inserts. An ArcadeDB block holds the points of every series of its shard, and on the trials no layout did much for a question about one series; SoliDB's blocks keep each series as a run, with subtotals.
- **`last` is the row its layout cost.** Compacted with five-minute blocks, half of the requests still take 50 µs and at least one in ten takes over 0.5 ms (p90 525 µs at one client), and the rate falls from 17,011 to 5,402. The cause was not looked for. SoliDB is 12.6 and 18.7 times the compacted figure, 4.0 and 5.5 times the first pass's.
- **The compaction and the interval gave it** 47% and 39% on `range`, 3.1 and 2.5 times on `window_all`, and took 8% and 15% from `bucket`: each column is the better one for some rows, and both are here for that reason.
- **Disk after the run**: ArcadeDB 0.51 GB (half of it its transaction log), SoliDB 6.3 GB (0.9 GB of it log not yet flushed). Each inserted what its rate allowed, so the directories do not hold the same points: about 16 million in ArcadeDB's and 31 million in SoliDB's, by their insert rates. That is some 32 bytes a point against 200: SoliDB keeps each point as a document, two indexes and the blocks.

### ArcadeDB on vectors (`vec.sh`)

`results/2026-11-24-arcadedb/vec/` and `solidb-2.16.0/vec/`: a million vectors of 128 dimensions, the two scenarios of [Vector search](#vector-search-vecsh). ArcadeDB holds a document type with the vector in an `ARRAY_OF_FLOATS` property and an `LSM_VECTOR` index (cosine, `maxConnections` 32, which is M 16 at the base layer, `beamWidth` 200, `addHierarchy: true`) created after the load, searched with `vector.neighbors` in SQL. Requests per second, median of three runs of 10 s, with recall@10 over the 500 queries in parentheses.

| Plain search | SoliDB 2.16.0 | ArcadeDB | ArcadeDB, first pass: one layer |
|---|---:|---:|---:|
| `ef` 40, 1 client | 4,653 (0.706) | 2,831 (0.719) | 2,385 (0.467) |
| `ef` 100, 1 client | 2,713 (0.889) | 1,626 (0.904) | 1,270 (0.814) |
| `ef` 200, 1 client | 1,746 (0.959) | 1,060 (0.969) | 839 (0.955) |
| `ef` 40, 8 clients | 24,092 | 15,581 | 12,468 |
| `ef` 100, 8 clients | 14,084 | 9,235 | 6,954 |
| `ef` 200, 8 clients | 8,053 | 6,038 | 4,666 |

The filtered search keeps the ten nearest of one category, a tenth of the vectors. ArcadeDB has it in three forms: the documented one (`filter: (SELECT @rid FROM items WHERE cat = :cat)`, `vec/`), and the plain search asked for 10 or 30 times the ten neighbours, of which the first ten of the category are kept (`ARCADE_FILTER=post`, `vec-post/`; with `ARCADE_OVERFETCH=30`, `vec-post-30/`). In that form the search is as wide as what it asks for, so at 10 times the rows `ef` 40 and 100 are one request, and at 30 times the three are.

| Filtered | SoliDB 2.16.0 | ArcadeDB, `filter:` | ArcadeDB, 10 × k then the category | ArcadeDB, 30 × k then the category |
|---|---:|---:|---:|---:|
| `ef` 40, 1 client | 744 (0.972) | 6 (1.000) | 1,429 (0.777) | 705 (0.962) |
| `ef` 100, 1 client | 401 (0.996) | 6 (1.000) | 1,431 (0.777) | 695 (0.962) |
| `ef` 200, 1 client | 262 (0.998) | 6 (1.000) | 960 (0.847) | 632 (0.962) |
| `ef` 40, 8 clients | 3,443 | 19 | 8,219 | 3,727 |
| `ef` 100, 8 clients | 2,011 | 19 | 8,181 | 3,579 |
| `ef` 200, 8 clients | 1,386 | 19 | 5,479 | 3,572 |

How to read them:
- **Plain search: SoliDB answers 1.6 to 1.7 times as many at one client and 1.3 to 1.5 times at eight**, and ArcadeDB finds one point more of the true neighbours at each width (0.719, 0.904 and 0.969 against 0.706, 0.889 and 0.959). Read by recall rather than by row: SoliDB at `ef` 200 (0.959) answers 1,746, more than ArcadeDB at `ef` 100 (0.904: 1,626).
- **Filtered, its documented form is exact and slow**: every true neighbour, 160 ms a search. A filter that keeps under 20% of the vectors is scored record by record, without the graph.
- **Filtered, asking for more and keeping the category** depends on how much more. Ten times the neighbours wanted returns ten of the category on average and fewer half of the time: 0.777. Thirty times: 0.962 at 705 a second, level with SoliDB's 0.972 at 744; at eight clients 3,727 against 3,443. The multiple has to be chosen for the filter: a category of a hundredth would need ten times more again. SoliDB's walk follows the filter and goes on to 0.996 and 0.998 at 401 and 262 a second.
- **Each pass builds its index again**, and not the same one: three builds of ArcadeDB's index gave 0.719, 0.734 and 0.719 at `ef` 40.
- **Load and build**: 3.0 s and 121.7 s for SoliDB, 11.0 s and 181.8 s for ArcadeDB (202.4 s for the one-layer index).
- **Memory**: SoliDB's process held 4.2 GB at the end of the run. ArcadeDB's container held 13.3 GB, the heap its image reserves, which says nothing of what the index needs.

### What was not tried with ArcadeDB

- **Its other ways in**: the PostgreSQL wire protocol, gRPC, Bolt outside the graph (`ARCADE_FLAVOR=bolt` exists and was not run at full size), and its Java API in the application's process. Everything here is HTTP and JSON against SoliDB's native driver, except SoliDB's `query` mode in the bank, which is HTTP too.
- **Its importer** for the graph, and any load of the edges that does not go through Cypher.
- **Vectors**: an index per category (`partitioned('cat')`), which its documentation has for a filter like this one and which changes the plain search too; its quantizations; `vectorIndex.prefilterMaxSelectivity` at full size.
- **Time series**: another number of shards or another interval at full size (the adapter's header has eight layouts on a quarter of the data), its downsampling and retention policies.
- **Durability outside the documents and the bank**: the graph, the time series and the vectors run with `txWalFlush=0`, as the databases beside it there run without an fsync at commit.
- **Memory.** The JVM's heap is 75% of the container whatever the data, so no figure here says what ArcadeDB needs.
- **SoliDB 3.0.** The column is 2.16.0, the latest image published.

### Running ArcadeDB

```sh
./run.sh arcadedb arcadedb-durable
./bank.sh arcadedb crash-arcadedb
./graph.sh arcadedb                      # ALSO_FLAVORS="cypher sql" times each language too
./ts.sh arcadedb
./vec.sh arcadedb
ARCADE_FILTER=post ARCADE_OVERFETCH=30 ./vec.sh arcadedb
```

| Variable | Default | What |
|---|---|---|
| `ARCADE_AUDIT` | the locked read | `plain`: the auditor's `SELECT` alone; `repeatable`: in a transaction begun at `REPEATABLE_READ`. Both give wrong totals at 10,000 accounts |
| `ARCADE_TS_COMPACT` | on | `0`: no `COMPACT TIMESERIES TYPE` after the load |
| `ARCADE_TS_INTERVAL` | `5 MINUTES` | the type's `COMPACTION_INTERVAL`; `none` leaves it out |
| `ARCADE_TS_SHARDS` | its default, the cores less one | the type's `SHARDS` |
| `ARCADE_VEC_META` | `addHierarchy: true` | what is added to the index's metadata; `none` for the one-layer index |
| `ARCADE_FILTER` | the documented `filter:` | `post`: the plain search for `ARCADE_OVERFETCH` × k neighbours, then the category |
| `ARCADE_OVERFETCH` | 10 | see above |
| `ARCADE_FLAVOR`, `ALSO_FLAVORS` | | the graph's: see [its variables](#running-it-2) |

## Key-value: SoliDB against SoliKV (2026-12-05)

The same orders, read and written by key alone: SoliDB with no secondary index on `orders` (`solidb-kv`), and [SoliKV](https://github.com/solisoft/kv), the Redis-protocol server, through the `redis` crate (`solikv`). An order is a hash in SoliKV, `orders:<key>`, so that each operation is one round trip in both: `get` reads the whole document (`HGETALL`, a driver Get), `update` sets one field on the server (`HSET … status`, a driver Update with merge), `insert` writes every field (`HSET`, a driver Insert). The nested fields are JSON text in the hash. `run.sh solidb-kv solikv solidb-kv-durable solikv-durable`; the query scenarios have no key-value form and are not run.

- **Servers:** SoliDB 3.4.0 (`ghcr.io/solisoft/solidb@sha256:0975953…`, solistore), SoliKV 0.6.3 (`ghcr.io/solisoft/kv@sha256:7fdad33…`, 8 shards: one per thread of its cpuset). SoliKV keeps its append-only log, fsynced once a second (`everysec`, its default) or at every write (`always`, the durable line); SoliDB fsyncs a commit only in the durable line (`SOLIDB_DURABILITY=full`).
- **Machine:** rocky-build2 (Ryzen 9 9950X), each server in a container of 4 cores (8 threads) and 16 GiB, the harness on 8 other cores. 1,000,000 orders, three runs of 20 s after 5 s of warm-up, median shown. Every `get` checked against the generator; no wrong answer, no error but the one below.

| Operations per second (p99) | `solidb-kv` | `solikv` | `solidb-kv-durable` | `solikv-durable` |
|---|---:|---:|---:|---:|
| get, 1 client | **64,456** (18 µs) | 57,156 (18 µs) | | |
| get, 32 clients | **815,013** (78 µs) | 701,783 (203 µs) | | |
| insert, 1 client | 44,448 (29 µs) | **51,909** (21 µs) | **24,228** (55 µs) | 16,704 (75 µs) |
| insert, 32 clients | **218,087** (839 µs) | killed (see below) | **96,342** (550 µs) | 60,812 (628 µs) |
| update, 1 client | 44,142 (33 µs) | **72,855** (14 µs) | **23,780** (60 µs) | 18,378 (70 µs) |
| update, 32 clients | 262,576 (478 µs) | **684,196** (188 µs) | **103,798** (590 µs) | 63,442 (601 µs) |

- **Memory.** After the load (1,000,000 orders and 100,000 customers) SoliKV's process held 2.9 GB; SoliDB's 128 MB, beside 369 MB of file cache, for 379 MB on disk. The insert series add millions of orders: SoliKV reached the container's 16 GiB during `insert` at 32 clients and was killed (`oom_killed: true` in `solikv.container.json`); the harness restarted it and went on with `update`. SoliDB ended the run at 7.9 GB of process memory and 6.5 GB on disk.
- **Reading these numbers.** Reads by key are faster on SoliDB, at 32 clients with less than half SoliKV's p99. Writes that need not survive a power loss are faster on SoliKV, by 2.6 times for an update at 32 clients. Writes fsynced before they are acknowledged are faster on SoliDB (group commit) at both concurrencies. The hash is one way to keep a document in SoliKV; a JSON string under `GET`/`SET` would read differently, and would make `update` a read and a write.
