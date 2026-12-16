# Searching arrays in SDBQL

`INDEX_OF` and `POSITION` with a truthy third argument return the first
matching position, starting at zero. They return `-1` for a miss.
This query ranks actions by their first appearance in a list of scopes.

```sdbql
FOR d IN actions
  LET rank = INDEX_OF(@ids, d.scope)
  FILTER rank >= 0
  SORT rank, d._key
  RETURN d._key
```

For membership alone, these filters can use the same plan when `@ids`
is an array.

```sdbql
FOR d IN actions FILTER d.scope IN @ids RETURN d._key
```

```sdbql
FOR d IN actions FILTER INDEX_OF(@ids, d.scope) >= 0 RETURN d._key
```

```sdbql
FOR d IN actions FILTER CONTAINS(@ids, d.scope) RETURN d._key
```

## Execution and limits

- A search can borrow a bound array, a LET value or a document field.
  Repeated searches in a large bind or shared LET can reuse the same
  [lookup as IN](quantified-in.md). Arrays selected by `@policy[d.group]`
  have separate lookups. A new binding invalidates the previous one.
- The minimum size for a shared lookup is 16. Position searches first try
  the first four entries while no index exists. A hit there does not count
  towards building the index. The fifth longer probe normally builds it.
  Other membership operations can build it earlier.
- Candidate chains are built backwards so that lookups visit candidates
  in source order. Each candidate must pass SDBQL equality, including
  recursively inside arrays and objects. For example, searching for
  integer `9007199254740992` in
  `[9007199254740993, 9007199254740992.0, 9007199254740992]`
  finds the float at position 1. Keeping just one value per hash could
  miss that match.
- Simple [filters, projections](array-pipelines.md) and
  [pages](array-selection.md) can feed a search directly. The position
  refers to the resulting sequence. Such searches do not reuse positions
  from the original array. Steps that can raise errors still run in order.
- The planner can turn a comparison with `0` or `-1` into `IN` or `NOT IN`
  when the comparison only checks for a match. It must know the first
  argument is an array and the search value must be a variable or a
  field access. `INDEX_OF(@ids, d.scope) > 0` excludes position zero and
  still needs a position. A dynamic `POSITION` flag keeps its usual
  evaluation. The text overload of `CONTAINS` still searches substrings.
  Null, missing binds and invalid arguments keep their existing behavior.

For fixed-size values, an indexed search takes expected constant time
after a linear build. A single late hit, a miss without an index or a long
collision chain can still take linear time. Memory grows with the sum of
the lengths of shared arrays indexed during execution. Query reset discards
the lookups. There is no new persistent state or write cost.

## Uncached measurements

Each cell gives **median / p95** with its unit. All measurements used the
optimized CI profile on logical CPU 4 of an AMD Ryzen 7 255. Each batch
warmed up once per query and timed 21 executions, checking the result
every time. The 11th and 20th sorted observations give the median and
nearest-rank p95. Each table reports the median of each statistic across
batches. Query execution resets the membership cache each time, so the
timings include any lookup build. They exclude parsing, generating the
inputs, inserting data, HTTP and the result cache.

### Counting matches in 408,000 stored documents

The following query ran against a temporary local collection. The filter
varied as shown below. Every fourth document had an absent scope. The
others cycled through the bound list of 42,260 distinct IDs starting at
`xl20-P000001`, using the document number modulo 42,260. All three forms
returned 306,000 in each of three batches on the new implementation.

```sdbql
FOR d IN actions
  FILTER INDEX_OF(@ids, d.scope) >= 0
  COLLECT WITH COUNT INTO n
  RETURN n
```

| Filter | Median / p95 |
| --- | ---: |
| `INDEX_OF(@ids, d.scope) >= 0` | 98.79 / 110.37 ms |
| `CONTAINS(@ids, d.scope)` | 93.16 / 113.40 ms |
| `d.scope IN @ids` | 97.48 / 124.25 ms |

These are warm scans of synthetic documents with one application field.
They exclude the collection revision check, Tenacy's full permission
rules, network latency and the work of the Statuts and Charge screens.
The previous version was timed on the smaller workloads below.

### Looking up IDs in memory

The baseline is `e72baa92` with the same timing harness. Both versions ran
seven batches. The first five expressions use `FOR k IN @keys RETURN …`.
Each timing covers **64 lookups** cycling through the first, middle, last
and an absent ID. The remaining expressions run once per execution using
`RETURN …`. Each member of `@rows` contains one ID.

| Expression | 8 before | 8 after | 42,260 before | 42,260 after |
| --- | ---: | ---: | ---: | ---: |
| `INDEX_OF(@ids, k)` | 35.05 / 40.99 µs | 17.55 / 20.25 µs | 95.27 / 98.74 ms | 808.66 / 876.90 µs |
| `POSITION(@ids, k, true)` | 38.90 / 47.93 µs | 15.08 / 19.89 µs | 93.11 / 99.60 ms | 700.36 / 967.32 µs |
| `CONTAINS(@ids, k)` | 40.61 / 49.00 µs | 12.86 / 17.90 µs | 93.04 / 99.72 ms | 757.78 / 877.92 µs |
| `POSITION(@ids, k)` | 13.62 / 15.08 µs | 13.00 / 15.91 µs | 581.58 / 725.25 µs | 664.45 / 811.98 µs |
| `k IN @ids` | 12.67 / 17.42 µs | 12.42 / 15.43 µs | 579.77 / 761.14 µs | 797.58 / 911.75 µs |
| `INDEX_OF(@ids, @first)` | 1.17 / 1.24 µs | 0.87 / 0.92 µs | 1.35 / 1.59 ms | 0.93 / 1.04 µs |
| `INDEX_OF(@ids, @last)` | 1.20 / 1.23 µs | 1.27 / 1.46 µs | 1.51 / 1.70 ms | 97.77 / 117.68 µs |
| `POSITION(MAP(@rows, r -> r.id), @first, true)` | 2.11 / 2.20 µs | 1.47 / 1.57 µs | 1.96 / 2.21 ms | 1.60 / 2.65 µs |
| `@rows \|> MAP(r -> r.id) \|> CONTAINS_ARRAY(@last)` | 2.01 / 2.15 µs | 1.57 / 1.72 µs | 2.18 / 2.38 ms | 569.71 / 706.88 µs |

### Quantified membership controls

The existing harness compares the 42,260 strings in reverse order against
the original list. These results also use seven batches.

| Expression | Before | After |
| --- | ---: | ---: |
| `@a ALL IN @b` | 299.59 / 415.78 µs | 356.64 / 430.20 µs |
| `LENGTH(MINUS(@a, @b)) == 0` | 299.59 / 354.36 µs | 325.85 / 420.45 µs |
| `@a ANY IN @b` | 112.92 / 130.92 µs | 109.77 / 119.72 µs |
| `@a NONE IN @b` | 112.82 / 126.10 µs | 112.96 / 117.19 µs |

### Isolated comparison

In the mixed workloads above, scalar `IN` rose from 580 to 798 µs and
`ALL IN` from 300 to 357 µs. The two builds perform very different amounts
of work before reaching the scalar controls. To check for a repeatable
slowdown, a separate harness ran only the four controls below, alternating
which build ran first. Both versions ran 11 batches with the same 42,260
IDs, 64 search keys and reversed list.

| Query | Before | After |
| --- | ---: | ---: |
| `FOR k IN @keys RETURN k IN @ids` | 532.58 / 619.18 µs | 523.69 / 606.66 µs |
| `FOR k IN @keys RETURN POSITION(@ids, k)` | 535.05 / 574.90 µs | 536.09 / 561.98 µs |
| `RETURN @rev ALL IN @ids` | 275.28 / 291.92 µs | 270.22 / 295.47 µs |
| `RETURN LENGTH(MINUS(@rev, @ids)) == 0` | 279.60 / 290.70 µs | 269.65 / 286.57 µs |

The median increases did not recur in isolation. Boolean `POSITION`
differed by about 1 µs. The p95 of `ALL IN` was about 4 µs higher.
These measurements do not identify the cause of the variation.

## Reproduce

Run the compatibility suite and then the timing tests separately. To
repeat the baseline, copy the `array_search.rs` benchmark to a checkout of
`e72baa92` and run the two `timings` commands and `membership_controls` there. On Linux, prefix the
timing commands with `taskset -c 4` to match the CPU affinity above.

```sh
cargo test --profile ci --locked -p solidb-sdbql --test array_search
cargo test --profile ci --locked -p solidb-sdbql --test array_search -- --ignored --exact timings --nocapture --test-threads=1
cargo test --profile ci --locked -p solidb-sdbql --test quantified_in -- --ignored --exact timings --nocapture --test-threads=1
cargo test --profile ci --locked -p solidb-sdbql --test array_search -- --ignored --exact membership_controls --nocapture --test-threads=1
cargo test --profile ci --locked -p solidb-sdbql --test array_search -- --ignored --exact stored_rows --nocapture --test-threads=1
```

The tests cover duplicates, mixed types, nulls, numeric collisions, empty
arrays, scoped bindings, filtered positions, text searches, evaluation
order, reversed comparisons and reuse of a parsed query across different
bind types.
