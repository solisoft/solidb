# Streaming array pipelines in SDBQL

When an array is already available in a bind parameter, a LET binding or
a document field, simple [array lambdas](array-lambdas.md) can pass each
matching value directly to the next function. Both nested calls and pipes
work. This example totals the hours of open rows in a single pass.

```sdbql
RETURN @rows
  |> FILTER(r -> r.status == @open)
  |> MAP(r -> r.work.hours)
  |> SUM()
```

A search can also stop the filter. With active rows at source positions 0
and 4, a match on the second active row returns index 1 and inspects just
the first five source rows.

```sdbql
RETURN FIND_INDEX(FILTER(@rows, r -> r.active), r -> r.id == @id)
```

## Which steps can stream

- `MAP` can return its parameter or a field such as `r.work.hours`.
  `FILTER`, `TAKE_WHILE` and `DROP_WHILE` can test a value directly or
  compare it to a literal, bind variable or captured value using
  `==`, `!=`, `<`, `<=`, `>` or `>=`. The two-lambda form
  `FILTER_MAP(@rows, r -> r.active, r -> r.id)` combines these steps.
- `SUM`, `AVG`, `PRODUCT`, `MIN`, `MAX` and `COUNT_DISTINCT` use the same
  arithmetic, ordering and equality rules as on a materialized array.
  Ties for minimum and maximum retain the first representation. `COUNT`
  and `LENGTH` can skip a trailing field projection, since missing fields
  still produce one null per row.
- [Distinct values](array-distinct.md) can come directly from these steps.
  For example, `LENGTH(DISTINCT_BY(FILTER(@rows, r -> r.active), "scope"))`
  counts active scopes without copying the matching documents.
- A final array lambda can consume streamed rows. Searches and quantifiers
  can stop early. A final `MAP` or `FLAT_MAP` still builds its returned
  array when the caller asks for it.
- [Array selection](array-selection.md) can stop a filter at the end of
  a requested page. `LAST` and negative indexes can scan a simple filter
  backwards to find matches near the end.

Only upstream steps that cannot fail or have side effects can be skipped.
For example, `FIND(FILTER(@a, x -> ASSERT(x < 3)), x -> x == 1)` still
raises an error on `[1, 2, 3]`. Arithmetic, calls inside a lambda and
upstream `FLAT_MAP` can require intermediate arrays. A subquery must still
produce its own input array.

For a fixed chain and fixed-size rows, a full pass takes linear time
with expected constant-time lookups for distinct values. The executor
keeps one plan per step, plus the final output and any distinct keys.
No persistent index, cache entry or write-path work is added.

## Uncached measurements

Each cell shows median / p95. The small array uses microseconds and the
large array uses milliseconds. The baseline is `333da722` with the same
test harness. Both binaries ran locally on an AMD Ryzen 7 255 using the
optimized CI profile. Each expression had one warm-up followed by 21
timed executions. The 11th and 20th sorted observations give the
median and nearest-rank p95.

The harness calls the executor directly and checks each result inside
the timed interval. It excludes data generation, parsing, bind setup,
storage reads, HTTP and the result cache. Row `i` has zero-based `id`,
a unique `scope` starting at `xl20-P000001`, and `work.hours = i % 10`.
Statuses cycle through open, pending, late and closed. The `@open`
parameter holds the string `"open"`. The last row of the table is a
single-filter control.

| Expression | 8 before (µs) | 8 after (µs) | 42,260 before (ms) | 42,260 after (ms) |
| --- | ---: | ---: | ---: | ---: |
| `MAP(FILTER(@rows, r -> r.status == @open), r -> r.id)` | 3.12 / 3.67 | 1.34 / 1.65 | 13.48 / 19.56 | 6.01 / 6.57 |
| `@rows \|> FILTER(r -> r.status == @open) \|> MAP(r -> r.work.hours) \|> SUM()` | 3.63 / 3.71 | 1.39 / 1.50 | 12.50 / 12.85 | 5.84 / 6.02 |
| `SUM(MAP(@rows, r -> r.work.hours))` | 2.48 / 2.58 | 1.24 / 1.33 | 6.28 / 7.03 | 5.80 / 5.95 |
| `COUNT_DISTINCT(MAP(@rows, r -> r.scope))` | 2.71 / 2.84 | 1.32 / 1.42 | 6.99 / 7.24 | 4.86 / 5.17 |
| `COUNT(FILTER(MAP(@rows, r -> r.work.hours), h -> h >= 5))` | 2.11 / 3.69 | 1.38 / 1.44 | 7.88 / 8.11 | 7.31 / 7.88 |
| `FIND_INDEX(FILTER(@rows, r -> r.status == @open), r -> r.id == 4)` | 2.13 / 2.22 | 1.38 / 1.52 | 12.60 / 15.09 | 0.00137 / 0.00152 |
| `@rows \|> FILTER(r -> r.status == @open) \|> FILTER(r -> r.work.hours >= 5) \|> COUNT()` | 2.37 / 2.42 | 1.44 / 1.53 | 14.24 / 14.99 | 6.79 / 7.07 |
| `MAX(MAP(@rows, r -> r.scope))` | 1.50 / 1.57 | 1.04 / 1.08 | 6.17 / 6.36 | 4.94 / 5.35 |
| `LENGTH(FILTER(@rows, r -> r.status == @open))` | 1.44 / 1.47 | 1.12 / 1.14 | 7.15 / 7.53 | 5.39 / 5.71 |

The search for ID 4 ends after five input rows at both sizes. A miss can
still require a full traversal. These in-memory results do not measure
Tenacy's end-to-end permissions check or the cost of loading 408,000
actions.

## Reproduce

Run the compatibility tests and the timing harness separately. To repeat
the baseline, copy the same test file into a checkout of `333da722`.

```sh
cargo test --profile ci --locked -p solidb-sdbql --test array_pipelines
cargo test --profile ci --locked -p solidb-sdbql --test array_pipelines -- --ignored --nocapture --test-threads=1
```

The tests compare nested and piped operations with materialized inputs.
They cover empty arrays, missing fields, nulls, numeric ties and signed
zero, mixed values, filter order, repeated execution and error order.
