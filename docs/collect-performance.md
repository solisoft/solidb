# Grouped dashboards in SDBQL

For a single ranking, filter the actions, group them and apply a deterministic
tie breaker. The server still reads all eligible rows and computes every sum.

```sdbql
FOR a IN remediation_actions
  FILTER a.scope IN @ids
  COLLECT scope = a.scope AGGREGATE h = SUM(a.hours)
  SORT h DESC, scope ASC
  LIMIT 10
  RETURN [scope, h]
```

For several distributions, compute them in the same scan. Use the resulting
arrays directly in the return expression. An intermediate subquery returning
all the arrays can incur another copy of every entry.

```sdbql
FOR a IN remediation_actions
  FILTER a.scope IN @ids
  COLLECT AGGREGATE
    counts = SUM_BY_KEY(a.status, 1),
    hours = SUM_BY_KEY(a.status, a.hours),
    scopes = SUM_BY_KEY(a.scope, a.hours > 0 ? a.hours : null),
    owners = SUM_BY_KEY(a.owner, a.hours > 0 ? a.hours : null)
  RETURN {
    summary: (FOR c IN counts FOR h IN hours FILTER c.key == h.key
              SORT c.key RETURN [c.key, c.amount, h.amount]),
    scopes: (FOR v IN scopes SORT v.amount DESC, v.key ASC
             LIMIT 10 RETURN [v.key, v.amount]),
    owners: (FOR v IN owners SORT v.amount DESC, v.key ASC
             LIMIT 10 RETURN [v.key, v.amount])
  }
```

This example assumes numeric hours and four statuses. Only the two small
status distributions are joined. If a status can have no numeric hours, use
`IS_NUMBER(a.hours) ? a.hours : 0` for its hours sum to produce a zero entry.
General expressions can require decoding the document.

## Semantics and costs

- [SUM_BY_KEY](../doc/data/sdbql/functions/sum_by_key.toml) takes two
  expressions in `COLLECT AGGREGATE`. It keeps the first contributing key
  of each equality group, in encounter order, with a running `SUM`.
  Only numeric amounts contribute. Zero creates an entry. A missing key
  joins the null key. Empty input yields an empty array in a global fold.
  Use an explicit sort for display. An index can change encounter order.
- Memory for each distribution scales with the number of contributing
  keys per group. These entries count towards the query's intermediate
  row ceiling. Ranking a returned distribution still builds the full
  array. Grouping by a different dimension first can duplicate keys.
- Local scans can read field pairs, constant amounts and simple
  `predicate ? amount : null` expressions directly from stored bytes.
  Row policies run before grouping and disable this shortcut. Separate
  ordered ranges of a global distribution merge in scan order, with at
  most three workers. A floating-point key of magnitude at least 2^53
  can match distinct integers. Such a key, even inside a composite key,
  causes a serial retry of a parallel scan. Grouped distributions stay
  serial. Shards do not send partial `SUM_BY_KEY` states.
- For automatic parallel grouping, the engine samples at most 2,048
  documents from the beginning of the same snapshot with the typed reader.
  It caps the scan at three workers if at least 1,536 distinct group
  fingerprints pass the filters. Rejected documents count towards the
  sample size. Sampling stops once the decision is certain. The sample
  is read again by the scan. A skewed prefix or a hash collision can lead
  to a poor worker count. `SOLIDB_SCAN_THREADS` remains an upper bound.
- A local final `COLLECT` can select the best `offset + count` groups before
  building output rows when this is less than a quarter of all groups.
  The optimization covers one string, integer, boolean or null group key,
  sums and counts, and a sort by a finite total below 2^53 in magnitude,
  optionally followed by the group key in either direction. A lone total
  preserves ascending group order on ties. The ordinary path handles
  computed tie breakers, subtotals, windows, `QUALIFY`, `INTO` and aggregates
  whose finalization can report errors. The query still budgets all groups.
- These are read-time changes. They maintain no index or materialized state
  on writes. For persistent results, check [collection revisions](collection-revision.md)
  before and after the calculation and recheck all dependencies and
  permissions at read time. Scope the cached result to the permitted data.
  Only use an authorized scope list for `@ids`.

## Verification

```sh
cargo test --profile ci --locked -p solidb-sdbql --lib --tests
cargo test --profile ci --locked --test sdbql --test columnar
cargo build --profile ci --locked --bin solidb
python3 benchmarks/sdbql_collect.py --legacy /path/to/solidb-3.8.3
python3 benchmarks/sdbql_collect.py target/ci/solidb
```

[The benchmark](../benchmarks/sdbql_collect.py) starts an isolated local
server for each binary. It inserts 408,000 synthetic actions, 42,260 cyclic
scope IDs, four statuses, 400 owners and integer hours from 0 to 7, with
many ties. The default filter binds the complete list of scopes. The
selective case binds every tenth ID. Each case warms once and runs 21
more times, in shuffled order. The client sends `cache: false`, rejects
cached or partial responses and checks every result against Python totals.
The local HTTP time includes the request with its pre-encoded bind values
and decoding the response. It excludes data generation, ingestion, the
application, external authorization and remote network latency.

### Results on the synthetic workload

Measurements on an AMD Ryzen 7 255 with 16 logical CPUs, using the
optimized Cargo `ci` profile for both builds. Each cell reports the median
and nearest-rank p95 in milliseconds. Version 3.8.3 is commit `29d6831b`.
The last three queries return the same status summary and two rankings.

| Query | 3.8.3 engine | Updated engine | 3.8.3 HTTP | Updated HTTP |
|---|---:|---:|---:|---:|
| Four status totals and counts | 27.8 / 32.6 | 28.2 / 31.8 | 34.1 / 41.3 | 34.4 / 38.1 |
| 42,260 scope totals, first ten by key | 371.1 / 392.4 | 247.8 / 260.2 | 376.3 / 397.8 | 254.0 / 266.0 |
| Top ten scopes by hours | 390.5 / 420.2 | 200.8 / 216.8 | 398.5 / 426.0 | 207.2 / 222.2 |
| Top ten, 10% of scopes allowed | 40.5 / 48.9 | 37.5 / 41.8 | 41.8 / 50.2 | 38.7 / 43.0 |
| Dashboard via PUSH | 1390.1 / 1456.3 | 1431.7 / 1510.7 | 1413.4 / 1478.9 | 1454.3 / 1532.6 |
| Dashboard via three scans | 416.3 / 447.9 | 273.5 / 291.3 | 422.6 / 454.0 | 279.5 / 296.8 |
| Dashboard via SUM_BY_KEY | unavailable | 244.0 / 269.9 | unavailable | 249.8 / 276.0 |

With the default thread budget, `--plans` confirmed 12 parallel ranges for
the four statuses and the selective filter, and three for all scopes and
the keyed distributions. The original `PUSH` query still retains the
input values and ran about 3% slower in this comparison. To realize the
single-scan saving, use the keyed query above.

For a separate comparison with the same worker cap, run both binaries with
`SOLIDB_SCAN_THREADS=3` and append `--only scope top` to each command.
This bypasses the adaptive sampling decision. The first ten by group key
took 229.9 / 240.4 ms on 3.8.3 and 225.1 / 248.3 ms on
the updated engine. The ranked query took 247.5 / 258.2 ms and
183.7 / 194.7 ms respectively, using engine times.

The two dashboard implementations using grouped scans and keyed sums
can trade places as cardinality, predicates and data distribution change.
These measurements do not establish production latency for Tenacy.
