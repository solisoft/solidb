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
