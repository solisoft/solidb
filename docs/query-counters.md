# Per-query counters and native response sizes

This development feature is disabled by default. SoliDB 3.8.4 does not include
the server flag. Start a server that supports it with `solidb --metrics` and
request `profile: "counters"` on individual queries. The flag leaves Prometheus
`/metrics`, its access controls and the existing process-wide metrics unchanged.
To disable request counters again, restart without the flag. An embedded server
can call `solidb::server::query_metrics::enable_query_counters()` at startup.

## HTTP

Send a JSON body to `POST /_api/database/shop/cursor`. This example disables
the result cache to force one real execution.

```json
{
  "query": "FOR i IN items COLLECT AGGREGATE n=SUM(i.amount) RETURN n",
  "cache": false,
  "profile": "counters"
}
```

With 400,000 documents whose amount is one, the relevant response fields look
like this. Timing varies by execution.

```json
{
  "result": [400000],
  "count": 1,
  "has_more": false,
  "cached": false,
  "stats": {
    "version": 1,
    "documents_scanned": 400000,
    "documents_returned": 1,
    "cache_hit": false,
    "execution_time_ms": 9.2
  }
}
```

The same request option works with an `X-Transaction-ID` cursor and with
`POST /_api/database/shop/transaction/{id}/query`. Transactional queries bypass
the result cache. The existing top-level cursor field `executionTimeMs` is
unchanged. Only the **first** materialized cursor page carries statement totals.
For a result of 2,103 rows sent in pages of 1,000, 1,000 and 103, read
`documents_returned` once. To measure traffic, sum the received HTTP response
body lengths for the pages actually read.

## Native Rust client

```rust
let reply = client.query_as_with_stats::<u64>(
    "shop",
    "FOR i IN items COLLECT AGGREGATE n=SUM(i.amount) RETURN n",
    None,
    false, // result cache
).await?;
let visits = reply.stats.as_ref().and_then(|s| s.documents_scanned);
let db_bytes = reply.frame_bytes;
let (item, item_bytes) = client.get_with_bytes("shop", "items", "d7").await?;
```

`QueryWithStats<T>` holds `rows: Vec<T>`, `stats: Option<QueryStats>` and
`frame_bytes: u64`. The client sends one request and decodes each row directly
into `T`. It reads the exact length of that response from the existing frame
decoder. Include the four-byte big-endian prefix and the MessagePack envelope,
including any counters, in `db_bytes`. Subtract four for the payload alone.
TCP/TLS overhead and the request are outside this measurement.
`command_with_bytes(Command)` returns `(Response, u64)` for other commands,
including document writes. It preserves the protocol's `Response::Error`.
The typed query and get helpers return their usual error on failure.

On the wire, `profile` is a field in the outer MessagePack map alongside
`cmd: "query"` or `cmd: "transaction_command"` wrapping a query. On success
`stats` is a sibling of `status` and `data`. Existing query methods request
no counters. A new client talking to 3.8.4 or to a server without the flag
still measures the frame and receives `stats: None`. Never rerun a query to
fill a missing field.

## Version 1 semantics and limits

- Counts are unsigned 64-bit integers. Missing counters mean **unknown**.
  Zero means no measured work of that kind. A query over an empty array can
  return no rows with zero visits. A filter rejecting all 400,000 documents
  can return no rows with 400,000 visits.
- `documents_scanned` counts visits to local current document records before
  filtering and aggregation. A successful key lookup counts once, a missing
  key counts zero. Index entries, index-only answers and metadata counts do
  not visit documents. Repeated reads, sampling, staged document reads and
  nested queries contribute whenever a record is actually visited. A memoized
  value reused in memory contributes no extra visit. A scan merging staged
  changes counts both the stored records visited and the staged documents
  examined. These are execution visits, independent of disk or OS cache I/O.
- `documents_returned` covers the logical response before batching. A scalar
  counts as one row. A cursor that acknowledges staged writes returns one
  acknowledgement. The direct transaction query returns its actual result rows.
- A result cache hit returns `cache_hit: true` and zero scans. The cache stores
  only rows. Reusing the prepared statement leaves `cache_hit` false.
  Profiling neither partitions the result cache nor bypasses it.
- `execution_time_ms` is a monotonic HTTP execution duration in milliseconds,
  zero for a cache hit. The native response omits this field.
- The server omits scan totals for mutations, historical and columnar reads,
  distributed scans and reads subject to a row policy. This also keeps hidden
  and absent keys indistinguishable. A forwarded native transaction may omit
  the entire stats object. There is no cross-node aggregation in version 1.
  Errors and cancellation return no successful statement totals.
- Operator plans, index entry counts, peak memory and separately encoded result
  byte counts are outside this version. The stats object contains no query
  text, bind values, document contents or keys.

## Production behavior

Counters belong to a single execution. Only requests with both options set
allocate a counter. The executor attaches it to its private
collection handles after transaction read tracking. Parallel workers share
that counter. They merge borrowed range scans once per range. Normal range
scans use the original callback without a counter check inside the loop.
Point reads and iterators test for a counter on the handle. No global
per-document counter, extra storage write, second query or second result
serialization is involved. The driver discards the frame's state after
each request, including errors.

## Reproduction

Build both binaries with the same compiler, engine, features and profile.
Use a separate checkout of the baseline to keep the running source tree intact.

```sh
cargo build --locked --profile ci --bin solidb
cargo test --locked --profile ci -p solidb-sdbql --test query_counters
cargo test --locked --profile ci -p solidb-client --lib --tests
python3 benchmarks/query_counters.py target/ci/solidb --before /path/to/solidb-3.8.4 --client --runs 51
python3 benchmarks/query_counters.py target/ci/solidb --before /path/to/solidb-3.8.4 --allocations 10000
```

The harness starts isolated loopback servers with temporary databases. It checks
a 400,000-to-one aggregation, a repeated-key join, empty results, cache hits,
cursor continuation, transactions, rollback, concurrent requests, errors,
an insert executed once and client compatibility. The Rust tests also cover
secondary indexes, row policies, cancellation, parallel scans and fragmented
or coalesced frames. The optional allocation experiment requires jemalloc.

## Local measurements

Linux on an AMD Ryzen 7 255, 16 logical CPUs. Both servers used the optimized
`ci` profile, with the baseline built from `v3.8.4` (6a938465) and the same
Rust client (df477014) for both builds. The point query used a primary key
and returned one integer. The filtered count used `bucket == 5` on 400,000
documents with 23 buckets. Only the explicit cache-hit case used the result
cache. Prepared statements and storage were warm.

Each cell gives **median / p95 in µs** for a loopback round trip, including
decoding. Three independent trials each used three warm-up rounds and 51
measured rounds per mode. The table shows the median of the three per-trial
medians and the median of the three per-trial p95 values. For short queries
each round is the mean of a block of 200 calls, so its p95 describes blocks.
Scans use one call per round. Modes alternate within each trial. Default
starts the new server without the flag. Flag only runs ordinary requests on a
server started with `--metrics`. The last column also requests counters.

| Transport and workload | 3.8.4 | Default | Flag only | Flag and profile |
| --- | ---: | ---: | ---: | ---: |
| HTTP key lookup | 161.04 / 199.02 | 163.29 / 186.88 | 164.91 / 199.37 | 167.13 / 199.41 |
| HTTP result cache hit | 110.97 / 133.62 | 109.03 / 136.38 | 112.11 / 144.01 | 112.72 / 141.49 |
| HTTP SUM | 9,336.65 / 10,052.78 | 9,322.90 / 9,947.51 | 9,052.36 / 9,779.67 | 9,360.26 / 10,237.23 |
| HTTP filtered count | 8,284.28 / 9,520.70 | 8,278.92 / 8,867.19 | 8,197.42 / 9,242.58 | 8,526.35 / 9,416.70 |
| Native key lookup | 47.22 / 56.36 | 45.99 / 51.92 | 48.42 / 59.12 | 48.82 / 55.59 |
| Native result cache hit | 17.39 / 19.78 | 16.28 / 18.97 | 16.36 / 19.31 | 16.47 / 19.39 |
| Native SUM | 9,079.28 / 10,429.79 | 8,944.30 / 9,679.33 | 8,813.59 / 9,742.68 | 9,086.72 / 10,101.66 |

Median server CPU time in µs per HTTP request and median response body size in bytes.

| Workload | 3.8.4 | Default | Flag only | Flag and profile |
| --- | ---: | ---: | ---: | ---: |
| Key lookup | 92.42 / 120 | 93.37 / 120 | 93.87 / 120 | 95.83 / 234 |
| Result cache hit | 51.13 / 114 | 48.73 / 114 | 49.96 / 114 | 50.52 / 222 |
| SUM | 8,221.64 / 125 | 8,249.95 / 125 | 7,993.19 / 125 | 8,335.16 / 244 |
| Filtered count | 7,259.63 / 124 | 7,333.19 / 124 | 7,168.15 / 124 | 7,539.71 / 243 |

The default HTTP point median was 2.25 µs higher than the 3.8.4 median.
The paired changes across the three trials were −0.23%, −0.96% and +3.36%.
The default native point median fell by 1.23 µs. The default 400,000-row
sum medians were 9.32 ms over HTTP and 8.94 ms over the native connection.
The table includes the slower cases as well as improvements. These comparisons
also include prepared-statement reuse in the HTTP handler and direct query
decoding on the native transport.

Server CPU time is sampled from the workers' Linux `schedstat` between
blocks. Background work and worker turnover can affect the estimate. The
HTTP body length includes all JSON metadata. Timing precision affects its
exact length.

The separate jemalloc experiment used 10,000 uncached HTTP key lookups over
100 records. It subtracted a process with the same startup and warm-up from
each process total. The approximate allocation requests per call were 422.48
on 3.8.4, 419.59 by default, 419.63 with the flag alone and 425.46 with
counters. This measures all threads, including background allocations.

For native transfer sizes, compare `command_with_bytes(Command::Query { ... })`
with `query_as_with_stats` on the same query. The key lookup returned 22 bytes
without stats and 88 with stats. The uncached sum returned 26 and 96 bytes
respectively. A cached sum returned 26 and 92 bytes. A smaller scan count
uses fewer MessagePack bytes.

These are measurements on one machine. They do not establish a zero-cost
guarantee under arbitrary production loads. Recheck with the production
binary, concurrency, storage and query mix before enabling counters there.
