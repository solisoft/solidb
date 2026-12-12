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
