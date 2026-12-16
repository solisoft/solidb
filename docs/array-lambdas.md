# Array lambdas in SDBQL

When an array is already available in a bind parameter, a LET binding or
a document field, SDBQL can read it in place. For example, these queries
return the first matching row and the number of matching rows respectively.

```sdbql
RETURN FIND(@rows, r -> r.id == @id)
```

```sdbql
RETURN @rows |> FILTER(r -> r.work.hours >= 5) |> COUNT()
```

## Which work can be skipped

- `FIND` and `FIND_FIRST` copy only the first match for a simple field
  comparison. `FIND_INDEX` returns the position. None of these needs to
  visit the remaining rows. `ALL`, `EVERY`, `SOME`, `NONE` and the
  `ANY` quantifier also stop at the deciding row.
- `FILTER`, `MAP`, `FILTER_MAP` and `FLAT_MAP` can read fields directly.
  `COUNT` and `LENGTH` immediately around these calls can skip the output
  array. This also works for single-lambda pipelines ending in `COUNT()`
  or `LENGTH()`.
- `LENGTH(MAP(@rows, r -> r.work.hours))` uses the size of the input.
  A direct read always produces one value per element, including null for
  missing fields. A mapper that could fail still runs. For `FILTER_MAP`,
  the mapper runs only for matching rows, before the next predicate.
  `FLAT_MAP` adds the lengths of returned arrays and counts each scalar once.
- `TAKE_WHILE` and `DROP_WHILE` stop testing at the first falsy predicate.
  When only the length is needed, the position of that row and the input
  length determine the answer.

The executor prepares static field paths once and reads each visited row
separately. It keeps the distinction between `r.work.hours` and `r["work.hours"]`, which first
checks for a literal key containing a dot. Captured LET values share their
existing storage. Parameters can shadow a capture without modifying it.

Interpreted expressions can still copy each row they visit. Computed inputs
such as subqueries still need to produce their own arrays. See
[array pipelines](array-pipelines.md) for the chains that can stream their results.
Each full traversal
takes linear time for fixed-size rows and constant-cost lambdas. The direct
MAP length check takes constant time once the input is available. The
optimization adds no persistent state or write overhead.

## Measurements

The test uses the same queries and assertions on commit `46712771` and the
optimized executor. Each row has an integer ID, a status cycling through
four values, a distinct scope string and nested work hours cycling from
zero to nine. `@open` is the string `"open"` and `@last` is the last ID.
The input is bound before timing starts.

Each cell gives the median and nearest-rank p95 of 21 runs after one warm-up
on an AMD Ryzen 7 255. The timer includes direct execution and verification
of the returned values. It excludes parsing, transport, result caching
and input construction. The small array columns use microseconds. The
large array columns use milliseconds, including values below 0.01 ms.

| Expression | 8 before (µs) | 8 after (µs) | 42,260 before (ms) | 42,260 after (ms) |
| --- | ---: | ---: | ---: | ---: |
| `FIND(@rows, r -> r.id == 0)` | 2.89 / 3.42 | 1.29 / 1.72 | 15.59 / 35.22 | 0.00135 / 0.00252 |
| `FIND_INDEX(@rows, r -> r.id == @last)` | 3.01 / 3.52 | 1.37 / 1.42 | 16.26 / 17.92 | 2.45 / 2.71 |
| `EVERY(@rows, r -> r.status)` | 3.03 / 3.29 | 1.14 / 1.20 | 16.30 / 16.80 | 3.22 / 3.51 |
| `COUNT(@rows \|> FILTER(r -> r.work.hours >= 5))` | 3.72 / 4.24 | 1.48 / 1.54 | 29.00 / 31.36 | 7.64 / 7.90 |
| `LENGTH(FILTER(@rows, r -> r.status == @open))` | 3.55 / 3.82 | 1.49 / 1.53 | 28.56 / 49.28 | 5.49 / 5.93 |
| `LENGTH(MAP(@rows, r -> r.scope))` | 3.26 / 3.58 | 0.97 / 1.00 | 18.60 / 41.25 | 0.00099 / 0.00119 |
| `@rows \|> DROP_WHILE(r -> r.id < 1) \|> COUNT()` | 3.11 / 3.48 | 1.18 / 1.22 | 15.14 / 16.01 | 0.00121 / 0.00129 |
| `COUNT(FILTER_MAP(@rows, r -> r.status == @open, r -> r.scope))` | 3.66 / 3.99 | 1.65 / 1.84 | 16.80 / 17.74 | 5.74 / 6.37 |
| `LENGTH(TAKE_WHILE(@rows, r -> r.id < @last))` | 3.38 / 3.84 | 1.45 / 1.48 | 17.63 / 18.16 | 3.60 / 4.13 |
| `MAP(@rows, r -> r.id)` | 2.88 / 3.14 | 1.21 / 1.29 | 16.48 / 17.44 | 2.41 / 2.57 |
| `FILTER_MAP(@rows, r -> r.status == @open, r -> r.id)` | 3.34 / 3.65 | 1.62 / 1.67 | 17.08 / 17.40 | 6.74 / 6.98 |

These are synthetic in-memory array measurements. They exclude stored
collection scans, access checks and the end-to-end rendering of a screen.

## Running the tests

```sh
cargo test --profile ci --locked -p solidb-sdbql --test array_lambdas
cargo test --profile ci --locked -p solidb-sdbql --test array_lambdas -- --ignored --nocapture --test-threads=1
```

The compatibility tests check bound and computed arrays, empty inputs,
mixed types, first and last matches, pipeline calls, nested and optional
fields, changing captures, shadowing, short-circuiting and error order.
