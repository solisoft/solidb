# Distinct values in SDBQL array pipelines

To count the scopes represented by active rows, use a field path or a
lambda. These expressions give the same number for an array of documents.

```sdbql
RETURN COUNT_DISTINCT_BY(FILTER(@rows, r -> r.active), "scope")
```

```sdbql
RETURN @rows
  |> FILTER(r -> r.active)
  |> DISTINCT_BY(r -> r.scope)
  |> LENGTH()
```

For the first active document per scope, omit the final `LENGTH()`.
For a sorted list of the scopes themselves, use
`SORTED_UNIQUE(MAP(FILTER(@rows, r -> r.active), r -> r.scope))`.

## Execution and limits

- A [simple pipeline](array-pipelines.md) rooted in a bound array, LET
  value or document field can pass references directly to `UNIQUE`,
  `SORTED_UNIQUE`, `DISTINCT_BY`, `ARRAY_UNIQUE_BY` and `COUNT_DISTINCT_BY`.
  `COUNT` and `LENGTH` on a distinct array only need the number of keys.
  They can skip copying the selected values and sorting the result.
- Each new key is compared with retained representatives using SDBQL
  equality. A missing field and an explicit null form one group. For
  `[1.0, 1, "1"]`, the result of `UNIQUE` is `[1.0, "1"]`. A discarded
  value cannot hide a later key, even when a float compares equal to
  two different large integers. `SORTED_UNIQUE` sorts the first
  representatives after selection.
- Text paths such as `"items.0.id"` can address array positions. A
  lambda like `r -> r.x.k` reads two fields. Computed keys, expressions
  that can fail and unsupported pipelines use ordinary evaluation, which
  can build intermediate arrays. Original validation still applies.
  For example, `LENGTH(SORTED_UNIQUE(null))` returns zero and
  `LENGTH(UNIQUE(null))` raises an error.
- For fixed-size keys and a fixed pipeline, the expected cost is O(n)
  time and O(k) temporary space for n rows and k distinct keys.
  Returning sorted values adds O(k log k) time. For a known input size,
  once at least 16 keys and a quarter of the input are distinct, the
  executor reserves space for the remaining keys. This reduces repeated
  table growth but can leave spare capacity if later rows repeat.
  Filtered streams grow on demand. No persistent index, cache or
  write-path work is added.

## Uncached measurements

Each cell gives the median / p95. The baseline is `a4594d51` with the
same timing harness. Both optimized CI binaries ran on logical CPU 4 of
an AMD Ryzen 7 255. Three paired batches ran in alternating order. Each
batch used one warm-up and 21 timed executions per expression and size.
The table gives the median of the three batch medians and the median of
the three nearest-rank p95s (11th and 20th sorted times per batch).

The executor runs each parsed query directly and checks the result
inside the timed interval. Data generation, parsing, binding, storage
reads, result caching and HTTP are outside the measurement. Each row
holds a unique scope ID, a status, an active flag and nested work hours.
IDs start at `xl20-P000001` and follow the permutation
`(i * 7919) % n + 1` for zero-based row i. Status cycles through open,
closed, pending and late. All rows except late ones are active.

| Expression | 8 before | 8 after | 42,260 before | 42,260 after |
| --- | ---: | ---: | ---: | ---: |
| `UNIQUE(MAP(@rows, r -> r.status))` | 1.79 / 2.14 µs | 1.35 / 1.56 µs | 10.16 / 11.30 ms | 7.79 / 8.34 ms |
| `SORTED_UNIQUE(MAP(FILTER(@rows, r -> r.active), r -> r.status))` | 2.03 / 2.19 µs | 1.46 / 1.62 µs | 8.35 / 9.43 ms | 5.72 / 6.00 ms |
| `LENGTH(UNIQUE(MAP(@rows, r -> r.scope)))` | 2.31 / 2.43 µs | 1.44 / 1.50 µs | 13.74 / 14.06 ms | 4.25 / 4.52 ms |
| `COUNT(SORTED_UNIQUE(MAP(@rows, r -> r.scope)))` | 2.63 / 2.73 µs | 1.43 / 1.49 µs | 17.44 / 18.05 ms | 4.56 / 5.21 ms |
| `@rows \|> MAP(r -> r.status) \|> SORTED_UNIQUE() \|> COUNT()` | 2.04 / 2.43 µs | 1.35 / 1.40 µs | 9.50 / 9.98 ms | 6.71 / 7.21 ms |
| `LENGTH(DISTINCT_BY(@rows, r -> r.scope))` | 3.36 / 3.95 µs | 1.37 / 1.47 µs | 24.28 / 24.93 ms | 4.47 / 4.67 ms |
| `COUNT(DISTINCT_BY(@rows, 'scope'))` | 3.27 / 3.82 µs | 1.29 / 1.35 µs | 24.56 / 25.19 ms | 4.82 / 5.21 ms |
| `COUNT_DISTINCT_BY(FILTER(@rows, r -> r.active), 'status')` | 2.82 / 3.20 µs | 1.26 / 1.31 µs | 19.68 / 19.88 ms | 5.10 / 5.26 ms |
| `LENGTH(UNIQUE(@ids))` | 1.13 / 1.22 µs | 1.15 / 1.21 µs | 755.39 / 812.59 µs | 627.56 / 654.58 µs |
| `COUNT_DISTINCT(MAP(@rows, r -> r.scope))` | 1.36 / 1.41 µs | 1.34 / 1.40 µs | 5.25 / 5.61 ms | 4.33 / 5.06 ms |

The last two rows are controls that already avoided building a distinct
array. With eight IDs the plain count changed by 0.02 µs. A separate
run of `field_aggregates` with 42,260 sequential IDs measured
`LENGTH(UNIQUE(@ids))` at 1.05 / 1.11 ms before and 0.64 / 0.64 ms
after. Absolute timings depend on the workload. These measurements
do not establish the end-to-end latency of loading 408,000 actions,
checking permissions or validating aggregate freshness.

## Reproduce

Copy `crates/solidb-sdbql/tests/array_distinct.rs` to the baseline
checkout to compare both versions. Run the compatibility tests first.
They cover empty inputs, mixed keys, signed zero, numeric collisions
during table growth, missing fields, nested paths, per-row filters,
argument validation and the order of errors.

```sh
cargo test --profile ci --locked -p solidb-sdbql --test array_distinct
cargo test --profile ci --locked -p solidb-sdbql --test array_distinct -- --ignored --exact timings --nocapture --test-threads=1
cargo test --profile ci --locked -p solidb-sdbql --test field_aggregates -- --ignored --exact array_timings --nocapture --test-threads=1
```
