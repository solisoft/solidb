# Selecting rows from SDBQL arrays

Use `SLICE` for a page of matching rows or `NTH` for a single match. This
query skips the first open row and returns up to ten more in their original
order. It can stop at the eleventh open row.

```sdbql
RETURN SLICE(FILTER(@rows, r -> r.open), 1, 10)
```

The same page can feed another operation. Here the output contains only
the IDs, so the engine can avoid copying even the ten matching documents.

```sdbql
RETURN @rows
  |> FILTER(r -> r.open)
  |> DROP(1)
  |> TAKE(10)
  |> MAP(r -> r.id)
```

## How much work each operation does

- A bound array, LET value or document field is already in memory.
  `NTH(@rows, @i)` can locate its row in constant time and copy just that
  value. `SLICE`, `TAKE` and `DROP` (also `SKIP`) copy the selected range.
  Reading a large result still costs time proportional to its size.
- After a [simple filter or projection](array-pipelines.md), `FIRST`,
  `NTH` and brackets count positions among the surviving values.
  `LAST` and negative indexes can search from the end through projections
  and filters. A missing match can require reading the whole array.
- Nonnegative page bounds can stream through a chain. A page before a
  filter limits the rows that the filter sees. A page after a filter
  counts only matches. An offset past the last match can still require
  a full scan.
- A negative `SLICE` start counts from the end. A negative length excludes
  that many final members. These bounds may require a counting pass after
  filtering. A nested relative slice can still build an intermediate array.
  `TAKE` and `DROP` treat negative counts as zero.
- `TAKE_WHILE`, `DROP_WHILE` and pages of filtered rows depend on input
  order. The executor reads them forwards. A negative index can require
  two passes in such cases. The counting pass copies the plan and keeps
  the original rows in place.

Only infallible upstream steps qualify. For example, a failing assertion
in the last row of a mapper still raises an error under `FIRST`. Computed
bounds of the final call run in order even on empty input. Bounds of
intermediate steps must be available by reference to stream. Subqueries
still have to produce their inputs. The change adds no persistent state or
write overhead.

## Uncached timings

Each cell gives **median / p95** with its unit. Both versions ran on the
same logical CPU of an AMD Ryzen 7 255 using the optimized CI profile.
The baseline is `f89dae9d` with the same timing harness. For each version,
size and query there were three batches, each with a warm-up and 21 timed
runs. The median and nearest-rank p95 are observations 11 and 20 in sorted
order. The table shows the median of each statistic across the three batches.

The harness calls the executor directly and checks the result on every
timed run. It excludes parsing, data generation, bind setup, storage I/O,
HTTP and the result cache. Row `i` has a zero-based ID, a unique scope
starting at `xl20-P000001`, `work.hours = i % 10` and `open` true every
fourth row starting at zero. The page size is ten and `@offset` is half
the number of source rows.

| Expression | 8 before | 8 after | 42,260 before | 42,260 after |
| --- | ---: | ---: | ---: | ---: |
| `NTH(@rows, @offset)` | 2.88 / 3.39 µs | 1.06 / 1.24 µs | 62.60 / 69.33 ms | 1.12 / 1.31 µs |
| `SLICE(@rows, @offset, @size)` | 3.97 / 4.18 µs | 1.88 / 1.93 µs | 15.20 / 16.94 ms | 3.54 / 4.03 µs |
| `FIRST(FILTER(@rows, r -> r.open))` | 2.03 / 2.16 µs | 1.26 / 1.30 µs | 8.72 / 9.88 ms | 1.29 / 1.32 µs |
| `LAST(FILTER(@rows, r -> r.open))` | 2.04 / 2.08 µs | 1.30 / 1.37 µs | 8.74 / 10.52 ms | 1.33 / 1.37 µs |
| `FILTER(@rows, r -> r.open)[1]` | 1.82 / 1.87 µs | 1.24 / 1.30 µs | 9.24 / 9.91 ms | 1.27 / 1.30 µs |
| `SLICE(FILTER(@rows, r -> r.open), 1, @size)` | 2.21 / 2.33 µs | 1.48 / 1.55 µs | 8.72 / 9.83 ms | 4.59 / 5.64 µs |
| `@rows \|> FILTER(r -> r.open) \|> DROP(1) \|> TAKE(@size) \|> MAP(r -> r.id)` | 2.76 / 2.93 µs | 1.63 / 1.77 µs | 12.99 / 15.02 ms | 2.29 / 3.04 µs |
| `SUM(TAKE(DROP(MAP(FILTER(@rows, r -> r.open), r -> r.id), 1), @size))` | 2.35 / 2.42 µs | 1.57 / 1.62 µs | 3.07 / 4.03 ms | 2.04 / 2.19 µs |
| `SLICE(FILTER(@rows, r -> r.open), @offset, @size)` | 1.97 / 2.02 µs | 1.23 / 1.25 µs | 8.84 / 9.67 ms | 795.62 / 1105.56 µs |
| `COUNT(FILTER(@rows, r -> r.open))` | 1.11 / 1.14 µs | 1.09 / 1.13 µs | 2.67 / 3.52 ms | 904.80 / 1558.76 µs |
| `FIRST(@rows)` | 1.03 / 1.06 µs | 1.01 / 1.03 µs | 1.01 / 1.15 µs | 1.03 / 1.42 µs |

With 42,260 rows, the page at offset one needs just 41 source rows.
The page at `@offset` starts beyond all 10,565 matches and scans the
entire array. The last two queries are controls. Direct `FIRST(@rows)`
already borrowed the input. Its median rose by 0.02 µs on the large
array. These executor timings do not establish end-to-end latency for
Tenacy's screens.

## Checks on existing pipelines

An intermediate version increased the p95 for `COUNT(FILTER(...))`
from 2.64 to 3.02 ms. A repeat gave 3.86 and 3.84 ms respectively.
Two existing chains also showed higher medians. To reduce per-row
work, the executor now checks for dots in static field names once
when it prepares the lambda. It keeps the original lookup order for
literal keys containing dots. Simple count and filter loops can skip
the checks for page boundaries.

For comparison, the following measurements use the existing
[array pipeline fixture](array-pipelines.md) with 42,260 rows. These
are medians of five batches per version, each with the same warm-up
and 21 timed executions. Each cell gives median / p95.

| Expression | Before | After |
| --- | ---: | ---: |
| `MAP(FILTER(@rows, r -> r.status == @open), r -> r.id)` | 4.54 / 5.01 ms | 3.61 / 4.55 ms |
| `@rows \|> FILTER(r -> r.status == @open) \|> MAP(r -> r.work.hours) \|> SUM()` | 6.09 / 6.58 ms | 5.95 / 7.44 ms |
| `SUM(MAP(@rows, r -> r.work.hours))` | 6.07 / 7.00 ms | 5.93 / 6.46 ms |
| `COUNT_DISTINCT(MAP(@rows, r -> r.scope))` | 4.02 / 4.73 ms | 3.66 / 4.42 ms |
| `COUNT(FILTER(MAP(@rows, r -> r.work.hours), h -> h >= 5))` | 6.25 / 6.89 ms | 5.87 / 6.39 ms |
| `FIND_INDEX(FILTER(@rows, r -> r.status == @open), r -> r.id == 4)` | 1.48 / 1.65 µs | 1.41 / 1.53 µs |
| `@rows \|> FILTER(r -> r.status == @open) \|> FILTER(r -> r.work.hours >= 5) \|> COUNT()` | 6.16 / 7.33 ms | 5.72 / 6.30 ms |
| `MAX(MAP(@rows, r -> r.scope))` | 3.27 / 3.76 ms | 3.31 / 3.86 ms |
| `LENGTH(FILTER(@rows, r -> r.status == @open))` | 4.28 / 4.73 ms | 3.70 / 4.66 ms |

The filtered sum has a lower median and a higher p95. The projected
maximum rose slightly on both measures. The measurements vary between
runs, so small differences should be interpreted with caution.

## Reproduce

Copy `crates/solidb-sdbql/tests/array_selection.rs` to a checkout of
`f89dae9d` to run the same tests and measurements there. Repeat the
second command three times per version and the third five times.
On Linux, prefix both timing commands with
`taskset -c 4` to run on logical CPU 4.

```sh
cargo test --profile ci --locked -p solidb-sdbql --test array_selection
cargo test --profile ci --locked -p solidb-sdbql --test array_selection -- --ignored --nocapture --test-threads=1
cargo test --profile ci --locked -p solidb-sdbql --test array_pipelines -- --ignored --nocapture --test-threads=1
```

The compatibility tests compare direct calls, pipes and counts against
eager calls on materialized input. They cover empty results, missing fields,
mixed values, fractional and extreme integer bounds, reverse reads, stage
order, repeated execution, invalid keys and error order.
