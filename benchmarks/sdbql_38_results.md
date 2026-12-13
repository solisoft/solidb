# SDBQL 3.8 development measurements

12 December 2026. Local Linux server built with the optimized CI profile.
Both experiments used an isolated database, disabled query caching and
checked every returned value. A separate XL20 seed ran concurrently.
Treat the times as indicative. Neither experiment measures the application.

## Selective tag membership

Run `python3 benchmarks/sdbql_38.py --scale target/ci/solidb` on Linux.
Each tenant has 100,000 documents, each with two numeric tags. The two
requested tags overlap. Each tenant has 30 matching documents.
The reference query forces a tenant index with LENGTH(INTERSECTION(...)).
The alternative forces a multikey index with CONTAINS_ANY. Both require
IS_ARRAY and sort by the same numeric field.

| Documents | Requests per sweep | Reference ms | Multikey ms | Reference RSS MiB | Multikey RSS MiB |
|---:|---:|---:|---:|---:|---:|
| 100,000 | 1 | 340.093 | 0.161 | 440.8 | 414.4 |
| 1,000,000 | 10 | 3,111.625 | 2.968 | 1,133.2 | 1,029.8 |
| 10,000,000 | 100 | 36,154.806 | 53.155 | 5,803.3 | 5,649.4 |

Each time is the median of three sums of server execution times after a
warm-up sweep. RSS samples cover the entire server including its cache,
taken every 20 ms. The reference runs first. Cache state carries across
runs. Each multikey probe visits 40 postings and keeps 30 distinct document
keys by construction. These counts are inferred from the data distribution.
Writes and index build time are excluded.

## Latest reading per device

Run `python3 benchmarks/sdbql_38.py --latest target/ci/solidb`.
A single tenant has 100,000 readings across 1,000 devices. The query selects each device’s highest timestamp
and sorts the winners by device. The median of five warm runs after one
warm-up fell from 142.609 ms to 17.788 ms after adding the persistent
index on tenant, device and timestamp. The indexed path still walks the
tenant's entries. It retrieves the 1,000 winning documents.

## Intersecting common and rare tags

Run `python3 benchmarks/sdbql_38.py --pages target/ci/solidb`. The 50,000
documents each contain tags 1, 2 and 3, a fourth tag equal to the row
number modulo 1,000, and a 400-byte payload. Exactly 50 contain tag 777.
The query forces a multikey index on the group and tags, guards the
array type and checks all 50 results. Each figure is the median server
execution time of four uncached queries after one warm-up.

| CONTAINS_ALL values | Before (56b7ee32) | Combining index entries |
|---|---:|---:|
| 777, 1 | 107.290 ms | 0.230 ms |
| 1, 2, 3, 777 | 371.709 ms | 0.390 ms |

This distribution favors starting from the rare tag. Equally frequent
tags may show smaller gains. The single-tag path is unchanged.

## Pages in ascending order

The same `--pages` run uses a non-sparse persistent index on the unique
values 1 to 50,000. Each query checks every value returned. Figures are
medians of four server times after a warm-up, with query caching disabled.

| Page | Before (2a3c708c) | Index walk |
|---|---:|---:|
| First 20 values with FULL_COUNT() | 143.362 ms | 0.789 ms |
| 20 values after offset 49,000 | 208.972 ms | 1.470 ms |

Counting still visits every entry. The deep page skips 49,000 entries
before loading documents. A cursor on the last unique value can seek
directly to the next page (0.051 ms in the same run).

## Verification with snapshot reads

The final run on 12 December repeated both `--pages` and `--latest` with
the snapshot shared by the index and document reads. All results matched.
XL20 and a local test build were running separately. The differences
between runs include machine load and do not isolate snapshot overhead.

| Query | Median server time |
|---|---:|
| First 20 values with FULL_COUNT() | 0.904 ms |
| 20 values after offset 49,000 | 1.655 ms |
| 20 values after the cursor | 0.077 ms |
| CONTAINS_ALL with 777 and 1 | 0.310 ms |
| CONTAINS_ALL with 1, 2, 3 and 777 | 0.432 ms |
| LATEST BY without the compound index | 127.040 ms |
| LATEST BY with the compound index | 18.708 ms |

For a repeatable regression check independent of machine speed, run
`cargo test --profile ci --test storage ordered_pages_and_rare_intersections`.
It verifies the page values, totals and rare matches under an eight-row
intermediate limit. A nine-row page must still hit that limit.

### Optional counts by string value

Run `python3 benchmarks/sdbql_38.py --counts target/ci/solidb`. One local
CI-profile run on 2026-12-13, with other tests running, compared two
collections without secondary indexes. Ten batches inserted 100,000 rows,
90% matching. Insert time is wall time. Count time is the median of nine
server timings after warm-up with query caching disabled.

| Collection | Insert (ms) | Warm count (ms) |
|---|---:|---:|
| Default | 408.6 | 3.9522 |
| Counted | 453.0 | 0.0156 |

A second run measured 3.8363 and 0.0109 ms for the counts, with inserts
taking 364.5 and 426.4 ms respectively. The script checks staged changes,
rollback, commit, both values and a missing value after an update
and a deletion. This measures a warm counter maintained from empty. It
does not measure restart cost or predict latency on an existing XL20 dataset.

### Edit distance after v3.8.0

Run `python3 benchmarks/sdbql_38.py --levenshtein BINARY` for each build.
Both binaries were compiled locally with `cargo build --profile ci --locked --bin solidb`
on an AMD Ryzen 7 255. The baseline uses the v3.8.0 tag. The other build
includes the bit-vector and banded algorithms. Each cell reports the median
of two runs in alternating order (before, after, after, before). Each run
takes the median of nine server timings after one warm-up, with result
caching disabled. These are full scans with a count, in milliseconds.

| Characters | Documents | LEVENSHTEIN <= 2 (ms) | Speedup | LEVENSHTEIN_MATCH (threshold 2, ms) | Speedup |
|---:|---:|---:|---:|---:|---:|
| 8 | 100,000 | 77.76 → 40.78 | 1.91× | 79.55 → 46.15 | 1.72× |
| 16 | 100,000 | 117.52 → 43.01 | 2.73× | 121.57 → 45.74 | 2.66× |
| 32 | 100,000 | 227.17 → 49.08 | 4.63× | 230.96 → 47.52 | 4.86× |
| 64 | 10,000 | 61.80 → 5.86 | 10.54× | 63.64 → 4.93 | 12.90× |
| 128 | 10,000 | 207.44 → 11.24 | 18.45× | 207.90 → 5.02 | 41.42× |
| 32 Unicode | 10,000 | 23.67 → 7.80 | 3.03× | 25.54 → 9.59 | 2.66× |

The first five cases use random ASCII strings with one match per 5,000
documents. Equal lengths rule out rejection by length alone. Most pairs
differ early, which favours the threshold test. In the last case every
Unicode pair differs at both ends by exactly two substitutions, so every
row matches. The benchmark checks each result count. No index is involved.
