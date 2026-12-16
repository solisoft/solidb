# SDBQL field aggregates

To compute several metrics per status from stored documents, group the actions
once. This query counts actions, sums their hours and counts distinct scopes
within each status.

```sdbql
FOR d IN actions
  COLLECT s = d.status
  AGGREGATE n = COUNT(), h = SUM(d.work.hours), scopes = COUNT_DISTINCT(d.scope)
  SORT s
  RETURN [s, n, h, scopes]
```

For documents already in an array, the field functions read keys in place
from bind parameters, LET bindings and fields the executor can borrow.
Each function scans the input separately.

```sdbql
RETURN {
  counts: COUNT_BY(@rows, "status"),
  hours: SUM_BY(@rows, "work.hours"),
  busiest: MAX_BY(@rows, "work.hours"),
  scopes: COUNT_DISTINCT_BY(@rows, r -> r.scope)
}
```

## Results and costs

- `SUM_BY` uses SDBQL's numeric sum. `MIN_BY` and `MAX_BY` skip null and
  missing keys and return the first row in a tie. Only the winner needs
  copying. `PARTITION` preserves order within each side and returns all rows.
- `COUNT_BY` and `KEY_BY` skip null and missing keys. Object keys use the
  SDBQL string representation, so `1`, `1.0` and `"1"` share a key.
  `KEY_BY` returns the last row per key. A repeated string key can update
  the existing entry in place.
- `DISTINCT_BY` and `ARRAY_UNIQUE_BY` keep the first row for each key in
  input order. `COUNT_DISTINCT_BY` counts those rows. Missing and null keys
  contribute a single distinct null. Numeric and string keys remain separate.
- A path can include array positions, as in `"teams.0.id"`. Simple lambdas
  such as `r -> r` and `r -> r.status` can also borrow the array. Lambda
  field access keeps its own rules. For example, `r -> r["a.b"]` checks for
  a literal key named `a.b` first. The path `"a.b"` walks two fields.
  Computed arrays still require evaluation, and more complex lambdas can
  still copy the input.
- `COUNT_DISTINCT`, `COUNT_UNIQUE`, `UNIQUE_COUNT`, `UNIQUE` and
  `SORTED_UNIQUE` use the same first-seen comparisons on arrays. For a
  directly accessible array, `LENGTH` or `COUNT` wrapping either unique
  function can skip copying and sorting the output.

Distinct counts are exact. Each candidate with a matching hash is checked
using SDBQL equality. This matters when two distinct integers at or above
2⁵³ have the same floating-point representation. A discarded duplicate
never becomes a new representative. Each distinct fold uses space
proportional to the number of retained keys. The expected time is linear
for fixed-size keys, with slower lookups possible on long collision chains.
Streaming groups retain one copy per distinct value per group. These
indexes live only during execution and add no storage writes or persistent
index maintenance.

## Reproducing the measurements

```sh
cargo test --profile ci --locked -p solidb-sdbql --test field_aggregates
cargo test --profile ci --locked -p solidb-sdbql --test field_aggregates -- --ignored --nocapture --test-threads=1
```

The timing tests run the parsed queries directly on the executor without
the result cache. They check each result, warm up once and report the
median and nearest-rank p95 of 21 timed executions. The baseline uses
the same test file on commit `c7ac8e3b`. Both builds ran locally on an
AMD Ryzen 7 255. Input generation, parsing, loading the database, HTTP
and client processing are outside the timer.

The arrays hold eight or 42,260 objects with an ID, a status, a scope
and nested work hours. `@ids` contains distinct strings like
`"xl20-P000001"`. The stored test uses 408,000 synthetic actions, four
statuses and 42,260 scopes. Both status and scope cycle with row number,
so each status has 10,565 distinct scopes. The stored benchmark enables
typed COLLECT. The grouped query returns its four rows inside a subquery.

### Array results

Each cell gives the median and p95. The small array columns use
microseconds. The large array columns use milliseconds.

| Function and key | 8 before (µs) | 8 after (µs) | 42,260 before (ms) | 42,260 after (ms) |
| --- | ---: | ---: | ---: | ---: |
| `COUNT_DISTINCT(@ids)` | 2.05 / 2.37 | 1.12 / 1.26 | 6.13 / 6.91 | 1.06 / 1.34 |
| `LENGTH(UNIQUE(@ids))` | 2.68 / 2.82 | 1.12 / 1.16 | 8.39 / 9.69 | 1.06 / 1.16 |
| `SUM_BY` on `work.hours` | 4.40 / 6.54 | 1.15 / 1.22 | 44.56 / 45.79 | 8.42 / 9.21 |
| `COUNT_BY` on `status` | 4.93 / 5.53 | 1.17 / 1.22 | 26.99 / 42.26 | 6.18 / 6.81 |
| `COUNT_BY` with `r -> r.status` | 3.61 / 6.56 | 1.23 / 1.27 | 17.07 / 17.34 | 6.03 / 6.22 |
| `COUNT_DISTINCT_BY` on `scope` | 3.42 / 3.88 | 1.18 / 1.23 | 28.71 / 29.68 | 6.00 / 6.27 |
| `DISTINCT_BY` on `status` | 4.69 / 5.46 | 2.16 / 2.22 | 22.70 / 24.01 | 5.31 / 6.08 |
| `MAX_BY` on `work.hours` | 3.24 / 5.28 | 1.26 / 1.30 | 23.79 / 24.50 | 8.36 / 8.67 |
| `KEY_BY` on `status` | 5.75 / 8.97 | 2.27 / 2.42 | 25.04 / 25.37 | 5.49 / 6.13 |

### Stored actions

| Query over 408,000 rows | Median before (ms) | Median after (ms) | p95 before (ms) | p95 after (ms) |
| --- | ---: | ---: | ---: | ---: |
| Count distinct statuses | 14.39 | 11.33 | 14.85 | 11.72 |
| Count distinct scopes | 126.40 | 50.96 | 144.88 | 54.15 |
| Count, sum hours and count distinct scopes per status | 130.42 | 56.29 | 151.83 | 72.55 |

The compatibility tests cover field and lambda reads, validation order,
missing values, mixed numeric types, hash collisions, ties, nested keys
and independent groups with both stored readers. These measurements do
not include revision checks, permission checks or publishing aggregates.
The end-to-end budget for the Tenacy screens still needs validation with
the actual queries and data distribution.
