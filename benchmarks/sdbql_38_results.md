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

## String functions after 3.8.0

13 December 2026. Run `python3 benchmarks/sdbql_38.py --strings BEFORE AFTER`.
The baseline is `e7c223e1`. Both binaries use the optimized CI profile.
Each cell gives server milliseconds before and after for 1,000 documents.
The query counts non-null results with the result cache off. The control
reads the string field alone. The count checks that all rows participated.
Separate unit tests compare scores with scalar implementations.

Four runs per binary alternate order. Each run uses a fresh database and
reports the median of nine samples after one warm-up. The table gives the
median across runs. Inputs use seed 44 and blocks of eight characters
starting with A and ending with a space. LIKE tests the matching prefix
`A%`. Search uses lowercase `a` without bounds. Scores compare against a
separate generated target with gram size 3 where applicable. Small changes
on sub-millisecond queries can be timing noise.

| Function | ASCII 32 | Unicode 32 | ASCII 128 | Unicode 128 |
|---|---:|---:|---:|---:|
| Control | 0.106 → 0.110 (0.96x) | 0.212 → 0.210 (1.01x) | 0.118 → 0.112 (1.05x) | 0.507 → 0.492 (1.03x) |
| LIKE | 0.584 → 0.536 (1.09x) | 0.745 → 0.640 (1.16x) | 0.735 → 0.526 (1.40x) | 1.629 → 1.110 (1.47x) |
| FIND_FIRST | 0.563 → 0.532 (1.06x) | 0.780 → 0.688 (1.13x) | 0.675 → 0.537 (1.26x) | 1.497 → 1.290 (1.16x) |
| FIND_LAST | 0.546 → 0.527 (1.04x) | 0.776 → 0.674 (1.15x) | 0.688 → 0.546 (1.26x) | 1.675 → 1.160 (1.44x) |
| ENCODE_URI | 0.509 → 0.477 (1.07x) | 1.517 → 0.810 (1.87x) | 0.827 → 0.648 (1.28x) | 4.288 → 2.140 (2.00x) |
| CAMEL_CASE | 0.956 → 0.814 (1.17x) | 1.964 → 1.359 (1.44x) | 2.739 → 2.430 (1.13x) | 6.009 → 4.542 (1.32x) |
| KEBAB_CASE | 0.937 → 0.743 (1.26x) | 1.782 → 1.281 (1.39x) | 2.378 → 2.105 (1.13x) | 5.611 → 4.073 (1.38x) |
| SNAKE_CASE | 0.895 → 0.742 (1.21x) | 2.043 → 1.274 (1.60x) | 2.321 → 1.983 (1.17x) | 5.511 → 4.202 (1.31x) |
| JARO_WINKLER | 1.964 → 1.365 (1.44x) | 2.436 → 1.585 (1.54x) | 11.039 → 2.180 (5.06x) | 10.558 → 3.625 (2.91x) |
| SIMILARITY | 4.142 → 3.479 (1.19x) | 6.175 → 4.317 (1.43x) | 14.107 → 10.509 (1.34x) | 21.712 → 15.305 (1.42x) |
| NGRAM_MATCH | 4.216 → 3.632 (1.16x) | 6.253 → 4.448 (1.41x) | 14.414 → 10.519 (1.37x) | 21.726 → 15.660 (1.39x) |
| NGRAM_SIMILARITY | 4.329 → 2.493 (1.74x) | 4.412 → 2.700 (1.63x) | 64.299 → 6.991 (9.20x) | 64.533 → 8.243 (7.83x) |
| NGRAM_POSITIONAL_SIMILARITY | 6.029 → 3.795 (1.59x) | 6.308 → 4.074 (1.55x) | 87.282 → 43.468 (2.01x) | 88.210 → 44.367 (1.99x) |

## Non-string functions after 3.8.0

13 December 2026. Compare the code at `f2dff778` and `00ff9aa6` with
`python3 benchmarks/sdbql_38.py --functions BEFORE AFTER > results.csv`.
Both local binaries use the optimized CI profile. Each of the 221 cases
reports the median of four server timings per binary in alternating order.
Each timing is the median of nine requests after a warm-up. Query caching
is disabled. Timings include the query and scan overhead.

- Shared parameters use one array or object across 1,000 sorted results.
  The benchmark checks each result against a Python reference.
- Stored arrays and objects use 100 rows with separate values per row.
  Scalars use 1,000 rows. The timed scan counts non-null results. A separate
  check compares a fixed document across runs for the original 204 cases.
- The suffix denotes array length or object size. Small differences near
  parity can be noise. The shared parameter results apply to repeated
  lookups within one query. Reading stored fields has a different cost.

| Case | Before (ms) | After (ms) | Speedup |
|---|---:|---:|---:|
| `shared1024 GET(@o,w.k)` | 24.669 | 0.980 | 25.16× |
| `shared1024 HAS(@o,w.k)` | 24.758 | 0.978 | 25.30× |
| `shared1024 CONTAINS_ANY(@a,[w.i])` | 69.202 | 0.899 | 76.94× |
| `shared1024 CONTAINS_ALL(@a,[w.i])` | 69.283 | 0.910 | 76.14× |
| `shared1024 INTERSECTION_COUNT(@a,[w.i])` | 46.140 | 0.908 | 50.81× |
| `shared1024 w.i IN @a` | 0.759 | 0.687 | 1.10× |
| `objects1024 GET(w.o,'k0')` | 15.718 | 13.157 | 1.20× |
| `objects1024 DEEP_MERGE(w.o,{k0:7})` | 33.173 | 15.876 | 2.09× |
| `lists1024 UNION(w.a,w.b)` | 19.969 | 10.376 | 1.92× |
| `lists1024 INTERSECTION(w.a,w.b)` | 23.895 | 13.193 | 1.81× |
| `lists1024 INTERSECTION_COUNT(w.a,w.b)` | 22.655 | 9.986 | 2.27× |
| `lists1024 VECTOR_DISTANCE(w.a,w.b)` | 7.539 | 6.098 | 1.24× |
| `lists1024 VECTOR_SIMILARITY(w.a,w.b)` | 7.609 | 6.250 | 1.22× |
| `lists32 APPROX_COUNT_DISTINCT(w.a)` | 4.615 | 0.210 | 21.99× |
| `lists1024 APPROX_COUNT_DISTINCT(w.a)` | 9.951 | 5.792 | 1.72× |
| `scalar1 DATE_ADD_BUSINESS_DAYS(w.d,250)` | 3.362 | 0.844 | 3.98× |
| `scalar1 DATE_ADD_BUSINESS_DAYS(w.d,5)` | 0.858 | 0.870 | 0.99× |
| `scalar1 DATE_ADD_BUSINESS_DAYS(w.d,2500)` | 26.220 | 1.039 | 25.23× |

Seven cases took over 10% longer in the full sweep. A separate repeat
with the same fixtures, sample counts and two controls did not reproduce
a slowdown above 10% for any of the seven. The repeat covered COUNT_DISTINCT,
VARIANCE, CUMULATIVE_SUM, ZSCORE and EMA on 256 elements, DATE_FORMAT and
direct access to the shared 1,024-key object. DATE_FORMAT remained 3.3%
slower in that repeat. The table retains the full sweep measurements.

## Partial decoding of stored objects

13 December 2026. Run `python3 benchmarks/sdbql_38.py --projection BEFORE AFTER`.
The baseline is `f600ebac`. Both binaries use the optimized CI profile.
Each case reads 100 documents with a nested object of 32, 256 or 1,024
numeric fields. RETURN reads in ascending primary key order and checks
every value against the fixture. COUNT uses a non-null filter and a
streaming count. The dynamic lookup reads the key from a different
field in each document, so its input object must remain available.

Times are server milliseconds per query with caching disabled. Each
binary runs four times in alternating order. Each figure is the median
of four medians, with one warm-up followed by nine samples per run.

| Case on 1,024 fields | Before (ms) | After (ms) | Speedup |
|---|---:|---:|---:|
| `RETURN w.o.k0` | 19.111 | 0.741 | 25.80× |
| `COUNT w.o.k0` | 0.863 | 0.834 | 1.03× |
| `RETURN GET(w.o,'k0')` | 19.409 | 0.770 | 25.20× |
| `COUNT GET(w.o,'k0')` | 13.254 | 0.749 | 17.69× |
| `RETURN GET(w,'o.k0')` | 19.067 | 0.760 | 25.08× |
| `COUNT GET(w,'o.k0')` | 12.966 | 0.732 | 17.72× |
| `RETURN HAS(w.o,'k0')` | 19.428 | 0.755 | 25.74× |
| `COUNT HAS(w.o,'k0')` | 13.077 | 0.753 | 17.38× |
| `RETURN KEEP(w.o,'k0')` | 18.995 | 0.767 | 24.78× |
| `COUNT KEEP(w.o,'k0')` | 13.207 | 0.747 | 17.67× |
| `RETURN GET(w.o,w.key)` | 18.909 | 16.662 | 1.14× |
| `COUNT GET(w.o,w.key)` | 13.478 | 13.673 | 0.99× |

## Selecting a member with a sibling key

14 December 2026. Run `python3 benchmarks/sdbql_38.py --projection BEFORE AFTER`.
The baseline is `24f60183`. The expanded fixture covers 60 cases. Each
document contains a constant `key` field and a varying `selector` field.
Every tenth selector refers to an absent member. The Python reference
checks every output row in primary key order. The count queries check for
non-null results, so both a false HAS and an empty KEEP still count.

Both local CI-profile binaries ran four times each in alternating order
with query caching disabled. Times are median server milliseconds for 100
documents. Each run takes the median of nine samples after a warm-up.
The computed CONCAT selector deliberately exercises full decoding.

| Case on 1,024 fields | Before (ms) | After (ms) | Speedup |
|---|---:|---:|---:|
| `RETURN GET(w.o,w.selector,-1)` | 15.499 | 1.170 | 13.25× |
| `COUNT GET(w.o,w.selector,-1)` | 13.642 | 1.463 | 9.32× |
| `RETURN HAS(w.o,w.selector)` | 15.326 | 1.143 | 13.40× |
| `COUNT HAS(w.o,w.selector)` | 13.445 | 1.112 | 12.10× |
| `RETURN KEEP(w.o,w.selector)` | 15.574 | 1.144 | 13.62× |
| `COUNT KEEP(w.o,w.selector)` | 14.101 | 1.135 | 12.42× |
| `RETURN GET(w.o,CONCAT(w.selector,''),-1)` | 15.923 | 15.680 | 1.02× |
| `COUNT GET(w.o,CONCAT(w.selector,''),-1)` | 14.317 | 13.949 | 1.03× |

Two fixed-key GET counts were slower on the 1,024-field fixture. The
full sweep measured 0.760 → 0.961 ms and 0.776 → 0.870 ms. An isolated
repeat with 39 timed requests per run measured 0.747 → 0.802 ms and
0.756 → 0.788 ms. The slowdown was smaller but still present. Fixed-key
GET returns were within 1% in that repeat.

## Projecting a key built by CONCAT

14 December 2026. Run `python3 benchmarks/sdbql_38.py --projection BEFORE AFTER`.
The baseline is `fa5bfb70`. Each binary runs four times in alternating order
on a temporary local database with the result cache off. Times are median
server milliseconds for 100 documents, using nine timed samples per run
after warm-up. These are CI-profile builds.

All 78 cases cover objects with 32, 256 or 1,024 members. The new string
suffix varies per document and produces a missing key every tenth row.
The benchmark compares sorted rows with a Python reference and checks
non-null counts. Static keys and direct sibling selectors serve as controls.

| Case on 1,024 fields | Before (ms) | After (ms) | Speedup |
|---|---:|---:|---:|
| `RETURN GET(w.o,'k0')` | 0.786 | 0.637 | 1.23× |
| `COUNT GET(w.o,'k0')` | 0.780 | 0.601 | 1.30× |
| `RETURN GET(w,'o.k0')` | 0.767 | 0.609 | 1.26× |
| `COUNT GET(w,'o.k0')` | 0.780 | 0.605 | 1.29× |
| `RETURN GET(w.o,w.key)` | 0.998 | 0.832 | 1.20× |
| `COUNT GET(w.o,w.key)` | 1.135 | 0.821 | 1.38× |
| `RETURN GET(w.o,w.selector,-1)` | 1.162 | 0.949 | 1.22× |
| `COUNT GET(w.o,w.selector,-1)` | 1.137 | 1.041 | 1.09× |
| `RETURN GET(w.o,CONCAT('k',w.suffix),-1)` | 15.321 | 0.963 | 15.91× |
| `COUNT GET(w.o,CONCAT('k',w.suffix),-1)` | 13.716 | 0.938 | 14.63× |
| `RETURN HAS(w.o,CONCAT('k',w.suffix))` | 15.434 | 0.937 | 16.47× |
| `COUNT HAS(w.o,CONCAT('k',w.suffix))` | 13.736 | 0.942 | 14.58× |
| `RETURN KEEP(w.o,CONCAT('k',w.suffix))` | 15.621 | 0.961 | 16.25× |
| `COUNT KEEP(w.o,CONCAT('k',w.suffix))` | 13.613 | 0.934 | 14.58× |
| `RETURN GET(w.o,CONCAT(w.selector,''),-1)` | 15.453 | 0.953 | 16.22× |
| `COUNT GET(w.o,CONCAT(w.selector,''),-1)` | 13.699 | 0.939 | 14.60× |

A separate run of the previous 1,024-field fixture with 39 timed samples
per run confirmed the two fixed-key GET count improvements. The sibling
object lookup went from 0.781 to 0.620 ms and the dotted path from 0.782
to 0.625 ms. The direct field count varied from 0.843 to 0.882 ms in
that run, compared with 0.852 to 0.846 ms in the full sweep.

72 of 78 medians improved in the full sweep. Five slower cases were on
32 fields (at most 0.007 ms extra). Returning HAS with a literal key on
256 fields took 0.265 ms instead of 0.238 ms.

Repeating all 54 non-CONCAT controls with 39 timed requests per run on
the expanded fixture left two of those six cases slower. On 32 fields,
the literal HAS count went from 0.0899 to 0.0904 ms and returning KEEP
with a sibling selector from 0.1146 to 0.1175 ms. On 256 fields the
literal HAS return went from 0.237 to 0.203 ms in this repeat.

## Reading several dynamic members in one scan

14 December 2026. Run `python3 benchmarks/sdbql_38.py --projection BEFORE AFTER`.
Baseline `cbbfb575`. Each binary ran four times in alternating order
on local temporary databases with the result cache off. The table shows
median server milliseconds per 100 documents, with one warm-up and nine
timed requests per run. Both binaries use the CI profile.

The 108 cases include 30 new checks on objects with 32, 256 and 1,024
numeric members. Each row selects k0 and a second key that varies by row
and is missing every tenth row. Python checks the sorted results and the
non-null counts. The previous 78 cases provide single-key controls.

| Case on 1,024 fields | Before (ms) | After (ms) | Speedup |
|---|---:|---:|---:|
| `RETURN KEEP(w.o,w.key,w.selector)` | 15.286 | 0.852 | 17.94× |
| `COUNT KEEP(w.o,w.key,w.selector)` | 14.108 | 0.834 | 16.91× |
| `RETURN KEEP(w.o,[w.key,w.selector])` | 15.318 | 0.856 | 17.90× |
| `COUNT KEEP(w.o,[w.key,w.selector])` | 14.078 | 0.847 | 16.63× |
| `RETURN [GET(w.o,w.key),GET(w.o,w.selector,-1)]` | 15.347 | 0.837 | 18.34× |
| `COUNT [GET(w.o,w.key),GET(w.o,w.selector,-1)]` | 14.704 | 0.818 | 17.97× |
| `RETURN [HAS(w.o,w.selector),GET(w.o,w.key)]` | 15.468 | 0.816 | 18.95× |
| `COUNT [HAS(w.o,w.selector),GET(w.o,w.key)]` | 14.131 | 0.829 | 17.04× |
| `RETURN KEEP(w.o,w.key,CONCAT('k',w.suffix))` | 15.119 | 0.872 | 17.34× |
| `COUNT KEEP(w.o,w.key,CONCAT('k',w.suffix))` | 14.140 | 0.862 | 16.41× |

All 30 two-key cases improved. Speedups ranged from 1.98× to 18.95×
with a median of 10.11×. The decoder retains borrowed slices for requested
fields so a selector can occur after its object without a second map walk.

We also reran the original 78 controls with 39 timed requests per run.
Their median speedup was 1.01×. For the 16 single dynamic key cases on
1,024 fields, every case improved in both sweeps and the longer repeat
had a median speedup of 1.21×. Results for other controls varied. Sixteen
controls were slower in both sweeps, including twelve fixed-key cases.
For example, the 1,024-field fixed KEEP count took about 5% longer in
the first sweep and 9% longer in the repeat. These local measurements
cover numeric objects and do not predict end-to-end application latency.

## Fixed nested paths in a single pass

14 December 2026. Run `python3 benchmarks/sdbql_38.py --projection BEFORE AFTER`.
Baseline `69114d8e`. Both CI-profile binaries ran four times in alternating
order on temporary local databases with the result cache off. Times are
median server milliseconds per 100 documents with nine timed requests per
run after warm-up. Sorted results are checked against Python and non-null
counts are checked separately.

The 126 cases include 18 more fixed-path checks for a high-numbered key,
a missing key with a default and a pair of literal keys. The objects contain
32, 256 or 1,024 numeric members. Fixed paths are prepared once per scan.
The decoder consumes selected nested maps directly and still visits every
key to preserve last-value semantics for duplicate keys.

| Case on 1,024 fields | Before (ms) | After (ms) | Speedup |
|---|---:|---:|---:|
| `RETURN w.o.k0` | 0.720 | 0.368 | 1.96× |
| `COUNT w.o.k0` | 0.964 | 0.964 | 1.00× |
| `RETURN GET(w.o,'k0')` | 0.719 | 0.387 | 1.86× |
| `COUNT GET(w.o,'k0')` | 0.666 | 0.353 | 1.89× |
| `RETURN GET(w.o,'k1023')` | 0.685 | 0.361 | 1.90× |
| `COUNT GET(w.o,'k1023')` | 0.666 | 0.355 | 1.88× |
| `RETURN GET(w.o,'absent',-1)` | 0.662 | 0.357 | 1.85× |
| `COUNT GET(w.o,'absent',-1)` | 0.636 | 0.344 | 1.85× |
| `RETURN KEEP(w.o,'k0','k1')` | 0.707 | 0.444 | 1.59× |
| `COUNT KEEP(w.o,'k0','k1')` | 0.707 | 0.418 | 1.69× |
| `RETURN GET(w,'o.k0')` | 0.675 | 0.370 | 1.82× |
| `COUNT GET(w,'o.k0')` | 0.631 | 0.347 | 1.82× |
| `RETURN HAS(w.o,'k0')` | 0.667 | 0.374 | 1.78× |
| `COUNT HAS(w.o,'k0')` | 0.651 | 0.339 | 1.92× |
| `RETURN KEEP(w.o,'k0')` | 0.675 | 0.365 | 1.85× |
| `COUNT KEEP(w.o,'k0')` | 0.680 | 0.356 | 1.91× |

The 48 fixed-path cases had a median speedup of 1.40× and 47 had lower
median times. The 1,024-field direct count stayed essentially unchanged.
The 78 dynamic cases had a median speedup of 1.07×. Overall, 112 of 126
medians improved. These numbers describe local numeric-object scans.

A repeat of the 78 single-key controls with 39 timed requests per run
gave a median speedup of 1.42× for the 30 fixed controls and 1.04× for
the 48 dynamic ones. Of the 16 cases that had slowed in both sweeps of
the preceding change, 15 improved in this sweep and 11 in the longer
repeat against the same baseline. All five slower repeats were on
32-member objects.

A separate 39-sample comparison against `cbbfb575`, before the multi-key
change, put 15 of those 16 cases ahead of their original times. Only
`RETURN GET(w.o,w.selector,-1)` on 32 fields remained slightly slower
(0.1165 to 0.1172 ms). All twelve fixed-key cases improved.
