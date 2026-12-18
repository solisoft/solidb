# Dashboard queries

Basic pagination is available since SoliDB 3.9.0. Use 3.10.0 or later for all examples in this guide. The examples use local document collections.

## Read the page and its total together

```sdbql
FOR p IN products
  FILTER p.active
  SORT p.price DESC, p._key ASC
  PAGINATE @page, @size
  RETURN { name: p.name, price: p.price }
```

The query returns one row with `items`, `page`, `pages`, `total` and `has_more`. Page numbers start at one. Empty results still carry the count. The [pagination reference](../doc/data/sdbql/language/limit.md#paginate) covers the syntax. Rust code constructing a `LimitClause` directly must set `paginate: false` for ordinary limits. Existing serialized clauses default to false.

On a simple local scan, an unsorted page keeps only the requested rows. For direct field sorts the scan periodically selects the best prefix ending at the page boundary. Space grows with the offset and page size. A complete ascending single-field index can count entries and fetch just the page under one snapshot. The same applies to a complete index on `[customer_id, price]` for `FILTER p.customer_id == @customer SORT p.price PAGINATE @page, @size`. Counting still walks the matching index entries. Other selective index lookups can materialize all candidate documents. Windows, joins, grouping and complex expressions can require the general pipeline and its intermediate row budget. An exact total can cost more than a plain LIMIT. Separate page requests do not share a snapshot.

## Compute several distributions in a single scan

```sdbql
FOR p IN projects
  COLLECT AGGREGATE tags = FACET(p.labels),
                    hours = SPREAD_SUM(p.start, p.end, p.hours, "month")
  RETURN { tags, hours }
```

[FACET](../doc/data/sdbql/functions/facet.toml) counts a label once per input row and converts labels to object keys. Choose SUM_BY_KEY when typed keys matter. [SPREAD_SUM](../doc/data/sdbql/functions/spread_sum.toml) divides an amount over inclusive calendar days and adds the portion overlapping each period. Its cost scales with overlapping periods. Floating point fractions can introduce rounding error. Both aggregates keep state per group and distinct output key. They require no new storage or write-time maintenance.

## Reuse a filtered scan

```sdbql
LET revenue = (FOR i IN items FILTER i.sku >= @first
               COLLECT AGGREGATE n = SUM(i.amount) RETURN n)
LET sales = (FOR i IN items FILTER i.sku >= @first
             COLLECT AGGREGATE n = COUNT() RETURN n)
RETURN [revenue, sales]
```

Adjacent pre-loop LET subqueries with the same collection, loop variable and simple filters can share a streaming fold. Each must return its single global aggregate directly. Supported aggregates are SUM, COUNT, COUNT_IF, MIN, MAX and AVG. The rewrite excludes outer variable references, function calls in input expressions, row policies, transactions, sharded and columnar sources, and filtered collections with secondary indexes. The extension below also handles different final filters. Shared aggregates see the same input rows. The optimization does not establish a transaction across independent reads. Use [query counters](query-counters.md) to verify actual document visits.

## Read dependencies and fields

```sdbql
RETURN COLLECTION_REVISIONS(["products", "orders"])
```

[COLLECTION_REVISIONS](../doc/data/sdbql/functions/collection_revisions.toml) reads each distinct name once without scanning documents. The result cache is bypassed. Reads are local and sequential, with no atomic multi-collection snapshot. Compare tokens on the same node before and after the calculation, then again before serving cached data. A replica can lag. Check authorization separately on every read. A changed token requires discarding the result. A write can occur after validation.

```sdbql
RETURN DOCUMENT_FIELD("products", @keys, "listing.price")
```

[DOCUMENT_FIELD](../doc/data/sdbql/functions/document_field.toml) projects the top-level field in batches of up to 512 keys. Missing or hidden values occupy their original positions as null. Row policies and transactions require full document reads. Multiple batches have no shared snapshot by default.

## Measurements

Run `cargo test --locked --profile ci -p solidb-sdbql --test dashboard timings -- --ignored --nocapture`. The fixture has 401,024 small documents on SoliStore. Direct executor, Ryzen 7 255, three scan threads configured, one warm-up and eleven measured executions per query, no result cache or query counters. Nearest-rank p95 is the slowest sample here. Changing the second loop variable forces independent scans.

| Query | Median ms | p95 ms |
| --- | ---: | ---: |
| Filtered SUM and COUNT, independent | 43.25 | 46.01 |
| Same result, shared scan | 22.01 | 22.75 |
| FACET over two string labels | 20.86 | 22.52 |
| First 20 keys with total, two sort fields, no index | 262.16 | 271.53 |

A separate HTTP check with metrics enabled confirmed 400,000 document visits for the two shared aggregates on 400,000 rows and zero for the revision check. The indexed pagination test reads four documents for the final four items out of 1,024. The suite also checks a sorted page against a 30-row intermediate limit, ties, date boundaries, invalid inputs, access policies and staged writes. These are row limits, not measurements of peak resident memory.

For a regression check, two local servers used the 400,000-row fixture from `benchmarks/query_counters.py`, metrics off and `cache=false`. The baseline was a pre-release build reporting 3.8.4 with local counter support. Each pair alternated request order over two warm-ups and 21 samples. Times include HTTP on loopback.

| Existing query | Baseline median / p95 ms | Candidate median / p95 ms |
| --- | ---: | ---: |
| SUM(amount) | 9.56 / 9.89 | 9.54 / 10.29 |
| SUM and COUNT filtered by bucket >= 12 | 10.67 / 13.21 | 10.61 / 12.45 |
| SUM grouped by bucket | 11.08 / 12.47 | 11.34 / 12.73 |

This sample cannot establish a production latency bound. The grouped median rose by 0.26 ms. No write path changed. Replicated workloads and application end-to-end times were not measured.

## Query optimizations in 3.10.0

Two adjacent global aggregates can also share the scan when they have
identical leading filters and differ only in one final FILTER clause.
This extension covers COUNT(), COUNT(field), AVG(field) and SUM(field).
It uses conditional aggregation and keeps the original filters separate
when they have no shared prefix. It does not split a single AND expression.

```sdbql
LET a = (FOR i IN items FILTER i.bucket >= 4 FILTER i.bucket == 7
         COLLECT AGGREGATE n = SUM(i.amount) RETURN n)
LET b = (FOR i IN items FILTER i.bucket >= 4 FILTER i.bucket == 8
         COLLECT AGGREGATE n = COUNT() RETURN n)
RETURN [a, b]
```

A ternary with a constant or bound selector can reduce to a field read
before the scan. A sorted array subquery over a bound array or LET can
sort positions and defer copying the selected fields. For a direct
SLICE, TAKE, DROP or SKIP with simple bounds and no outer bindings, it
can partition the positions and sort just the requested range. This
requires a single loop, simple sort fields and a direct return. Stable
ties use the input order. The position vector still grows with input size.

Run `cargo test --locked --profile ci -p solidb-sdbql --test reuse -- --ignored --nocapture`.
Direct executor on 42,260 synthetic rows, three scan threads configured,
one warm-up, 21 runs with no result cache. Times are median / p95 in ms
on a Ryzen 7 255. Separate runs can vary with machine load.

| Query | Before | After |
| --- | ---: | ---: |
| Slice 20 rows of a two-key sort | 50.93 / 57.45 | 34.70 / 39.84 |
| Two aggregates with different final filters | 3.94 / 4.21 | 2.38 / 2.65 |
| SUM with a bound field choice | 15.02 / 15.11 | 2.04 / 2.62 |
| DOCUMENT with 4,000 keys, unchanged control | 4.55 / 5.05 | 6.18 / 6.51 |

The DOCUMENT control varied substantially. An experimental multi-get
also failed to show an improvement and was discarded. These timings do
not establish a production latency bound.

## Combining counts and page results

Use the main FILTER for access restrictions. A FILTER following FACETS
limits the total and the displayed rows while keeping the counts for
other tabs. A simple page scan retains the requested prefix for sorting
and one counter per distinct facet label. Adding facets can require
reading documents that an ordered index alone would have skipped.

```sdbql
FOR o IN orders
  FILTER o.store IN @allowed
  SORT o.created DESC
  PAGINATE @page, @size FACETS {states:o.state, channels:o.channel}
  FILTER o.state == @selected
  RETURN o._key
```

For typed keys and several metrics, use independent grouping expressions.
Each group holds its own accumulators. The two distributions below share
input rows. They do not form a cross product.

```sdbql
FOR o IN orders
  FILTER o.store IN @allowed
  COLLECT AGGREGATE
    stores = AGGREGATE_BY(o.store, {orders:COUNT(), revenue:SUM(o.amount)}),
    channels = AGGREGATE_BY(o.channel, {orders:COUNT(), paid:COUNT_IF(o.paid)})
  RETURN {stores, channels}
```

Read related records with
`DOCUMENT_FIELDS("customers", @keys, ["name", "address.city"])`.
The same visibility and batching rules apply as for DOCUMENT_FIELD.
All of these operations are read-time computations. They add no persistent
index or write-time maintenance. Prefix a read with EXPLAIN ANALYZE to
see measured steps. Combined operators share a duration. Binding size
estimates exclude document contents and aggregate state.

### Local measurements for the new queries

Same 401,024-document fixture, processor and direct executor command as
above, with one warm-up and eleven uncached samples per query. The two
groupings compute COUNT and SUM independently by tag and by SKU. The
page requests return 20 keys with the same two-field sort and no index.

| Query | Median ms | p95 ms |
| --- | ---: | ---: |
| Page with total | 265.05 | 267.80 |
| Page with total and a tag facet | 341.09 | 345.93 |
| Two AGGREGATE_BY expressions | 383.04 | 391.49 |

The extra facet took 76 ms at the median on this fixture. A shared
scan saves document visits but still evaluates each grouping and updates
its state per row. These figures exclude network traffic, user-specific
visibility rules and projection refresh. They do not compare storage engines.

### Typed group metrics

With the same benchmark command and fixture the two AGGREGATE_BY calls
above went from 383.04 / 391.49 ms to 34.68 / 41.43 ms (median / p95).
Eligible full scans reuse decoded field slots across metrics, borrowing
keys until first insertion. Global aggregates can merge partitions in scan
order. Ambiguous numeric keys force serial evaluation. Expressions outside
the typed reader, such as arbitrary function calls, use the general fold.
These separate local runs measure the synthetic query only.

### Direct pagination over projected documents

The same page benchmark with direct field comparisons took 129.00 / 131.76 ms
without facets and 187.30 / 193.88 ms with one tag facet (median / p95).
The earlier results were 265.05 / 267.80 and 341.09 / 345.93 ms respectively.
This optimization applies to simple local scans without filters, row
policies or computed sort and facet fields. The general path still applies
the access checks before counting. A separate index plan may avoid the
full scan when no facet is requested.
