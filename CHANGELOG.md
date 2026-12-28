# Changelog

## [3.11.3](https://github.com/solisoft/solidb/compare/v3.11.2...v3.11.3) (2026-12-27)

Fixes document counts and vector indexes left behind by a clean stop, and transactions refused to applications on older versions of Soli.

### Fixed

- Document counts and vector indexes are right after a clean restart. Since 3.11.1, a stop saved neither the counts nor the last changes to vector indexes, and the next start trusted what was on disk: a collection showed the count of an earlier run, and a vector search could miss the last documents written. No document was lost. The first start after an update to this version counts every collection and rebuilds the vector indexes once, as after a crash.
- `transaction` works again for applications on Soli 3.5.0 and earlier. Since 3.8.0 the server refused their `begin` request with `422`, because it repeats the database's name in the body. The name is accepted when it is the one of the URL.

## [3.11.2](https://github.com/solisoft/solidb/compare/v3.11.1...v3.11.2) (2026-12-26)

Bounds the memory of the query cache and of idle servers with many databases, and fixes writes left on one node after a kill and complete dumps reported as failed.

### Changed

- The Rust client uses `rusqlite` 0.44, which bundles SQLite 3.55.0. An application that depends on both `solidb-client` and `rusqlite` moves to 0.44 as well.

### Fixed

- A server killed (`kill -9`, out of memory) between storing a write and logging it for replication sends that write to the other nodes when it starts again. The documents stayed on that node alone. With inserts of 3,000 documents, 2 of 24 kills left a whole insert on one node; none does now.
- A bulk `UPDATE` in SDBQL fires the collection's triggers for each document when the collection has no secondary index. It fired none.
- The query result cache is bounded in memory: 128 MB, or `SOLIDB_QUERY_CACHE_MB` (`0` turns it off), and a result over an eighth of that is not cached. Expired results are freed within 30 seconds. The cache counted results, not bytes, and kept expired ones until a write to their collection: 60 queries returning 1,000 documents with embeddings held 1.7 GB on an idle server. `/metrics` has `solidb_query_cache_bytes`.
- `solidb-dump` succeeds when a collection grows during the dump, and says how many more documents or rows it wrote. It exited with status 1, and a backup script that checks the status threw away a complete dump: the dump's own slow reads add to `_slow_queries`. Fewer documents than counted still fails the dump.
- An idle server with many databases no longer reads large blocks for nothing. Vector indexes are saved in pieces of 256 KB instead of 16 MB. A search that found nothing in one collection could read a piece of another collection's index: with 165 databases, the check for due jobs read 1.2 GB in 20 seconds, and memory rose and fell by 160 MB or more every 5 seconds. An index saved by an earlier version is read as before, and saved again in small pieces once it is loaded.
- Listing the collections of a database stops at its last one. It read the list to the end for each database in turn: with 165 databases, the shard maintenance used a CPU core for 1.2 seconds out of every 6 on a server without shards.

## [3.11.1](https://github.com/solisoft/solidb/compare/v3.11.0...v3.11.1) (2026-12-24)

Fixes wrong results from queries run while an index is created, rebuilt or dropped, and writes cut when a server stops.

### Fixed

- A query run while an index is created or rebuilt returns every document that matches. It could use the unfinished index and return part of them, without an error. A new index now serves queries once it is complete, and a rebuild repairs indexes in place while they stay in use.
- A query run while an index is dropped returns every document that matches. The entries went in batches with the index still in use: a sorted read of 15,000 rows returned 10,050. A drop now waits for the queries reading the index, up to 35 seconds, then removes it in one write.
- A fulltext search on an index still being created answers `503` and names the index. It returned part of the matches.
- A vector index holds what was written while it was being created. Those inserts, updates and deletes were lost: with steady writes, an index over 20,000 documents missed 430 and kept 446 deleted ones. A search answers `503` until the index is ready, and a rebuild no longer empties vector indexes first. To repair an index created under writes, run `PUT /_api/database/:db/index/:collection/rebuild`.
- When a request to the embedding provider fails while a vector index is created, the texts that follow keep their own vectors. They were given those of other documents.
- Stopping a server lets the requests under way end, for up to 10 seconds. They were cut: in a cluster, a write stored and not yet replicated stayed on that node alone. No client had been told that it was stored.
- The cleanup of shards a node no longer holds covers shards 10 and up, which stayed on disk. It no longer removes a collection whose name only looks like a shard, such as `orders_s7` beside `orders` with 3 shards.
- Playground snapshots carry geo and TTL indexes and every index option, and importing one names the indexes that could not be created.

## [3.11.0](https://github.com/solisoft/solidb/compare/v3.10.0...v3.11.0) (2026-12-24)

Adds 22 web-development SDBQL functions in `solidb-sdbql` covering HTML escaping, Base64URL/JWT/constant-time comparison, email and URL normalization, validation, Markdown stripping, reading time, initials, privacy masking, and pluralization.

### Security and authentication

- Escape and unescape HTML entities with [ESCAPE_HTML](https://solidb.solisoft.net/docs/sdbql/functions/escape_html) and [UNESCAPE_HTML](https://solidb.solisoft.net/docs/sdbql/functions/unescape_html).
- Encode and decode RFC 4648 unpadded URL-safe Base64 with [BASE64URL_ENCODE](https://solidb.solisoft.net/docs/sdbql/functions/base64url_encode) and [BASE64URL_DECODE](https://solidb.solisoft.net/docs/sdbql/functions/base64url_decode) (for JWTs, PKCE, OAuth, and pagination cursors).
- Reject unsafe URL schemes (`javascript:`, `vbscript:`, `data:`, `file:`) with [IS_SAFE_URL](https://solidb.solisoft.net/docs/sdbql/functions/is_safe_url).
- Inspect JWT headers and payloads without signature verification using [JWT_DECODE](https://solidb.solisoft.net/docs/sdbql/functions/jwt_decode).
- Compare webhook signatures and tokens without early exit using [CONSTANT_TIME_EQ](https://solidb.solisoft.net/docs/sdbql/functions/constant_time_eq).

### Emails, URLs and domains

- Canonicalize email addresses for duplicate detection with [NORMALIZE_EMAIL](https://solidb.solisoft.net/docs/sdbql/functions/normalize_email) (handles `googlemail.com`, Gmail dots, and `+tag` suffixes on major providers).
- Strip tracking parameters (`utm_*`, `fbclid`, `gclid`, etc.), remove fragments, sort query parameters, and drop trailing slashes with [NORMALIZE_URL](https://solidb.solisoft.net/docs/sdbql/functions/normalize_url).
- Extract the registerable domain (eTLD+1) with [REGISTERABLE_DOMAIN](https://solidb.solisoft.net/docs/sdbql/functions/registerable_domain), and resolve relative URLs against a base with [URL_JOIN](https://solidb.solisoft.net/docs/sdbql/functions/url_join).

### Validation and lenient JSON parsing

- Check and safely parse JSON text without aborting a query with [IS_JSON](https://solidb.solisoft.net/docs/sdbql/functions/is_json) and [TRY_PARSE_JSON](https://solidb.solisoft.net/docs/sdbql/functions/try_parse_json).
- Validate domain names, lowercase URL slugs, and CSS hex colors with [IS_DOMAIN](https://solidb.solisoft.net/docs/sdbql/functions/is_domain), [IS_SLUG](https://solidb.solisoft.net/docs/sdbql/functions/is_slug), and [IS_HEX_COLOR](https://solidb.solisoft.net/docs/sdbql/functions/is_hex_color).

### UI, CMS and privacy

- Flatten Markdown to plain text with [STRIP_MARKDOWN](https://solidb.solisoft.net/docs/sdbql/functions/strip_markdown) and estimate reading time in minutes with [READING_TIME](https://solidb.solisoft.net/docs/sdbql/functions/reading_time).
- Generate avatar initials with [INITIALS](https://solidb.solisoft.net/docs/sdbql/functions/initials) and pick singular/plural forms with [PLURALIZE](https://solidb.solisoft.net/docs/sdbql/functions/pluralize).
- Apply privacy-friendly masks with [MASK_EMAIL](https://solidb.solisoft.net/docs/sdbql/functions/mask_email) and [MASK_PHONE](https://solidb.solisoft.net/docs/sdbql/functions/mask_phone).

### Fixed

- A replica no longer keeps the fields a document lost on its origin. A replicated document was merged into the copy already there, so after a replace that dropped a field the nodes differed for good, under the same `_rev`. Copies that already differ are corrected by the next write to the document.
- A commit of a writer node that was paused between its lease check and its log is set aside with the others of its term. It was logged without a term, and the other nodes applied it in part: a transaction's inserts without its updates.
- A transaction the writer node stored just before it was killed no longer stays on that node alone. It was missing from the replication log, so the other nodes never had it and nothing undid it. The next start logs it. No client had been told that it was committed.
- A former writer finds the commits it has to give up after a restart too. It looked for them among the oldest entries of its log.
- A node that was the writer gives up its set-aside version of a document even when that version is the newer one, and a commit is acknowledged only while the lease it was made under still holds.
- A writer node that steps down because its commits reach no majority stays down. The answer to a renewal already on its way elected it again, and a cluster could go 30 seconds without a commit.
- `COLLECTION_COUNT` stays exact when a server is stopped while it applies writes, when a collection is recounted during writes, and when it is truncated beside a transaction's commit.
- An index whose creation or rebuild was cut by a crash is finished at the next start. It looked ready but held only part of the documents, so a query that used it returned incomplete results. If a server was ever killed during an index build, rebuild that collection's indexes once.
- The document count is right when several requests open a new collection at the same moment. Each could get a handle with a count of its own, and the documents written through the others were stored but never counted. On a sharded collection this showed after a node joined or left.
- SQL: a function name SDBQL cannot read, such as `F$0()` or a quoted keyword, is refused with an error that names it.
- SQL: a subquery without `FROM`, such as `SELECT (SELECT 1) FROM t`, runs. It was translated to text that SDBQL refused.
- A query with subqueries nested in `JOIN` conditions parses in time proportional to its size. Each level doubled the work: a 2.6 KB query took 13 seconds.

### Try it in the browser

- The [playground](https://solidb.solisoft.net/playground) runs SoliDB compiled to WebAssembly in your browser: SDBQL, SQL, documents, graphs and indexes, on your own JSON or CSV files. Nothing is sent to a server, and the data is kept in the browser.

## [3.10.0](https://github.com/solisoft/solidb/compare/v3.9.1...v3.10.0) (2026-12-18)

SoliDB 3.10.0 adds 33 SDBQL functions. Count facets before pagination, refresh summaries from changed keys and inspect the cost of each query step.

### Prepare and compare data

- Read a spreadsheet export with [PARSE_CSV](https://solidb.solisoft.net/docs/sdbql/functions/parse_csv), convert quantities with [TRY_CAST](https://solidb.solisoft.net/docs/sdbql/functions/try_cast) using `TRY_CAST(row[1],"int",0)`, then export cleaned rows with [TO_CSV](https://solidb.solisoft.net/docs/sdbql/functions/to_csv).
- Select nested values with [JSON_PATH](https://solidb.solisoft.net/docs/sdbql/functions/json_path) using `JSON_PATH(order,"$.items[*].sku")`. Remove empty properties with [OBJECT_COMPACT](https://solidb.solisoft.net/docs/sdbql/functions/object_compact) and generate patch operations with [JSON_DIFF](https://solidb.solisoft.net/docs/sdbql/functions/json_diff).
- Compare two inventories by SKU with [ARRAY_CHANGES_BY](https://solidb.solisoft.net/docs/sdbql/functions/array_changes_by). Pair quantities and prices with [ZIP_WITH](https://solidb.solisoft.net/docs/sdbql/functions/zip_with) using `ZIP_WITH(qty,price,(q,p) -> q*p)`.
- Reorder tasks with [ARRAY_MOVE](https://solidb.solisoft.net/docs/sdbql/functions/array_move), insert a task with [ARRAY_INSERT_AT](https://solidb.solisoft.net/docs/sdbql/functions/array_insert_at) and sort labels such as file2 and file10 with [NATURAL_SORT](https://solidb.solisoft.net/docs/sdbql/functions/natural_sort).

### Format names, messages and links

- Prepare international search keys with [NORMALIZE_UNICODE](https://solidb.solisoft.net/docs/sdbql/functions/normalize_unicode) and [CASEFOLD](https://solidb.solisoft.net/docs/sdbql/functions/casefold). For example, `CASEFOLD("Straße")` gives `"strasse"`.
- Extract named ticket fields with [REGEX_CAPTURE](https://solidb.solisoft.net/docs/sdbql/functions/regex_capture), format a message with [TEMPLATE](https://solidb.solisoft.net/docs/sdbql/functions/template), shorten it with [TRUNCATE_WORDS](https://solidb.solisoft.net/docs/sdbql/functions/truncate_words) and encode query parameters with [BUILD_URL](https://solidb.solisoft.net/docs/sdbql/functions/build_url).

### Analyze series, tables and maps

- Sum units with [PIVOT](https://solidb.solisoft.net/docs/sdbql/functions/pivot) using `PIVOT @rows BY city,sku SUM qty`. Count records with [CROSS_TAB](https://solidb.solisoft.net/docs/sdbql/functions/cross_tab) and turn cells back into rows with [UNPIVOT](https://solidb.solisoft.net/docs/sdbql/functions/unpivot).
- Combine booking periods with [MERGE_INTERVALS](https://solidb.solisoft.net/docs/sdbql/functions/merge_intervals), add missing readings with [GAP_FILL](https://solidb.solisoft.net/docs/sdbql/functions/gap_fill) and calculate trailing totals with [MOVING_SUM](https://solidb.solisoft.net/docs/sdbql/functions/moving_sum). Use [WEIGHTED_PERCENTILE](https://solidb.solisoft.net/docs/sdbql/functions/weighted_percentile) to find a median from frequencies.
- Draw a radius around a store with [GEO_BUFFER](https://solidb.solisoft.net/docs/sdbql/functions/geo_buffer) and measure a path through delivery stops with [GEO_ROUTE_DISTANCE](https://solidb.solisoft.net/docs/sdbql/functions/geo_route_distance). Use [VECTOR_CENTROID](https://solidb.solisoft.net/docs/sdbql/functions/vector_centroid) to average embeddings and optionally normalize the result.

### Write and inspect queries

- Declare [named expressions](https://solidb.solisoft.net/docs/sdbql/lambdas#named-expressions) with `LET double = x -> x*2` and reuse them in `RETURN [double(2),double(3)]`.
- Choose subtotals with [GROUPING SETS](https://solidb.solisoft.net/docs/sdbql/collect#grouping-sets) using `GROUPING SETS ((city),(sku),())`. Read a generated key with [RETURNING](https://solidb.solisoft.net/docs/sdbql/writes#returning-changed-documents) using `RETURNING NEW._key`.
- Use [EXPLAIN ADVISOR](https://solidb.solisoft.net/docs/sdbql/explain#advisor) to check for full scans, unindexed sorts and large offsets without executing a write.

### Build a dashboard

- Use [PAGINATE FACETS](https://solidb.solisoft.net/docs/sdbql/limit#counting-facets-before-pagination) to show a page of open orders alongside counts for every status. Put access checks before `PAGINATE` and the selected tab’s filter after `FACETS`. Simple scans now sort projected fields directly.
- Count available products by tag with [FACET_IF](https://solidb.solisoft.net/docs/sdbql/functions/facet_if) using `FACET_IF(p.tags, p.stock > 0)`. A repeated tag counts once per product.
- Keep undated items at the bottom with [SORT](https://solidb.solisoft.net/docs/sdbql/sort#placement-of-null-and-missing-fields). Write `SORT o.due ASC NULLS LAST`. Each key accepts `NULLS FIRST` or `NULLS LAST`, even with a bound direction.
- Fetch only the fields a page needs with [DOCUMENT_FIELDS](https://solidb.solisoft.net/docs/sdbql/functions/document_fields). `DOCUMENT_FIELDS("customers", @keys, ["name", "address.city"])` preserves key order and returns `null` for missing or hidden customers.

### Calculate totals and rankings

- Use [AGGREGATE_BY](https://solidb.solisoft.net/docs/sdbql/functions/aggregate_by) twice in one `COLLECT AGGREGATE` to count orders and sum revenue independently by store and by channel. Eligible scans reuse decoded fields and merge partitions in order.
- Sum quantities by SKU with [AGGREGATE_EACH](https://solidb.solisoft.net/docs/sdbql/functions/aggregate_each) using `AGGREGATE_EACH(o.lines, t -> t.sku, t -> {units: SUM(t.qty)})`. A separate `COUNT()` still counts orders.
- Rank stores by net sales with [TOP_SUM_BY](https://solidb.solisoft.net/docs/sdbql/functions/top_sum_by). `TOP_SUM_BY(o.store, o.amount, 10)` returns the top ten after adding sales and subtracting refunds recorded as negative amounts. Ties follow first contribution order.
- Allocate hours and cost together with [SPREAD_SUM](https://solidb.solisoft.net/docs/sdbql/functions/spread_sum). Pass `{hours: t.hours, cost: t.cost}` as the amount and use inclusive date bounds to report only part of the interval. The daily rate stays the same. Use `"swap"` to accept reversed dates.

### Refresh data and diagnose queries

- Refresh a local summary with [COLLECTION_CHANGES](https://solidb.solisoft.net/docs/sdbql/functions/collection_changes). Start the server with `solidb --change-history 10000` to enable history, which is off by default. Rebuild the summary when `reset_required` is true.
- Prefix a read with [EXPLAIN ANALYZE](https://solidb.solisoft.net/docs/sdbql/explain#reading-operator-profiles) to see row counts and timings. Look for `SHARED COLLECT` to confirm that aggregates share a scan. Binding size estimates exclude document contents.
- Eligible aggregates can share a scan even with different final filters. The engine can simplify conditional projections and use [SLICE](https://solidb.solisoft.net/docs/sdbql/functions/slice) on a sorted array without copying every row.
- Use [SQL translation](https://solidb.solisoft.net/docs/sql#overview) with `"dry_run": true` to check a statement before execution. Dry runs now reject expressions that exceed the SDBQL nesting limit.

See the [dashboard queries and benchmarks](docs/dashboard-queries.md#combining-counts-and-page-results) and the [incremental refresh guide](docs/collection-changes.md) for examples in this checkout.

### Rust integration notes

For Rust integrations that match the SDBQL syntax tree directly, handle the new `ExplainMode::Advisor` and `Grouping::Sets` variants. `Grouping` now holds a list of masks for explicit sets and no longer implements `Copy`.

## [3.9.1](https://github.com/solisoft/solidb/compare/v3.9.0...v3.9.1) (2026-12-17)

- Use a two-field index on `[store, created]` to page through one store’s orders. With `FILTER o.store == @store SORT o.created ASC PAGINATE 2, 20`, [PAGINATE](https://solidb.solisoft.net/docs/sdbql/limit#paginate) can count matching index entries and fetch only the requested documents.

See the [index requirements and page example](docs/dashboard-queries.md#read-the-page-and-its-total-together).

## [3.9.0](https://github.com/solisoft/solidb/compare/v3.8.4...v3.9.0) (2026-12-17)

- Get the first 20 orders and the total in one request with [PAGINATE](https://solidb.solisoft.net/docs/sdbql/limit#paginate). Try `FOR o IN orders SORT o._key PAGINATE 1, 20 RETURN o`.
- Count orders per tag with [FACET](https://solidb.solisoft.net/docs/sdbql/functions/facet) or spread a budget across months with [SPREAD_SUM](https://solidb.solisoft.net/docs/sdbql/functions/spread_sum). Eligible adjacent aggregate subqueries can share a scan.
- Use [DOCUMENT_FIELD](https://solidb.solisoft.net/docs/sdbql/functions/document_field) to fetch one field for several keys. `DOCUMENT_FIELD("customers", @keys, "address.city")` keeps duplicate keys and leaves missing results as `null`.
- Check the inputs to a report with `COLLECTION_REVISIONS(["orders", "customers"])`. [COLLECTION_REVISIONS](https://solidb.solisoft.net/docs/sdbql/functions/collection_revisions) reads local tokens sequentially. Compare them on the same node.
- Start the server with `solidb --metrics` and request [per-query counters](https://solidb.solisoft.net/docs/api-queries#query-counters) with `profile: "counters"` over HTTP or the native protocol. The Rust client can also report the exact response frame size on older servers.

See [dashboard examples](docs/dashboard-queries.md) and [counter semantics](docs/query-counters.md).

## [3.8.4](https://github.com/solisoft/solidb/compare/v3.8.3...v3.8.4) (2026-12-16)

- Use [SUM_BY_KEY](https://solidb.solisoft.net/docs/sdbql/functions/sum_by_key) twice in one [COLLECT AGGREGATE](https://solidb.solisoft.net/docs/sdbql/collect#aggregate) to total sales by store and by product independently. The query keeps running totals without retaining the input rows.
- For large numbers of groups, eligible scans can use fewer parallel partitions. To return the ten highest totals, add `SORT total DESC LIMIT 10`. A small [LIMIT](https://solidb.solisoft.net/docs/sdbql/limit) on a sorted sum or count can avoid building rows for the other groups.

See [grouping examples and benchmarks](docs/collect-performance.md).

## [3.8.3](https://github.com/solisoft/solidb/compare/v3.8.2...v3.8.3) (2026-12-16)

- Count distinct customers with `COUNT_DISTINCT_BY(FILTER(@rows, r -> r.active), "customer")`. Simple filters and projections can feed [COUNT_DISTINCT_BY](https://solidb.solisoft.net/docs/sdbql/functions/count_distinct_by), [DISTINCT_BY](https://solidb.solisoft.net/docs/sdbql/functions/distinct_by), [UNIQUE](https://solidb.solisoft.net/docs/sdbql/functions/unique) and [SORTED_UNIQUE](https://solidb.solisoft.net/docs/sdbql/functions/sorted_unique) directly.
- Find a position with [INDEX_OF](https://solidb.solisoft.net/docs/sdbql/functions/index_of) or test membership with [POSITION](https://solidb.solisoft.net/docs/sdbql/functions/position). Both can reuse a bound list, as can [CONTAINS](https://solidb.solisoft.net/docs/sdbql/functions/contains) and [CONTAINS_ARRAY](https://solidb.solisoft.net/docs/sdbql/functions/contains_array). The first matching position is preserved. The planner can rewrite `INDEX_OF(@ids, d.scope) >= 0` as [IN](https://solidb.solisoft.net/docs/sdbql/operators#in).
- Page through matching rows with `SLICE(FILTER(@rows, r -> r.open), 20, 10)`. [SLICE](https://solidb.solisoft.net/docs/sdbql/functions/slice), [NTH](https://solidb.solisoft.net/docs/sdbql/functions/nth), [TAKE](https://solidb.solisoft.net/docs/sdbql/functions/take) and [DROP](https://solidb.solisoft.net/docs/sdbql/functions/drop) copy only the requested rows from bound arrays. Simple filters can stop when the page fills. [LAST](https://solidb.solisoft.net/docs/sdbql/functions/last) and negative indexes can search from the end.
- Pass a [filtered array](https://solidb.solisoft.net/docs/sdbql/functions/filter) or a [MAP](https://solidb.solisoft.net/docs/sdbql/functions/map) projection directly to [SUM](https://solidb.solisoft.net/docs/sdbql/functions/sum), [AVG](https://solidb.solisoft.net/docs/sdbql/functions/avg), [MIN](https://solidb.solisoft.net/docs/sdbql/functions/min), [MAX](https://solidb.solisoft.net/docs/sdbql/functions/max), [PRODUCT](https://solidb.solisoft.net/docs/sdbql/functions/product) or [COUNT_DISTINCT](https://solidb.solisoft.net/docs/sdbql/functions/count_distinct). [FIND](https://solidb.solisoft.net/docs/sdbql/functions/find_first) and [FIND_INDEX](https://solidb.solisoft.net/docs/sdbql/functions/find_index) can stop at the first match without copying later rows.
- Count results with [COUNT](https://solidb.solisoft.net/docs/sdbql/functions/count) or [LENGTH](https://solidb.solisoft.net/docs/sdbql/functions/length) without building intermediate arrays for eligible `FILTER`, `MAP`, [FILTER_MAP](https://solidb.solisoft.net/docs/sdbql/functions/filter_map), [FLAT_MAP](https://solidb.solisoft.net/docs/sdbql/functions/flat_map), [TAKE_WHILE](https://solidb.solisoft.net/docs/sdbql/functions/take_while) and [DROP_WHILE](https://solidb.solisoft.net/docs/sdbql/functions/drop_while) calls. Simple [lambdas](https://solidb.solisoft.net/docs/sdbql/lambdas) can read nested fields in place.
- Group a bound array by status with `COUNT_BY(@rows, r -> r.status)`. [COUNT_BY](https://solidb.solisoft.net/docs/sdbql/functions/count_by), [SUM_BY](https://solidb.solisoft.net/docs/sdbql/functions/sum_by), [KEY_BY](https://solidb.solisoft.net/docs/sdbql/functions/key_by), [DISTINCT_BY](https://solidb.solisoft.net/docs/sdbql/functions/distinct_by) and [MAX_BY](https://solidb.solisoft.net/docs/sdbql/functions/max_by) can read fields directly.
- [COLLECT](https://solidb.solisoft.net/docs/sdbql/collect#aggregate) can count distinct strings without copying repeats. On arrays, [COUNT_DISTINCT](https://solidb.solisoft.net/docs/sdbql/functions/count_distinct) and [UNIQUE](https://solidb.solisoft.net/docs/sdbql/functions/unique) use the same equality rules. `COUNT(SORTED_UNIQUE(@ids))` can skip building and sorting the result.
- Use `d.scopes ANY IN @policy[d.group]` to test a different list per group. The [array comparisons](https://solidb.solisoft.net/docs/sdbql/operators#array-comparison) `ANY IN` and `NONE IN` can reuse large lists on either side. Consecutive string IDs are faster to check in `ALL IN`, [CONTAINS_ALL](https://solidb.solisoft.net/docs/sdbql/functions/contains_all) and empty [MINUS](https://solidb.solisoft.net/docs/sdbql/functions/minus) tests.
- Check that every scope is allowed with `LENGTH(MINUS(d.scopes, @allowed)) == 0`. [LENGTH](https://solidb.solisoft.net/docs/sdbql/functions/length) and [COUNT](https://solidb.solisoft.net/docs/sdbql/functions/count) can measure set operations without building a result array. Empty-set checks can stop at the first qualifying value and eligible scans read stored arrays directly.
- Reuse a large bound list across documents with [MINUS](https://solidb.solisoft.net/docs/sdbql/functions/minus), [DIFFERENCE](https://solidb.solisoft.net/docs/sdbql/functions/minus), [INTERSECTION](https://solidb.solisoft.net/docs/sdbql/functions/intersection), [INTERSECTION_COUNT](https://solidb.solisoft.net/docs/sdbql/functions/intersection_count) and [REMOVE_VALUES](https://solidb.solisoft.net/docs/sdbql/functions/remove_values). Each lookup key is hashed once.
- Indexed [membership checks](https://solidb.solisoft.net/docs/sdbql/operators#in) now keep every candidate when a float compares equal to two different integers at or above 2⁵³. This also applies inside arrays and objects.
- Use [CONTAINS_ANY](https://solidb.solisoft.net/docs/sdbql/functions/contains_any) with a nested bind path such as `@policy.allowed`. Either argument can reuse a lookup index. Eligible scans check array membership directly in stored documents.

See the benchmarks for [distinct values](docs/array-distinct.md), [searches](docs/array-search.md), [selection](docs/array-selection.md), [pipelines](docs/array-pipelines.md), [lambdas](docs/array-lambdas.md), [field aggregates](docs/field-aggregates.md) and [membership](docs/quantified-in.md).

## [3.8.2](https://github.com/solisoft/solidb/compare/v3.8.1...v3.8.2) (2026-12-15)

- Bind a shared list once with `FOR o IN orders FILTER o.tags ANY IN @tags RETURN o._key`. The [array comparisons](https://solidb.solisoft.net/docs/sdbql/operators#array-comparison) `ANY IN`, `ALL IN`, `NONE IN` and `AT LEAST` can reuse a lookup index across documents for a large right-hand bind value, shared `LET` array or flat literal list. This includes `NOT IN` and short left arrays.

## [3.8.1](https://github.com/solisoft/solidb/compare/v3.8.0...v3.8.1) (2026-12-15)

- Read `RETURN COLLECTION_REVISION("orders")` before and after computing a report. Publish only if the tokens match and check again before serving it. [COLLECTION_REVISION](https://solidb.solisoft.net/docs/sdbql/functions/collection_revision) checks read access and bypasses the result cache. Compare opaque tokens on the same node for a shared, unsharded document or edge collection.
- Require every scope with `d.scopes ALL IN @allowed`, any match with `ANY IN`, or no matches with `NONE IN`. These [array comparisons](https://solidb.solisoft.net/docs/sdbql/operators#array-comparison) can index large arrays for repeated lookups while preserving SDBQL equality and early exits.

See [local visibility and invalidation](docs/collection-revision.md) and [membership benchmarks](docs/quantified-in.md).

- Row scans can prepare fixed paths once for [GET](https://solidb.solisoft.net/docs/sdbql/functions/get), [HAS](https://solidb.solisoft.net/docs/sdbql/functions/has) and [KEEP](https://solidb.solisoft.net/docs/sdbql/functions/keep) and read the selected members of nested objects in one pass. This also applies to direct field access, primary-key ordering and streaming counts.

- Row scans can resolve up to eight dynamic keys together for [GET](https://solidb.solisoft.net/docs/sdbql/functions/get), [HAS](https://solidb.solisoft.net/docs/sdbql/functions/has) and [KEEP](https://solidb.solisoft.net/docs/sdbql/functions/keep), including KEEP with separate key arguments or an array of sibling fields.

- Row scans for [GET](https://solidb.solisoft.net/docs/sdbql/functions/get), [HAS](https://solidb.solisoft.net/docs/sdbql/functions/has) and [KEEP](https://solidb.solisoft.net/docs/sdbql/functions/keep) can decode just one member when CONCAT combines a sibling string field with literal strings. Projected scans skip numeric values directly by their encoded width.

- Row scans can use a key stored in the same document for [GET](https://solidb.solisoft.net/docs/sdbql/functions/get), [HAS](https://solidb.solisoft.net/docs/sdbql/functions/has) and [KEEP](https://solidb.solisoft.net/docs/sdbql/functions/keep). Reading one member of a large object skips decoding its siblings, including in primary-key order and streaming counts.

- [SORT](https://solidb.solisoft.net/docs/sdbql/sort) by primary key can decode only the requested fields in either direction, including pages with an offset and a limit.

- Row scans and streaming COLLECT can decode just the requested members for [GET](https://solidb.solisoft.net/docs/sdbql/functions/get) with a literal path, [HAS](https://solidb.solisoft.net/docs/sdbql/functions/has) with a simple literal key and [KEEP](https://solidb.solisoft.net/docs/sdbql/functions/keep) with literal keys. Dynamic keys and reads of the complete object keep the full input.

- [APPROX_COUNT_DISTINCT](https://solidb.solisoft.net/docs/sdbql/functions/approx_count_distinct) computes the same HyperLogLog estimate using a 2 KiB bitmap for small arrays and sparse groups. Stored sketches remain compatible.

- [CONTAINS_ANY](https://solidb.solisoft.net/docs/sdbql/functions/contains_any), [CONTAINS_ALL](https://solidb.solisoft.net/docs/sdbql/functions/contains_all) and [INTERSECTION_COUNT](https://solidb.solisoft.net/docs/sdbql/functions/intersection_count) reuse membership sets for shared array parameters. Set operations can borrow elements, and a two-array intersection count tracks only distinct matches.

- [GET](https://solidb.solisoft.net/docs/sdbql/functions/get), [HAS](https://solidb.solisoft.net/docs/sdbql/functions/has), [KEEP](https://solidb.solisoft.net/docs/sdbql/functions/keep), [UNSET](https://solidb.solisoft.net/docs/sdbql/functions/unset), path updates, deep merges, [VECTOR_DISTANCE](https://solidb.solisoft.net/docs/sdbql/functions/vector_distance) and [VECTOR_SIMILARITY](https://solidb.solisoft.net/docs/sdbql/functions/vector_similarity) can read shared inputs without copying the entire JSON value for each row.

- [DATE_ADD_BUSINESS_DAYS](https://solidb.solisoft.net/docs/sdbql/functions/date_add_business_days) rejects all offsets outside ±100,000, including the minimum signed 64-bit integer. Long shifts skip whole weeks while accounting for holidays and custom weekends.

- [SIMILARITY](https://solidb.solisoft.net/docs/sdbql/functions/similarity) and [NGRAM_MATCH](https://solidb.solisoft.net/docs/sdbql/functions/ngram_match) now count Unicode characters when the normalized text is shorter than one n-gram. Different short strings such as `猫` and `狗` now score zero. Both functions reuse slices of the normalized text.

- [NGRAM_SIMILARITY](https://solidb.solisoft.net/docs/sdbql/functions/ngram_similarity) compares up to 64 positions per word. [NGRAM_POSITIONAL_SIMILARITY](https://solidb.solisoft.net/docs/sdbql/functions/ngram_positional_similarity) reuses matches across overlapping windows. [JARO_WINKLER](https://solidb.solisoft.net/docs/sdbql/functions/jaro_winkler) indexes character positions. Simple [LIKE](https://solidb.solisoft.net/docs/sdbql/functions/like) patterns, unbounded searches with [FIND_FIRST](https://solidb.solisoft.net/docs/sdbql/functions/find_first) and [FIND_LAST](https://solidb.solisoft.net/docs/sdbql/functions/find_last), [ENCODE_URI](https://solidb.solisoft.net/docs/sdbql/functions/encode_uri) and identifier case conversions also avoid repeated work.

- [LEVENSHTEIN](https://solidb.solisoft.net/docs/sdbql/functions/levenshtein) compares 64 characters per block. [LEVENSHTEIN_MATCH](https://solidb.solisoft.net/docs/sdbql/functions/levenshtein_match), [FUZZY_MATCH](https://solidb.solisoft.net/docs/sdbql/functions/fuzzy_match), `~=` and fuzzy full-text checks can stop early for small edit thresholds.

- The documentation site and admin console now select Soli 3.5.0 per project, including on hosts with an older launcher that supports exact versions.

## [3.8.0](https://github.com/solisoft/solidb/compare/v3.7.0...v3.8.0) (2026-12-13)

- [Writer failover measurements](https://solidb.solisoft.net/docs/transactions#failover-measurements) cover a process kill, inbound link loss and a paused writer.

- [Transaction replies](https://solidb.solisoft.net/docs/api-transactions#commit-outcomes) distinguish confirmation, refusal and uncertainty after local commit. HTTP begin validates isolation options and accepts isolation_level and isolation.

- [Optional string counts](https://solidb.solisoft.net/docs/sdbql/performance#string-counts) speed up repeated equality counts on low-cardinality fields at extra write cost.

- [Server build identity](https://solidb.solisoft.net/docs/getting-started#build-identity) includes the Git revision and source state when available.

### SDBQL 3.8.0
- [Rolling rank calculations](https://solidb.solisoft.net/docs/sdbql/window-functions#ranking) compile on the supported minimum Rust version (1.94).
- [Consistent index reads](https://solidb.solisoft.net/docs/sdbql/performance#index-snapshots) keep ordered pages, compound ranges, multikey matches and indexed LATEST BY on one storage snapshot while loading documents.
- Regression tests check [indexed reads](https://solidb.solisoft.net/docs/sdbql/performance#index-snapshots) against materialized documents across random writes, restarts and index migrations. Page totals are checked under row policies and inside transactions.
- [Indexed pages](https://solidb.solisoft.net/docs/sdbql/limit#index-pages) can skip documents before an offset and compute [FULL_COUNT()](https://solidb.solisoft.net/docs/sdbql/functions/full_count) in the same ascending index walk.
- [CONTAINS_ALL](https://solidb.solisoft.net/docs/sdbql/functions/contains_all) and [CONTAINS_ANY](https://solidb.solisoft.net/docs/sdbql/functions/contains_any) combine multikey entries before fetching documents.
- [LATEST BY](https://solidb.solisoft.net/docs/sdbql/window-functions#latest) can select winning keys in a compound index. Ordered pages allow an ascending _key tie breaker. [COUNT()](https://solidb.solisoft.net/docs/sdbql/performance#count-and-filter) can use the index-only path. Identity subqueries can expose a collection filter to the planner. [Existence joins](https://solidb.solisoft.net/docs/sdbql/joins#existence) can hash multiple equalities together.
- [Composite cursors](https://solidb.solisoft.net/docs/sdbql/limit#composite-cursors) resume an ordered page with a unique tie breaker.
- Calendar and time series analysis now includes [DATE_FISCAL_YEAR](https://solidb.solisoft.net/docs/sdbql/functions/date_fiscal_year), [DATE_FISCAL_QUARTER](https://solidb.solisoft.net/docs/sdbql/functions/date_fiscal_quarter), [DATE_BUSINESS_HOURS](https://solidb.solisoft.net/docs/sdbql/functions/date_business_hours), [DATE_GAPS](https://solidb.solisoft.net/docs/sdbql/functions/date_gaps), [DATE_STREAK](https://solidb.solisoft.net/docs/sdbql/functions/date_streak), [MOVING_MEDIAN](https://solidb.solisoft.net/docs/sdbql/functions/moving_median), [MOVING_PERCENTILE](https://solidb.solisoft.net/docs/sdbql/functions/moving_percentile), [ANOMALY_SCORE](https://solidb.solisoft.net/docs/sdbql/functions/anomaly_score).
- Compute conditional groups, means and page totals with [ARG_MIN_IF](https://solidb.solisoft.net/docs/sdbql/functions/arg_min_if), [ARG_MAX_IF](https://solidb.solisoft.net/docs/sdbql/functions/arg_max_if), [WEIGHTED_AVG_IF](https://solidb.solisoft.net/docs/sdbql/functions/weighted_avg_if), [OBJECT_AGG_IF](https://solidb.solisoft.net/docs/sdbql/functions/object_agg_if), [ARRAY_AGG_IF](https://solidb.solisoft.net/docs/sdbql/functions/array_agg_if), [FIRST_NON_NULL](https://solidb.solisoft.net/docs/sdbql/functions/first_non_null), [LAST_NON_NULL](https://solidb.solisoft.net/docs/sdbql/functions/last_non_null), [SUM_PRODUCT](https://solidb.solisoft.net/docs/sdbql/functions/sum_product), [GEOMETRIC_MEAN](https://solidb.solisoft.net/docs/sdbql/functions/geometric_mean), [HARMONIC_MEAN](https://solidb.solisoft.net/docs/sdbql/functions/harmonic_mean), [FULL_COUNT](https://solidb.solisoft.net/docs/sdbql/functions/full_count), [RATIO_TO_REPORT](https://solidb.solisoft.net/docs/sdbql/functions/ratio_to_report).
- [LATEST BY](https://solidb.solisoft.net/docs/sdbql/window-functions#latest) selects one row per partition. [SEMI JOIN and ANTI JOIN](https://solidb.solisoft.net/docs/sdbql/joins#existence) filter by the existence of a match.
- Guarded array filters can use multikey indexes. New functions for set counts, row lookups and object filters include [UNION_COUNT](https://solidb.solisoft.net/docs/sdbql/functions/union_count), [INTERSECTION_COUNT](https://solidb.solisoft.net/docs/sdbql/functions/intersection_count), [COUNT_DISTINCT_BY](https://solidb.solisoft.net/docs/sdbql/functions/count_distinct_by), [ARRAY_UNIQUE_BY](https://solidb.solisoft.net/docs/sdbql/functions/array_unique_by), [OMIT_BY](https://solidb.solisoft.net/docs/sdbql/functions/omit_by), [PICK_BY](https://solidb.solisoft.net/docs/sdbql/functions/pick_by), [ARRAY_DIFF_BY](https://solidb.solisoft.net/docs/sdbql/functions/array_diff_by), [INDEX_BY](https://solidb.solisoft.net/docs/sdbql/functions/index_by), [LOOKUP_BY](https://solidb.solisoft.net/docs/sdbql/functions/lookup_by).
- [Multikey and partial indexes](https://solidb.solisoft.net/docs/indexes#posting-indexes) serve scalar membership and LENGTH(field) > 0, optionally scoped by a leading equality. Upgrade all nodes before creation.
- [QUALIFY](https://solidb.solisoft.net/docs/sdbql/window-functions#qualify) selects the first row per partition without sorting all its members for simple ROW_NUMBER() == 1 predicates.

- Use [MAP](https://solidb.solisoft.net/docs/sdbql/functions/map), [FILTER](https://solidb.solisoft.net/docs/sdbql/functions/filter) or [FILTER_MAP](https://solidb.solisoft.net/docs/sdbql/functions/filter_map) for simple projections, comparisons and arithmetic. The engine compiles these expressions once per call and keeps captured values local to the call.
- [SUM](https://solidb.solisoft.net/docs/sdbql/functions/sum) and [AVG](https://solidb.solisoft.net/docs/sdbql/functions/avg) combine up to 2,048 dense integer inputs at a time in time-series blocks. Large values use individual additions to preserve exact results.
- Use [EXPLAIN](https://solidb.solisoft.net/docs/sdbql/explain) to see whether a boolean [POSITION](https://solidb.solisoft.net/docs/sdbql/functions/position) or [CONTAINS_ARRAY](https://solidb.solisoft.net/docs/sdbql/functions/contains_array) test becomes [IN](https://solidb.solisoft.net/docs/sdbql/operators#in). Typed scans hash large constant and bound lists for `IN` and `NOT IN`.
- Use [TOP_K](https://solidb.solisoft.net/docs/sdbql/functions/top_k) to copy only the winners from a borrowed array. Ordered [ARRAY_AGG](https://solidb.solisoft.net/docs/sdbql/functions/array_agg) with `LIMIT` trims candidates by selection, and [PERCENTILES](https://solidb.solisoft.net/docs/sdbql/functions/percentiles) selects sparse ranks together.
- New functions and aggregate forms include [FILTER_MAP](https://solidb.solisoft.net/docs/sdbql/functions/filter_map), [TOP_K_BY](https://solidb.solisoft.net/docs/sdbql/functions/top_k_by), [PERCENTILE_IF](https://solidb.solisoft.net/docs/sdbql/functions/percentile_if), [PERCENTILES_IF](https://solidb.solisoft.net/docs/sdbql/functions/percentiles_if), [APPROX_PERCENTILES_IF](https://solidb.solisoft.net/docs/sdbql/functions/approx_percentiles_if), [APPROX_COUNT_DISTINCT_IF](https://solidb.solisoft.net/docs/sdbql/functions/approx_count_distinct_if), [HISTOGRAM](https://solidb.solisoft.net/docs/sdbql/functions/histogram).

### Release security

- **[Workflow permissions.](https://solidb.solisoft.net/docs/security#workflow-permissions)** CI requests read access to repository contents by default. Only release creation, binary upload and publication request write access to contents.
- **[RustSec exceptions.](https://solidb.solisoft.net/docs/security#rustsec-exceptions)** The audit checks the owner, review deadline and scope of each accepted exception. Five unused cargo-deny entries were removed.
- **[Publication checks.](https://solidb.solisoft.net/docs/security#release-audit)** A release requires successful workspace checks and RustSec reports for both the server and Windows tray lockfiles. Missing or invalid reports stop publication.
- **[Client and web dependencies.](https://solidb.solisoft.net/docs/security#client-dependencies)** Updated the dependency locks for the admin, documentation, JavaScript and Ruby clients and the VS Code extension. The Elixir lock now includes Jason.
- **[Dependency reports for clients and web apps.](https://solidb.solisoft.net/docs/security#client-audit)** A daily GitHub Actions workflow scans ten dependency inventories, including both PHP projects. It also runs on main when a tracked inventory changes.

### Fixed

- **SQL translation: no more SDBQL the parser refuses, and no runaway memory.** Found by the `sql_translate` fuzz target on the v3.7.0 release run. An integer past 64 bits is refused as out of range, as SDBQL refuses it. `- -7` no longer becomes `--7`, which SDBQL reads as a comment and which dropped the rest of the line. A field of a number keeps its parentheses (`(33333).x`). NULL in, NULL out repeats each operand's text, so a chain of operators doubled the SDBQL at every level: 953 bytes of SQL grew past 4 GB in the translating server. A translation past 1 MiB is now refused.

### Data integrity and operations

- **[Logical IDs in SDBQL mutations.](https://solidb.solisoft.net/docs/sharding#logical-ids-in-sdbql-mutations)** On a sharded collection, OLD and NEW now use the same collection/key identifier as a FOR scan, including after a retry. The physical shard name stays internal to the write.
- **[Driver transactions.](https://solidb.solisoft.net/docs/clients-python#driver-transactions)** On SoliDB 3.7, a query sees earlier writes in its transaction and stages its own changes. A separate client reads the committed value at read_committed isolation. Python accepts isolation_level when starting a transaction.
- **[Zoned collection restore.](https://solidb.solisoft.net/docs/tooling#zoned-collection-restore)** When creating a collection from a dump, solidb-restore forwards the routing field, zone map and optional default. Provision the target zones first. Existing collections retain their configuration.
- **[Sharded SDBQL INSERT.](https://solidb.solisoft.net/docs/sharding#sharded-sdbql-insert)** A batch with rejected rows returns an execution error with the inserted and failed counts. Check the rows already stored before retrying. The batch does not roll back successful shards.
- **[Compose cluster startup.](https://solidb.solisoft.net/docs/sharding#compose-cluster-startup)** The three-node manifest now passes each option directly to the server. Recreate containers using the updated manifest to apply the peer list. Verify the existing data volumes and node identities first.
- **[Auto-embedding example.](https://solidb.solisoft.net/docs/vector-search#auto-embedding-example)** Create the index with POST /_api/database/{db}/vector/{collection}. The earlier example pointed to a route that returned HTTP 404.
- **[Restore batch acknowledgements.](https://solidb.solisoft.net/docs/tooling#restore-batch-acknowledgements)** solidb-restore requires the server to account for every document, blob chunk and columnar row. A missing or mismatched count or a blob header without a valid length fails the restore. Check the target before retrying because earlier batches can remain.
- **[Distributed JSONL export.](https://solidb.solisoft.net/docs/tooling#distributed-jsonl-export)** An unavailable primary or a failed shard stream interrupts the export. Check the HTTP status and consume the whole body successfully before keeping the file. Discard any partial download.
- **[Truncating distributed data.](https://solidb.solisoft.net/docs/sharding#truncating-distributed-data)** Truncate checks assigned primaries and replicas and counts each primary once. An unreachable owner or failed deletion returns an error. A partial failure can leave some shards empty. Pause writes, check all owners and retry.
- **[Background embedding writes.](https://solidb.solisoft.net/docs/vector-search#background-embedding-writes)** The worker saves an embedding only if the document still has the revision used to request it. A later sweep can retry changed documents. Incomplete batches and dimension mismatches leave work pending.
- **[Vector search across shards.](https://solidb.solisoft.net/docs/sharding#vector-search-across-shards)** VECTOR_SEARCH and the HTTP search endpoint query each primary, merge scores using the index metric and return the global top k candidates. A missing primary fails the search. Upgrade all peers before using filters.
- **[Explicit document keys.](https://solidb.solisoft.net/docs/sharding#explicit-document-keys)** When the shard key is another field, nodes route competing inserts for the same _key to one primary for arbitration. A duplicate returns HTTP 409. An unavailable shard prevents confirmation of absence. Audit old duplicates separately before deleting records.
- **[JavaScript connection failures.](https://solidb.solisoft.net/docs/clients-nodejs#javascript-connection-failures)** A refused connection now rejects connect and beginTransaction with ConnectionError. A retry opens a fresh pool. After a lost connection, close the client before starting a new transaction and check the outcome of any pending commit.
- **[Validation on physical shards.](https://solidb.solisoft.net/docs/sharding#validation-on-physical-shards)** Document writes check the JSON schema and field rules of the logical collection. A strict schema rejects missing required fields with HTTP 400. Updating or removing a rule affects subsequent writes on that node.
- **[Unique indexes and partitioning.](https://solidb.solisoft.net/docs/sharding#unique-indexes-and-partitioning)** Creating a unique secondary index on multiple shards returns HTTP 501. Expanding a collection with a unique secondary index to multiple shards returns 409. Existing per-shard indexes do not guarantee global uniqueness. Check duplicates before migrating to a single shard.
- **[JavaScript transactions.](https://solidb.solisoft.net/docs/clients-nodejs#javascript-transactions)** Await beginTransaction, commitTransaction and rollbackTransaction before issuing other commands. Concurrent transitions on the same client raise TransactionError. Use separate clients for independent transactions.
- **[Restore payload checks.](https://solidb.solisoft.net/docs/tooling#restore-payload-checks)** A document record requires a doc object and a columnar_row record requires a row object. Missing or invalid payloads stop restoration even with --allow-skipped. Earlier batches can remain in place.
- **[Sharded document restore.](https://solidb.solisoft.net/docs/tooling#sharded-document-restore)** Imports and solidb-restore route documents to shard primaries. Check the returned counts and read back the keys. A failed batch may have written a prefix. Use the blob upload API for sharded blobs.
- **[Replication test coverage.](https://solidb.solisoft.net/docs/transactions#replication-test-coverage)** The peer replay test checks the total balance in one query while applying 50 transfers. It now takes a fresh reading before every transfer and keeps reading during replay.
- **[Backup catalog checks.](https://solidb.solisoft.net/docs/tooling#backup-catalog-checks)** solidb-dump stops if a database, collection or column name is missing or empty. A malformed columnar collection list can no longer pass as an empty database.
- **[Incomplete cursor pages.](https://solidb.solisoft.net/docs/tooling#incomplete-cursor-pages)** solidb-dump requires an explicit final page for documents, graphs and views. A missing continuation ID or an invalid has_more flag fails the export even when the row count matches.
- **[Collection definitions in backups.](https://solidb.solisoft.net/docs/tooling#collection-definitions-in-backups)** solidb-dump exits with an error if it cannot read collection constraints or counters, or receives an invalid index list. HTTP 404 on optional definition endpoints remains compatible with older servers.
- **[Safe dump replacement.](https://solidb.solisoft.net/docs/tooling#safe-dump-replacement)** With -o, solidb-dump replaces a regular file only after the export passes its checks and the temporary file is flushed and synced. Symlinks and special files are rejected. Standard output still streams and can be partial.
- **[Enabling sharding.](https://solidb.solisoft.net/docs/api-collections#enabling-sharding)** Set numShards before loading documents. Enabling sharding on a populated collection returns HTTP 409. To migrate, pause writes, copy into a new sharded collection and verify the copy before switching clients.
- **[Transactional document reads.](https://solidb.solisoft.net/docs/transactions#transactional-document-reads)** Repeatable Read and Serializable check document GETs at commit, including missing keys. If a concurrent write changes a value you read or creates a missing key, commit returns HTTP 409 and applies none of your writes.
- **[Lua transactions read their own writes.](https://solidb.solisoft.net/docs/scripting-database#lua-transactions-read-their-own-writes)** Within a db:transaction callback, get returns pending inserts and updates. After a pending deletion it returns nil. Other callers see the committed data until the callback commits.
- **[Independent cursor pages.](https://solidb.solisoft.net/docs/api-queries#independent-cursor-pages)** Two identical reads can share cached results. Each response still has its own continuation ID when more rows remain. Use the ID from the same response to fetch the next page.
- **[Transactions and recreated collections.](https://solidb.solisoft.net/docs/transactions#transactions-and-recreated-collections)** A pending write cannot follow a collection name into a replacement. If a collection is dropped and recreated before commit, the transaction fails with HTTP 409. Verify the new collection before retrying.
- **Routing and rollback.** SQL uses the shard coordinator. SQL and document reads honor X-Transaction-ID, including pending writes. Malformed transaction headers return HTTP 400. Cached and transactional cursors honor batchSize.
- **Collection properties.** Shard expansion rejects names already in use. Invalid replication settings leave versioning and auto-index preferences unchanged. Schema updates take effect on writes. Materialized views reject incompatible properties.
- **Cluster synchronization.** Named graphs and search views replicate on creation and removal. Explicit auto-index preferences survive initial creation and full sync. Upgrade every peer before full sync.
- **[Logical backups.](https://solidb.solisoft.net/docs/tooling#solidb-restore)** Restore rebuilds view indexes after their views and preserves multivector and embedding settings. Use a physical backup for columnar tags and branches.
- **Monitoring and streams.** Index previews require representative bind values. Window summaries count only matching events. WebSockets register local listeners before acknowledging subscriptions. Triggers reject negative retry limits.
- **Clients and deployment.** Laravel rejects nested transactions. The mobile examples use the generated device ID function. The documentation workflow checks the Soli version declared by the site.

### Index planning and Autopilot

- **Preview an index before building it.** In Slow queries, choose Preview plan or pass `virtualIndex` to `POST /_api/database/{db}/explain`. Compare the current plan with `virtual_plan`. A selected candidate appears as `__virtual`. The preview neither runs the query nor allocates an index.
- **Spot latency regressions.** Global admins can compare the median of the last three reads with the previous eight in `regressions`. A warning requires both a threefold increase and at least 25 ms of additional latency. Check the bind values before attributing the slowdown to a plan change.
- **Review unused indexes.** The advisor flags non-unique hash and persistent indexes after ten write batches without an observed seek. Counters reset on restart. Check infrequent workloads before removing an index. SoliDB never drops a candidate automatically.
- **Opt in to background builds.** On a standalone server, set `SOLIDB_AUTOPILOT_DATABASE` and `SOLIDB_AUTOPILOT_BYTES`. Five consecutive qualifying uncached reads by a global admin can trigger a build. The default threshold is 100 ms. Explicit `autoIndex: false` survives creation and restore.
- **Measure the gain.** After five more reads, validation requires at least a 20% median improvement and a seek on the new index in at least three reads. Unconfirmed indexes remain available for review. Completed trials can now leave the 1,024-entry history to make room for new queries.
- **Plan disk space.** The budget counts encoded build batches and persists across restarts and index drops. Each build is capped at 16 MiB and holds write locks while staging entries. Reserve extra space for the write-ahead log, compaction and future writes.

[Advisor settings and limits](https://solidb.solisoft.net/docs/api-monitoring#index-advisor)

### Transactions and collection creation

- **[Transactional cursors.](https://solidb.solisoft.net/docs/transactions#limitations)** A cursor sent with `X-Transaction-ID` uses the same executor as the transaction query endpoint. It stages mutations including `UPSERT`, reads pending writes and detects concurrent changes at serializable commit. Retry the transaction after HTTP 409.
- **[Schema validation.](https://solidb.solisoft.net/docs/api-collections#schemas)** Invalid active schemas and unknown validation modes return HTTP 400 before the collection is created. Correct the request and retry with the same name.
- **[Pagination.](https://solidb.solisoft.net/docs/api-queries#queries)** Cursor batch sizes must be positive. The Rust HTTP client and terminal follow continuation pages, and the admin releases the cursor when it only displays the first page.

### Materialized views and replication

- **Upgrade every peer first.** View publication and deletion use new replication log operations. A refresh carries the definition and rows together so later writes can continue on replicas. Each node verifies the identity of the collection that stores the view.
- **[Atomic local changes.](https://solidb.solisoft.net/docs/views#refresh)** Failed refreshes preserve the previous rows. Deleting a view removes both the catalog entry and the stored results in one local batch. Admins can use the dedicated materialized-view endpoint from the admin interface.
- **[Reproducible views.](https://solidb.solisoft.net/docs/views#create)** New views keep their SDBQL source. Definitions with bind variables return HTTP 400 because scheduled refreshes cannot supply those values. Direct writes to view rows return HTTP 409. Change the source data and refresh the view.
- **Shard recognition.** A collection such as `events_s1` remains in replication and backups unless its parent actually declares that shard. Catalog failures now surface during replication.
- **Cluster diagnostics.** Document reads report the assigned replicas for the relevant shard. Blob distribution queries peers for chunk and byte counts. An unavailable peer produces an error instead of a misleading zero.

### Backup and restore

- **[Logical backups.](https://solidb.solisoft.net/docs/tooling#solidb-restore)** Database dumps carry graph and view definitions. Restore recreates them after the source collections load successfully and stops if a requested replacement fails.
- **[Collection settings.](https://solidb.solisoft.net/docs/tooling#solidb-dump)** Restore preserves index sparsity, columnar retention, explicit auto-index preferences and the versioning flag. Use a physical backup to retain historical revisions or legacy views that depend on bind variables.

### Clients and operations

- **[Offline sync.](https://solidb.solisoft.net/docs/offline-sync#api-endpoints)** A session replays unacknowledged changes. Apply a page locally before acknowledging its vector. The Rust client preserves queued writes when the offline transport is unavailable.
- **[WebSocket changefeeds.](https://solidb.solisoft.net/docs/changefeeds#limitations)** A peer interruption now sends `lagged` with `resync_required`. Reconnect the subscription and reload the affected data.
- **Rust and mobile.** The Rust HTTP client forwards its active transaction on document and query calls. Mobile subscriptions use the local store. Conflict listing and resolution return an explicit error while the transport is unavailable.
- **Admin and documentation.** Both apps require Soli 3.3.6. Admin tests use the configured test host and credentials, check individual cookies and cover servers with and without Lua. Blob downloads send one `nosniff` header.
- **Cluster test scripts.** Each run uses its own data directory and key. Cleanup stops only child processes from that run.

## [3.7.0](https://github.com/solisoft/solidb/compare/v3.6.5...v3.7.0) (2026-12-12)

### Autopilot index advisor

- **Find expensive query patterns.** Open Query → Slow queries in the admin or call `GET /_api/database/{db}/query/advisor` with Read permission. The advisor groups the latest 200 HTTP slow-query entries by suggested persistent index and ranks them by cumulative elapsed time.
- **Inspect the recommendation.** Each suggestion includes a sample query, candidate fields, execution count and total time. For a query filtering by tenant and sorting recent orders with a limit, the advisor can suggest `(tenant, created)`. It checks existing hash and persistent indexes and skips writes, joins, OR expressions and sharded collections.
- **Confirm creation.** Reading the report never executes a logged query or creates an index. Check representative bind values in Explain, then confirm Create index to build a non-unique, non-sparse persistent index.

### Query planner

- **Choose the more selective composite index.** For a filter on customer and campaign, the planner now counts entries for each usable index. Previously it could pick the customer index based on its shape and scan millions of answers even when the campaign matched a small fraction. Ties keep the previous choice.
- **Measured impact.** In the 200,000-answer test for one customer, the query fell from 32–94 ms to 1.6 ms by reading 500 index entries. Adding `perimeter_id IN @p` brought it to 0.57 ms. The speedup depends on the data distribution (card #1364).

## [3.6.5](https://github.com/solisoft/solidb/compare/v3.6.4...v3.6.5) (2026-12-11)

### Fixed

- **A deeply nested query no longer spends seconds before it runs.** The subquery memo serialized each subquery's tree to find the names it reads; a subquery inside a FILTER is held twice by its query, so that tree doubled at every level of nesting. A fuzzed chain of 3.6 KB of nested `LET`s serialized 23 MB per level and took 4 s before failing on an unknown variable (the `sdbql_exec` fuzz target timed out on the v3.6.4 release run). The analysis now stops at 1 MiB, and such a subquery is evaluated without being remembered: 50 ms.
- **Subqueries nested in FILTERs no longer cost twice as much at every level.** A query holds each FILTER of its body twice (in its body and in a legacy list), and two walks read both copies: the result cache's collection walk, and the subquery memo, which compared its entries in depth. 28 nested `(FOR x IN [1] FILTER (…) RETURN x)` took 148 s, with the right answer; 0.06 s now. The walks read the legacy list only for a query built without a body, the memo's analysis leaves it out too (a deep nest is analysed, and remembered, rather than passing the 1 MiB bound), and the parsed tree is now `Eq`, so a shared subquery is compared by address first (card #1363).

### Performance

- **`FOR … FILTER … LIMIT n` stops at the n-th row kept, without an index too.** A FILTER no index serves read the whole collection and cut the result to n afterwards: `FILTER d.code != null LIMIT 5` took 45–52 ms over 50,000 documents, `FILTER d.facts.code != null LIMIT 5` 59–64 ms, `FILTER NOT_NULL(…)` 56 ms, against 0.15 ms for an indexed `==`. The scan now evaluates the FILTER as it reads and stops at the `offset + count`-th document it keeps: 0.11–0.14 ms for each (1.1 ms for `!= null` on an indexed field, which the planner counts first). Found by explaining the slow-query logs of the local Soli apps (card #1359); `FILTER d.order_id != null LIMIT ?` and `FILTER d.sold == true AND d.in_address != null LIMIT ?` were among them.

## [3.6.4](https://github.com/solisoft/solidb/compare/v3.6.3...v3.6.4) (2026-12-11)

### Performance

- **A walk through a collection by key reads one batch, not the collection.** `FILTER d._key > @last SORT d._key LIMIT 2000` (and `<` with `SORT … DESC`, `>=`, `<=`, both bounds) sorted every document after `@last` to keep 2,000; it now reads the documents in key order from `@last` and stops at the LIMIT. A batch over 1.2 million documents: 1.1–1.6 s → 1.0–1.8 ms for the keys, about 4 ms for whole documents, the same at 300,000 documents as at 1.2 million. With an extra equality filter (`AND d.customer_id == @c`), an index on `[customer_id, _key]` gives the same read (0.16 ms); without one the collection is scanned as before.
- **An index on a nested field serves a SORT.** An index on `[tenant, facts.code]` served `FILTER d.tenant == @t` but never `SORT d.facts.code`, which sorted every document of the tenant: 50 ms → 0.13 ms for a page of 25 out of 25,000.
- **A bind variable that switches a filter off is applied before the plan is chosen.** `FILTER d.tenant == @t AND (@show OR d.auto != true)` kept the `OR`, which no index and no fast path reads, whatever `@show` was. Bound booleans and conditions on bind variables only (`@x == false`, `LENGTH(@ids) == 0`) are now folded in FILTER, SEARCH, QUALIFY, JOIN ON and PRUNE before planning, as written constants were: the count over 25,000 documents 52 ms → 9–21 ms. The parse cache still shares one tree per query text; the folded copy is made per run, and only for a query that has such a condition.

### Added

- **`SORT expr @dir`.** The direction of a sort key can be a bind variable holding `"ASC"` or `"DESC"`, in any case; any other value fails the query. An index serves the sort in both directions, as with the direction written out.

### Fixed

- **`LIMIT` takes a whole double and refuses everything else.** `LIMIT 2.0, 2`, an offset computed with `/`, `CEIL` or `FLOOR` (`(CEIL(n / 20) - 1) * 20`), or a page size from `CLAMP` counted as 0: the offset was dropped, or the query returned no rows, with no error. A double with nothing after the point now counts as its integer, and a fraction, a negative number, a string, `null` or a missing bind variable fails the query with `LIMIT offset must be a whole number of at least 0, not …`. A query that relied on such a value returning nothing now fails.

## [3.6.3](https://github.com/solisoft/solidb/compare/v3.6.2...v3.6.3) (2026-12-11)

### Performance

- **An index lookup no longer walks the deleted entries after its value.** A prefix walk over the keyspace (index lookups, index counts, blob and TTL listings) stopped at the first live key past its prefix, so a value with no entry left, or one whose entries had all been deleted, walked every deleted key that followed. Soli's job engine, which moves each job's state from `pending` to `running` to `done`, polled `_jobs` by `state` every second in each app: 100–300 ms a poll, five to six cores busy on a workstation with a dozen apps. The walk is now bounded to its prefix: 76 ms → 2.7 ms for `state == "running"`, 173 ms → 0.13 ms for a value with no entry.

### Fixed

- **SQL: a number too large for a double is refused.** `WHERE 1e5411` translated to an SDBQL literal the SDBQL parser refuses (it reads as infinity); the translation now fails with "out of range". Found by the `sql_translate` fuzz target.

## [3.6.2](https://github.com/solisoft/solidb/compare/v3.6.1...v3.6.2) (2026-12-10)

### Performance

- **A scan that reads members of a document's objects decodes only those members.** `RETURN {k: d._key, s: d.status, t: d.listing.sort_identifier}` decoded all of `listing` (its search texts, its names in every language) for one string of it; each member read is now decoded alone, and the same goes for `f.kind` after `LET f = d.listing ?? {}`. Over 40,000 documents of about 1 KB of one customer (`benchmarks/scan_fields.py`, the list page of a Soli app): three fields 117 → 71 ms, three LETs and a row of twelve fields 292 → 178 ms, the same rows sorted and cut to a page 244 → 128 ms. Any other read of the object (the object itself, `LENGTH()`, a computed key) decodes it whole, as before.

## [3.6.1](https://github.com/solisoft/solidb/compare/v3.6.0...v3.6.1) (2026-12-09)

### Fixed

- **A database restored by `solidb-restore` can be renamed.** The rename refused it with `400 "collection(s) files are sharded"` when it held a blob collection, even on a server without a cluster. solidb-restore sets the type of every blob, edge and time-series collection it creates with `PUT …/properties`, and that request stored a sharding config of 0 shards whatever it changed; the rename counted any config as sharding. `PUT …/properties` now stores the sharding config only when the request sets `numShards` or `replicationFactor`, and the rename, like the rest of the server, counts a collection as sharded when it has at least one shard, so a database restored by 3.6.0 renames too.

### Security

- **serde_json 1.0.157** (was 1.0.149), for RUSTSEC-2026-0650 (parsing a `Value` from untrusted input could overflow the stack; every request body is parsed this way) and RUSTSEC-2026-0649 (deserializing a `RawValue` from a map skipped JSON validation). The `audit` CI job is green again.

## [3.6.0](https://github.com/solisoft/solidb/compare/v3.5.0...v3.6.0) (2026-12-09)

### Upgrading from 3.5

- **In a cluster, upgrade every node before renaming a database**: the rename replicates as a new sync operation, which a 3.5 node refuses to decode.
- **Building from source needs Rust 1.94** (was 1.91): `h3o` 0.11, behind the H3 functions added in 3.5.0, calls `f64::mul_add` in a `const fn`, stable since 1.94. 3.5.0 already needed it, and its release was stopped by the MSRV check.

### Added

- **A database can be renamed** (card #1334): `PUT /_api/database/{name}/rename` with `{"name": "new_name"}`, for a global admin. Collections are stored under the database's numeric id, so only the catalog changes: the rename is one write whatever the database holds, and its collections, indexes and documents answer under the new name as soon as it returns. The grants naming the database follow it (database permissions of custom roles, role assignments limited to it, API keys scoped to it); a token already issued with a database scope keeps the old name and loses access until it is issued again. In a cluster the rename replicates to every node (a new `RenameDatabase` sync operation, appended at the end of the enum, which a node on an older build refuses to decode). Refused for `_system`, a taken or invalid name, a database with a sharded collection, and one that still has a collection in the 1.x layout. Query, script and view texts naming the database are not rewritten.

### Fixed

- **`FILTER … SORT … LIMIT` through a compound index no longer holds every match in memory** when the SORT is not the index's order. `FOR j IN _jobs FILTER j.state IN ["pending", "scheduled", "failed"] AND j.run_at <= @now SORT j.priority DESC, j.run_at ASC LIMIT 4`, the claim query of Soli's job queue over its index `[state, run_at, priority]`, read every due job, decoded each into a row and only then kept four: with a few hundred thousand failed jobs, each poll took gigabytes, and a worker polling every couple of seconds stacked those reads until the server was killed for its memory. The documents the index names are now decoded one at a time, checked against every FILTER and compared with the worst row kept: at most twice `offset + count` rows are held, and a match no longer counts against `SOLIDB_MAX_INTERMEDIATE_ROWS`. The rows returned are the same, ties included (they are broken by the index read's order, as before). Served when the SORT reads only the loop variable; an `indexHint` is honoured as by the ordinary read.

- **An index read that would fetch more than a quarter of the collection gives way to the scan.** `FOR d IN jobs FILTER d.state IN ["pending", "failed"] COLLECT WITH COUNT INTO c RETURN c`, matching 120,000 of 300,000 jobs through `[state, run_at, priority]`, fetched every match from the index one document at a time: 547 ms, twice the 271 ms of a scan (`POSITION(@s, d.state)`, which no index serves, was faster than `IN`). Before reading, the planner counts the index entries the read would take (keys only, stopping at the threshold) and scans past a quarter of the collection, with a floor of 1,024 entries; that query takes 56 ms. A narrower read is unchanged (1,000 keys in `IN @keys` cost the same 2 ms), and so are a read with a LIMIT, an `indexHint` and `SORT … LIMIT` streamed through a compound index. EXPLAIN says `full_scan` when the scan is taken.
- **Reads no longer grow the server's memory by what they read** (solistore 0.4.3). The block cache handed each block it evicted to a deferred free that ran only when no reader was pinned; a batched read (`multi_get`, behind index reads and COUNT passes) stayed pinned for its whole batch, so the evicted blocks were never freed. Five COUNT passes over a 300,000-job collection took the server from 664 MB to 3.7 GB, and a job queue polling it was killed for its memory. The cache now flushes its deferred frees every 32 evictions: the same passes stay at 330 to 350 MB.

## [3.5.0](https://github.com/solisoft/solidb/compare/v3.4.0...v3.5.0) (2026-12-08)

### Upgrading from 3.4

- **Triggers need Admin**: a user or API key that creates, changes, deletes or toggles triggers over HTTP needs Admin on the database (Write was enough).
- **SQL results that change because they were wrong**: the SQL layer is rewritten; comparisons leave nulls out, `LEFT JOIN` keeps rows without a match, `COUNT(col)` skips nulls, `SUM` of no row is `null`, and what cannot be translated faithfully is refused with its reason.
- **SDBQL results that change**: `MIN`, `MAX`, `ABS` and `POW` as functions keep integers (`2`, not `2.0`); `COLLECT … ROLLUP` / `CUBE` over no row returns the grand total instead of no row.

### Added

- **45 SDBQL functions**, each with its page in the reference (`/docs/sdbql/functions`):
  - **Statistics of two variables**: `CORR`, `COVAR_POP`, `COVAR_SAMP`, `REGR_SLOPE`, `REGR_INTERCEPT`, `REGR_R2`, as functions of two arrays (`CORR(ys, xs)`) and as `COLLECT AGGREGATE` functions of two expressions (`CORR(o.total, o.items)`), the dependent variable first as in SQL. A pair counts when both values are numbers; sums are exact, so a parallel scan gives the answer of one pass to the last digit.
  - **Product analytics**: `FUNNEL(events, steps, window?, options?)` (how many actors reach each step, in order and in time) and `RETENTION(events, period, options)` (cohorts by day, week or month and how many come back).
  - **Series**: `LTTB(series, n)` (downsampling that keeps the shape of a curve), `TIME_WEIGHTED_AVG(series, method?, end?)`, `ZSCORE(series, window?)`; their points' times may be milliseconds or dates written as text.
  - **Geography**: `GEOHASH_ENCODE`, `GEOHASH_DECODE`, `GEO_CENTROID`, `GEO_BBOX`, `GEO_LENGTH`, `GEO_BEARING`.
  - **Vectors and retrieval**: `TEXT_CHUNK(text, size, overlap?)` (pieces that end at a paragraph, a sentence or a word), `VECTOR_AVG` (a function and an aggregate), `MMR(candidates, query, k, lambda?, field?)` (relevant and varied results).
  - **Graphs**: `CONNECTED_COMPONENTS`, `BETWEENNESS` (exact, or estimated from a `sample`), `CLOSENESS`, `TRIANGLE_COUNT` over an edge collection.
  - **Calendar**: `CRON_NEXT(expression, from?, timezone?)`, `CRON_MATCHES(expression, date?, timezone?)` (in a timezone, `CRON_NEXT` is the next minute `CRON_MATCHES` accepts, across clock changes), and `HOLIDAYS(country, year, options?)` for FR (with Alsace-Moselle), BE, LU and DE, in the form `DATE_BUSINESS_DAYS` takes.
  - **Text**: `JARO_WINKLER`, `SNAKE_CASE`, `CAMEL_CASE`, `KEBAB_CASE`, `STRIP_HTML`, `FORMAT` (printf-style), `REGEX_COUNT`, `NUMBER_TO_WORDS(number, locale?, currency?)` in English and French (`fr`, `fr-BE`, `fr-CH`), amounts included (`"mille deux cent cinquante euros et cinquante centimes"`).
  - **Validators**: `IS_VAT(value, country?)` (EU, GB and XI formats, with the check digits of 22 countries), `IS_BIC`, `IS_NIR` (French social security number).
  - **Arrays**: `CONTAINS_ANY`, `CONTAINS_ALL`, and the lambdas `TAKE_WHILE`, `DROP_WHILE`, `FIND_INDEX`.
  - **Hashing**: `HMAC_SHA512(key, message)` and `BCRYPT_VERIFY(hash, password)`, to check passwords of accounts imported from a system that hashed with bcrypt (cost 14 at most; it shares the per-query budget and the concurrency cap of the Argon2 functions). New dependency: `bcrypt` 0.15, verification only.
- **22 more SDBQL functions**, with their pages:
  - **Shape of a distribution**: `MAD` (median absolute deviation), `SKEWNESS` and `KURTOSIS` (excess, as Excel's `SKEW` and `KURT`), functions of an array and `COLLECT AGGREGATE` functions; `WEIGHTED_AVG(values, weights)`, a function of two arrays and an aggregate of a pair (`WEIGHTED_AVG(o.price, o.qty)`), with exact sums.
  - **A/B tests**: `PROPORTION_TEST(successes_a, trials_a, successes_b, trials_b, options?)` (two-proportion z-test) and `T_TEST(a, b, options?)` (Welch), each with its p-value, confidence interval of the difference and lift.
  - **Forecast**: `FORECAST_LINEAR(series, at)`, the least-squares line of a series at a time or an array of times.
  - **H3 cells** (`h3o` 0.11, new dependency): `H3_CELL(point, resolution)`, `H3_NEIGHBORS(cell, k?)`, `H3_BOUNDARY(cell)`, `H3_CENTER(cell)`.
  - **Geometry**: `GEO_DESTINATION(start, distance, bearing)` and `GEO_SIMPLIFY(geometry, tolerance)` (Douglas-Peucker, in metres).
  - **JSON Schema**: `JSON_SCHEMA_VALID(value, schema)` and `JSON_SCHEMA_ERRORS(value, schema)` (`[{path, message}]`, 100 at most), with `jsonschema` 0.45. A `$ref` may only point inside the schema: an outside URL or file is refused, never fetched; `pattern` runs on the linear-time regex engine; `format` (`email`, `date`, `uri`…) is checked.
  - **Codes**: `IS_ISBN`, `IS_EAN` (EAN-8, UPC-A, EAN-13, GTIN-14), `IS_POSTCODE(text, country)` for 25 countries; `PARSE_USER_AGENT(text)` (browser, system, device, robot); `UUIDV5(namespace, name)`.
  - **LLM**: `LLM(prompt, options?)` and `CLASSIFY(text, labels, options?)` call the provider `EXTRACT` uses (null when none answers); they are never folded at parse time nor served from the query cache, and neither is `EXTRACT` now.
- **Dates and amounts in a language**: `DATE_FORMAT(date, format, timezone?, locale?)` writes `%A`, `%a`, `%B` and `%b` in French, German, Spanish, Italian, Dutch or Portuguese (`"vendredi 6 décembre 2024"`), `HUMAN_TIME(date, now?, locale?)` says `"il y a 5 minutes"`, and `NUMBER_FORMAT(number, decimals?, locale?, currency?)` places a currency as the locale does (`"1 234,50 €"`, `"€1,234.50"`).
- **A Recipes page** in the SDBQL reference (`/docs/sdbql/recipes`): spikes in a series, a funnel, retrieval for RAG, the nearest stores, delivery zones, validation of imported rows, correlation and a gauge, each a recorded query on the sample data.

### Changed

- **Triggers need Admin** (card #1286). Creating, changing, deleting and toggling a trigger over HTTP (`POST/PUT/DELETE /_api/database/{db}/triggers…`, `…/toggle`) needs Admin on the database, as the driver's trigger commands already did. The queue runs a trigger's script as `_system` with the admin role and the changed document as its body: at Write, an editor who may not install a script could still have an installed one run as admin on a body of their choosing. Listing and reading triggers still need Read.
- **The SQL layer (`POST /_api/database/{db}/sql`, `/_api/sql/translate`) is rewritten** on the `sqlparser` crate (0.64, new dependency), with a translator that follows SQL's meaning instead of its words:
  - **Queries**: expressions and functions anywhere (`CASE`, `CAST`, `||`, `EXTRACT`, `SUBSTRING`, `COALESCE`, `->>`, `INTERVAL` arithmetic; any SDBQL function by its name), `DISTINCT`, subqueries (`IN`, `EXISTS`, scalar, in `FROM`), `WITH` (and `WITH RECURSIVE` at the top), `UNION` / `INTERSECT` / `EXCEPT`, `CROSS JOIN`, `JOIN … USING`, `RIGHT JOIN` and `FULL JOIN` anywhere in `FROM`, `DISTINCT ON`, `GROUP BY ROLLUP` / `CUBE` / `GROUPING SETS` (and MySQL's `WITH ROLLUP`) with `GROUPING()`, `VALUES`, `SELECT` without `FROM`, window functions, `ORDER BY` a position, an alias or an expression with `NULLS FIRST` / `LAST`, `OFFSET` alone, `FETCH FIRST`, aggregates with `DISTINCT`, `FILTER (WHERE …)` and `ORDER BY` (`STRING_AGG`, `ARRAY_AGG`), `GROUP BY` a position or an alias, `HAVING` an alias.
  - **Writes**: `RETURNING`, `INSERT … SELECT`, `ON CONFLICT (cols) DO UPDATE SET … EXCLUDED.col` (an `UPSERT`) and `DO NOTHING`, `UPDATE … FROM`, `DELETE … USING`, nested columns (`address.city`), merged into their object.
  - **Parameters**: `?`, `$1`, `:name` and `@name`; `bind_vars` is an object, or an array for `?` and `$n`.
  - **Refused with a reason** instead of translated wrongly: a column of several tables written without its table, a column neither grouped nor aggregated, `NATURAL JOIN`, a `RIGHT` or `FULL JOIN` in the `FROM` of an `UPDATE` or a `DELETE`, several statements, DDL.
- **`COLLECT … ROLLUP` and `CUBE` over no row return the grand total**, as SQL does: one row, every group variable `null` and its `GROUPING` bit 1, `COUNT()` and `WITH COUNT INTO` 0, the other aggregates their empty value (`SUM` 0, `ARRAY_AGG` and `INTO` `[]`). Through 3.4.0 they returned no row. SQL's `GROUP BY ROLLUP` / `CUBE` over no row now gives PostgreSQL's row (`COUNT(*)` 0, `SUM` null).

### Fixed

- **A sharded collection read whole, or inside a transaction, answered `[]`** (#1249). `FOR d IN <sharded> [LIMIT n] RETURN d` read the local, logical collection; a `/cursor` with `X-Transaction-ID` never read a sharded collection's shards. Both go through the shards now.
- **Changefeeds and live queries see a remote shard's writes** (#1249): the node owning a shard sent a peer's cluster subscription a form the peer dropped. `SOLIDB_CORS_ALLOWED_ORIGINS=*:*` is the wildcard for WebSocket origins too (every browser socket was `403`).
- **A changefeed opens with an API key's live-query token** (#1249): the key's subject was compared with its name and every such socket was refused (`401`).
- **A circuit-broken node no longer drops the rest of an upsert batch** (#1252): the batch loop stopped at the skipped node, and every later shard of the batch, this node's own included, was dropped without a word.
- **Shard copies and blob downloads between nodes** (#1252): a node's `_copy_shard` and the coordinator's blob download read their source without the internal-call header (`401`), so a commanded shard copy stayed empty; the "already in step" check of a copy read a route that does not exist, so every copy was a full one. A delete on a collection sharded by another field than `_key` was routed by `_key` ("not found").
- **Driver commands** (#1252): `RevokeRole` revoked nothing, `ListColumnar` always answered `[]`, `GeoNear` with a radius and a limit could drop the nearest hit. The Rust `HttpClient` used routes that do not exist for most calls.
- **A collection dropped before a shutdown no longer comes back at restart** (#1250); a time-series block's `MIN` / `MAX` of integers above 2^53 could answer a neighbour.
- **A sliding stream window keeps what arrived at its start**: the buffer was cut at `now - size` after the window's end, so a sliding stream fed right after its creation emitted nothing.
- **Lua scripts**: `time.year`, `time.month` and the rest of the `time` table were nil in every script (#1251); a REPL error carries its line again.
- **SDBQL**: `a[*].order` read the field `sort` (#1248); `DEGREE_CENTRALITY` orders nodes of equal degree by node order.
- **SQL results that were wrong**: parentheses in `WHERE` were dropped (`a AND (b OR c)` ran as `(a AND b) OR c`); `LEFT JOIN` dropped the rows without a match; a join on tables without an alias (`orders.user_id = users._key`) returned nothing; `COUNT(col)` counted nulls; `age < 18` matched documents without an age; `SELECT COUNT(*) FROM t` did not run; `INSERT INTO t VALUES (…), (…)` without columns inserted `{row: i}`. Comparisons now leave nulls out as SQL does, and `SUM` of no row is `null`.
- **`MIN` and `MAX` as functions** (`MIN([5, 2, 8])`, `MIN(3, 7)`) return the value as given: `2`, not `2.0`, like the aggregates.
- **`ABS` and `POW` keep integers**: `ABS(-5)` is `5` and `POW(2, 10)` is `1024`, no longer `5.0` and `1024.0`. A float stays a float (`ABS(-5.0)` is `5.0`), and an integer power past 2^53 is still the nearest float. `ABS` of an integer is now exact at any size.
- **A window function in `SORT`** (`SORT ROW_NUMBER() OVER (ORDER BY u.name DESC)`) was ignored without an error and the rows kept their order. It is now computed as in a `LET` after the loops, and the rows are sorted by its value.

## [3.4.0](https://github.com/solisoft/solidb/compare/v3.3.0...v3.4.0) (2026-12-04)

### Upgrading from 3.3

- **The first start may take longer**: an index holding a value whose key changed with key codec version 2 (`-0.0`, an integer beyond 2^53, an array or object, a string with a NUL) is rebuilt; every other index is only marked current. Nothing else to do.
- **RocksDB data directories are refused**, and `SOLIDB_ENGINE=rocksdb` too: convert a 2.x directory with the `solidb-migrate-engine` of 3.3 or earlier before upgrading.
- **Results that change because they were wrong**: a columnar `SUM` of integers is an integer (`45`, not `45.0`), `FULLTEXT` and `BM25` scores are computed over the collection, the count of a sharded collection is the whole collection.
- **The JS client** returns an integer beyond 2^53 as a `BigInt` (it was a rounded Number).

### Added

- **A mutation after `SORT` / `LIMIT`** (card #1193). `FOR l IN logs SORT l.at LIMIT 1000 REMOVE l IN logs` acts on the rows left, in sorted order (`RETURN` follows it); `INSERT`, `UPDATE`, `REPLACE` and `UPSERT` too, with the loop's `LET`s and those after `LIMIT` in reach. It did not parse (`Unexpected token: Update. Expected …, UPDATE, or REMOVE`). The parser writes it as a loop over the sorted rows; a loop with `COLLECT`, a join or a graph traversal before the mutation is refused with the subquery form to use.
- **`FOR v IN OUTBOUND SHORTEST_PATH a TO b edges`**, the direction before the keyword as AQL writes it (card #1201), beside `SHORTEST_PATH a TO b OUTBOUND edges`; also for `ALL_SHORTEST_PATHS`, `K_SHORTEST_PATHS` and `K_PATHS`. The docs' own example used that order and did not parse. The docs now say what a row is: one per path, `v` the target, the path in `p` (`p.vertices` the ids, `p.edges` the edge documents), not one per vertex as in AQL.

- **Exponents in SDBQL numbers** (card #1176). `1e3`, `1.5E-3` and `2e+2` are floats, as JSON and AQL write them; they were refused (`Unexpected token after query: Identifier("e3")`). An `e` with no digit after it still ends the number.

### Removed

- **RocksDB.** The engine of 2.x data directories, an optional feature since 3.0 (`engine-rocksdb`, absent from the release binaries), is gone from the source: `rust-rocksdb`, `crates/solidb-kv/src/rocks.rs`, the `solidb-migrate-engine` tool, the `test-rocksdb` CI job and the RocksDB fault-harness runs. solistore is the only engine. A RocksDB directory (marked so in its `ENGINE` file, or holding RocksDB's `OPTIONS-*` files) is refused at startup with the way to convert it, and nothing in it is changed: run the `solidb-migrate-engine` of SoliDB 3.3 or earlier (built with `--features engine-solistore,engine-rocksdb`; the 2.16 archives include it) before upgrading. `SOLIDB_ENGINE=rocksdb` is refused. A `solidb-dump` made by a RocksDB server still restores.

### Fixed

- **A range used as a value is held to the query's bounds**. `LET r = 0..8000000` built its array (up to the 10 million cap) before the query's row ceiling or deadline were looked at: with an operator on it (`r ~ 0` compared its text) it ran for seconds past a 200 ms deadline. Such an array now counts against `SOLIDB_MAX_INTERMEDIATE_ROWS` (5 million by default) and checks the deadline before it is built; `FOR i IN a..b` streams and is unchanged. Found by the `sdbql_exec` fuzz target.
- **`/check` reads geo, TTL, fulltext and vector indexes** (card #1177). `POST …/index/{c}/check` listed them under `not_checked`; it now compares each with the documents: a geo index holds an entry per document whose field is set, a TTL index one per document with a time (at its expiry), a plain vector index the documents whose field holds a vector of its dimension. Fulltext indexes are read too, word by word: an entry per indexed word of each document (folded and of the index's minimum length, as writes compute them). Multivector and text-generated vector indexes stay unchecked.
- **Triggers fire on every write path** (card #1215). Only the HTTP document handlers fired them: an `INSERT` in SDBQL, a driver write, a Lua script's write, an import or a transaction's commit created no job. Every committed write now announces itself to a hook set by the server (`storage::change_hook`), which fires the collection's triggers once per document; a rolled-back transaction fires nothing, and a write applied from another node (replication, resharding) fires nothing there. A trigger's script that writes a collection with a trigger fires it one level deeper (`params.depth` of the job), and a chain stops after 8 levels.
- **`solidb-restore` keeps the documents' times** (card #1185). A restored database had the time of its restore as every document's `_created_at` and `_updated_at`: the import endpoint stamped them now. `POST …/collection/{c}/import?timestamps=keep` keeps the times a document carries, and `solidb-restore` asks for it (a server without the option ignores it). Found by a dump → restore round trip between two servers, which now compares documents, edges, indexes, a vector index and a columnar collection.
- **Subqueries run per row are bounded together** (card #1198). Each subquery stayed under `SOLIDB_MAX_INTERMEDIATE_ROWS`, but nothing bounded what all of them returned: `FOR a IN 1..3000 LET inner = (FOR b IN 1..3000 RETURN [a, b]) RETURN inner` kept 9 million arrays and answered past its deadline. The rows all of a query's subqueries return are now summed and bounded at ten times the ceiling, and each subquery run checks the query's deadline.
- **`BM25(doc.field, q)` weighs words by the collection** (card #1199). The function scored against fixed estimates (1000 documents of 100 words, every word in a tenth of them), so a word in one document weighed the same as a word in all of them. It now reads the corpus of the document's collection (documents holding the field as a string, their mean length, each query word's document frequency) once per query; a string not read from a document keeps the estimates.
- **A vector index is whole again after a crash** (card #1200). Vector indexes are persisted on a throttle (and at a clean shutdown); after a crash or a `kill -9`, the copy on disk lacked its last window of inserts, deletes and updates, and was read back as it was for good: on 12,000 vectors with a fifth deleted and a tenth updated, recall@10 fell from 0.93 to 0.45. A start after an unclean shutdown, which already recounted the documents, now rebuilds every vector index from them (`Collection::rebuild_vector_indexes`), and logs how long it took.
- **The count of a sharded collection is the whole collection** (card #1181). `GET /_api/database/{db}/collection/{name}/count` on a sharded collection answered this node's own shards only, about two thirds of the collection on three nodes: every peer it asked for a shard's count refused the call (sent without the internal-call header, the cluster secret alone did not pass the auth middleware, and the user's token is not known to a peer), the shards no peer counted were skipped with a warning, and on any error the handler fell back to the local count. The peer calls are now internal (`X-Shard-Direct`), a physical shard is counted where it is asked for, and a shard no node can count fails the request with `503` instead of a wrong total. The collection stats had the same refused calls. The nightly fault pass found it; its five shard scenarios now end with no violation, and settle two to four times sooner.
- **Cluster endpoints on a node without a cluster answer 400** (card #1184). `POST /_api/cluster/rebalance`, `/_api/cluster/blob-rebalance`, `/_api/database/{db}/collection/{name}/repair`, and the cluster-internal `/_api/cluster/cleanup` and `/_api/cluster/reshard` (after their secret check), answered `500 Shard coordinator not available` on a single node; they answer `400 this node is not in cluster mode`. Found by a test that sends malformed bodies to every authenticated route and expects no 5xx.
- **Index keys follow SDBQL's order for every value** (card #1190). Key codec version 2 for hash, persistent, bloom and cuckoo indexes (`storage/codec.rs`): `-0.0` has the key of `0`; a number of magnitude 2^53 or more is its f64 rounded down plus the integer's remainder on two bytes, so two integers beyond 2^53 (snowflake ids) no longer share a key and a unique index no longer refuses the second; strings escape `00` and `01`, so a NUL no longer sorts a string before its prefix; arrays and objects are keyed element by element instead of by their JSON text, so `>= [9]` finds `[10]` and `[1]` equals `[1.0]`. Every other value keeps its key. At startup (`StorageEngine::initialize`), an index whose entries hold a value whose key changed is rebuilt; the others are only marked as version 2 (`codec` in the index metadata, absent meaning 1). Found by a property test of the codec against `compare_values` (`crates/solidb-sdbql/tests/properties.rs`), which now runs on every value. A count of an equality read from the index (`COLLECT WITH COUNT INTO`, `LENGTH(FOR … RETURN 1)`) still went through an f64 and counted the documents of `9007199254740992` for `== 9007199254740993`; it now looks the integer up as written, as the reads do (found by the nightly SDBQL differential test).
- **An equality through a `bloom` or `cuckoo` index finds its documents** (card #1177). `FILTER d.x == v` on a field with a Bloom or Cuckoo index on a document collection answered `[]` for every value written after the index was created (since the atomic write batches of February 2026): the lookup asked the filter whether the value could be there, and only index creation and rebuilds fed it. The filter is no longer consulted to rule a value out; the index answers from its entries, as a hash index does. Found by a seeded random write workload that checks every index against its documents (`tests/storage/index_workload_tests.rs`).
- **Weighted `HYBRID_SEARCH` on a Euclidean index ranks the nearest first** (card #1183). The vector leg's score on a Euclidean index is a distance, smaller nearer, and the weighted fusion normalized it as if larger were nearer: the furthest vector candidate took the whole vector weight and the order came out reversed (`far, mid, near`). It is now normalized the other way for a Euclidean index; cosine and dot-product indexes, and `fusion: "rrf"` (by rank), were right and are unchanged. Found by a test that recomputes the fusion from the two legs.
- **A vector index built over stored documents finds every one of them** (card #1220). Creating a vector index on a collection past 10,000 vectors builds its HNSW graph on every CPU, and a few nodes could end with no link from the rest of the graph (22 to 30 of 12,000 points in a test): no search reached them, so their documents were never returned. After the build, each level is now walked from the entry and every node not reached is linked from its nearest reached node.
- **A query of nested subqueries parses in linear memory** (card #1178). Each `FOR` and `FILTER` of a query was kept twice with a deep copy of its subquery, so the copies doubled at every level of nesting: a 1.2 KB query of nested `FOR … IN FOR … IN` took the parser past 4 GB. Subqueries are now shared, and the walks over a query read each clause once. Found by the `sdbql_parse` fuzz target.
- **A replica versions a replicated write at the time it was made** (card #1176). Card #998 had a replica record the versions of a peer's writes at their origin's time so that `AS OF` answers the same on every node, but the time sent was the instant the batch left: every write of a batch shared it, a node catching up after an outage dated hours of writes by their arrival, and two versions of one document in a batch took the same version key, the first one lost. Each write now carries its own time (the origin's log time, kept by every node that relays it). `HlcGenerator`, unused by the server, also stops handing out one timestamp twice under concurrent calls.
- **A float written over HTTP is kept to the last bit** (card #1176). JSON bodies were parsed without serde_json's `float_roundtrip`, which reads some floats one bit off: a document sent with `1.6433118438340684e+215` was stored as `1.6433118438340686e+215`. The same parser read back the values of a time-series column block that mixes kinds (kept as JSON text), so a sealed document could differ from its unsealed copy. Every JSON number is now read exactly. Found by a property test of column blocks.
- **A live query on a credential collection is refused when it is registered** (card #1184). A WebSocket `live_query` naming `_admins`, `_api_keys`, `_env` or another credential collection was accepted and announced `subscribed`, then failed at each run (nothing of the collection was sent: its changes were never subscribed and the query refused it); a `subscribe` to the same name was already refused. It is now refused at once, with the same error. Found by a test of every tier of protected collections on every path that takes a name (document API, SDBQL, import, truncate, WebSocket), beside a matrix of each route's required role.
- **Embeddings left pending by a restart are generated** (card #1186). A document waiting for its generated embedding is marked on disk, but the worker first reads an in-memory count of such marks, which a new process starts at zero: after any restart, clean or not, what was pending waited until some later write marked another document. Startup now counts the marks on disk. Clearing a mark an earlier process left also wrapped that count below zero (to 2^64 − 1), after which every worker tick walked every collection; it now stops at zero.
- **A query stops when its client goes away, and a long FILTER or LET stops at the time limit** (card #1189). A read sent to `/cursor` ran on for nobody after its HTTP client disconnected, until its 30 s timeout; it now stops at its next check (a write still runs to its end). And a `FILTER` or `LET` over millions of rows checked the time limit only when it had gone through all of them, so `FOR i IN 1..4000000 FILTER LENGTH(SHA256(TO_STRING(i))) == 1 RETURN i` ran seconds past it; both check it every 4,096 rows.
- **A query's own mistake answers 400, not 500** (card #1225). An unknown function, a missing bind variable, a wrong argument or a bound passed (`Range size 1999999999 exceeds maximum allowed size of 10000000`) answered `500 ExecutionError`, which a client reads as the server failing and may retry; it is `400 ExecutionError`. A 500 is now the server's own failure. An LLM provider failing behind `NL` queries or embeddings answers 503 (`Unavailable`), a thread that panicked there 500.
- **A peer no longer skips replication log entries after a node restarts** (card #1234). A reopened sync log cached its oldest 1,000 entries, and each new entry was appended after them: `2..=1000, N+1`. A pull was served from that cache as soon as its first entry followed the peer's cursor, so a peer reading that region (the slowest one: pruning keeps the log from its cursor) got entry 1000 then N+1, and its cursor moved past 1001..N for good. A pull now takes from the cache only the run that follows the cursor without a gap, and reads the rest from disk.
- **`solidb scripts push` creates the service it pushes to** (card #1233). Scripts pushed with the configuration `init` writes (service `default`) never answered: `404 Service 'default' not found`, until the service was created by hand. And `solidb scripts test` could not GET a script: its client sent `Content-Type: application/json` with no body, and the server answered 400.
- **The JS client keeps integers past 2^53 exact** (card #1233). It read a 64-bit integer as a Number (9007199254740993 came back as …992) and refused to send a BigInt. Such an integer now comes back as a BigInt, and a BigInt is sent as a 64-bit integer; smaller values are unchanged.
- **The PHP client's queries work with the msgpack extension** (card #1233). With ext-msgpack loaded, every query and explain was refused (`Deserialization failed: invalid type: unit value, expected a string`): the bind variables were sent as an object, which the extension packs with a nil key holding the class name. They are now sent as an array, and left out when there are none.
- **One set of cases replayed by every client SDK** (card #1233): `clients/conformance/cases.json` (CRUD, bind variables, 2,500-row queries, committed and rolled-back transactions, unique conflicts, 64-bit integers and floats, errors), run by the JS, Go, Python, Ruby and PHP clients in the nightly `clients` job.
- **A collection's count no longer drifts when it is truncated during writes** (card #1241). A truncate took no lock: a document written between its range delete and its count reset stayed while the count went to 0, one short for good (a shard copy truncated as it was adopted while its writes were already passed on to it; `faults shards` saw a count one below what the query returned). A truncate now waits for the writes holding keys of the collection and holds every key while it runs, and the batch inserts and replicated writes update the count before they release their keys.
- **A shard replica that restarts catches up** (card #1240). A replica back within the 10 s after which placement drops a node stayed a holder, and kept for good the documents and versions it had before: the writes it missed (answered 503 to the client, but stored on the primary) never reached it, a document deleted meanwhile stayed, and it was read from and could be promoted. A primary now refills each copy a write did not reach once it answers, every node refills its replica copies from their primary once per start, and a shard copy replaces older versions and drops deleted documents instead of only adding the missing ones. A rolling upgrade from 3.3.0 converges too: that release answered writes its replicas did not all take.
- **A cluster keeps a writer through a one-way partition** (card #1231). A node nobody could reach, though it reached the others, could get itself elected writer, and a writer nobody could reach kept its lease while no commit of it could reach a majority; the cluster went without a commit for as long as the partition lasted (45 s in `faults cluster`). Now a writer whose lease runs refuses candidates (its promise to itself used to lapse after 4 s), a node that still hears a live writer votes for no one else, a failed candidacy gives its term back (an isolated node's term no longer climbs and unseats the writer when the link returns), and a writer whose commit does not reach a majority within 5 s steps down for 8 s so another is elected.
- **A sharded cluster no longer loses acknowledged writes when a node restarts** (card #1239). A node took the published placement of a sharded collection before the collection itself had been replicated to it, and kept that table in memory only. After a restart it found none stored, worked out one alone (every shard on itself), and acknowledged writes no other node would look for. The table is now stored once its collection arrives, and a node of a cluster without a stored table waits for the placement authority's, refusing writes meanwhile, instead of guessing one. Clusters created with 3.3.0 or earlier may hold such unstored tables: upgrade one node at a time, and let each receive its table before the next.
- **`solidb update` verifies what it installs** (card #1232). Releases now publish each archive's SHA-256 (`<archive>.sha256`), and the updater compares the bytes it downloaded with it before unpacking anything: a different sum is refused with nothing installed. A release that publishes no sum (those before this one) is refused too, unless `SOLIDB_UPDATE_UNVERIFIED=1` is set.
- **`solidb update` no longer downgrades** (card #1187). It compared its version with the latest release's for equality only, so a build newer than the latest release (a build of `main`) was replaced by that older release. It now updates only to a newer version, fails when the release archive holds none of the binaries instead of reporting success, and reads `SOLIDB_UPDATE_URL` for another releases listing (a mirror).
- **An index built while writes run holds every document** (card #1230). A batch insert (an SDBQL `INSERT` over many rows, the driver's raw inserts) staged its index entries before taking its keys' locks, and the index build read the documents from a snapshot: a batch that read the index list before the new index was published and wrote after the snapshot was indexed by nobody, and a document updated or removed during the build could leave a stale entry. The build now waits for the writes under way when it publishes the index, then indexes the documents a thousand at a time under their keys' locks, from their current state; a batch checks under its locks that the index list it staged with still stands, and stages again if not. Found by `faults crash`, which now builds an index mid-write every cycle.
- **Running queries can be listed and stopped** (card #1228). `GET /_api/database/{db}/query/current` lists the queries running (over HTTP and the driver), and `DELETE /_api/database/{db}/query/{id}` stops a read at its next check (a write runs to its end: `409`). A driver query now stops when its connection closes, as an HTTP one does since #1189, and a query that stops takes its sub-queries on the other shard nodes with it. The RETURN projection, SORT keys and array subqueries now check for cancellation and the time limit every 4,096 rows, like FILTER and LET.
- **Index checks read every vector index and the columnar indexes** (card #1223). `POST …/index/{c}/check` now checks multivector indexes vector by vector and indexes generated from text by document (`awaiting_embedding` counts the documents whose text waits for the embedding worker), so `not_checked` is always empty. The new `POST …/columnar/{c}/indexes/check` compares each columnar index with the rows it covers: `covered` and `not_covered` rows (written after the last build, read in their blocks), `missing` and `stale` entries. Found by it: an update giving a text to a document without a vector left it unmarked, and the embedding worker never embedded it.
- **`FULLTEXT` scores are BM25 over the collection** (card #1222). The average length BM25 divides a field's length by was the average of the candidates scored, so it changed with the query: a two-word query mixing a word of short documents and a word of long ones ranked them otherwise than BM25, and a document's score for a word moved with the other words asked. It is now the field's average over the collection (exact up to 4,096 documents, the first 4,096 by key beyond), per field of the index, read again after a write.
- **A columnar SUM of integers is an integer, and columnar aggregates are exact** (cards #1229, #1188). `POST …/columnar/{c}/aggregate` added a column's values as plain floats: `SUM` of an `int64` column answered `45.0`, and a float total could differ in its last bits from the same `SUM` over rows. It now sums exactly, an integer total staying one (`45`), as `COLLECT … AGGREGATE` over rows does. With that, an ungrouped `FOR r IN <columnar> COLLECT AGGREGATE … RETURN …` is answered from the column store again (`SUM`, `AVG`, `COUNT()`, `COUNT` and `COUNT_DISTINCT` of a column without nulls, `MIN`/`MAX` of a float column): the fast path required something the parser never writes, and every such query read the rows.
- **A mistake in a `SORT` fails the query** (card #1191). A function that does not exist (`SORT NOPE(d.x)`) or a bind variable that was not sent sorted every row as null, and the query answered in storage order with success; a mutation fed by such a subquery (`FOR d IN (FOR x IN c SORT NOPE(x.n) RETURN x) UPDATE d …`) wrote every document. It now fails with the error, as in `FILTER` (#794) and `RETURN`, before anything after the sort runs. An error that is a fact about one row still sorts that row as null.

## [3.3.0](https://github.com/solisoft/solidb/compare/v3.2.0...v3.3.0) (2026-12-02)

### Added

- **Window frames** (card #1141). `OVER (ORDER BY k ROWS BETWEEN a AND b)` and `RANGE BETWEEN a AND b`, with `UNBOUNDED PRECEDING`, `n PRECEDING`, `CURRENT ROW`, `n FOLLOWING`, `UNBOUNDED FOLLOWING` (`ROWS n PRECEDING` for short): a 7-row moving average, or by time with `RANGE BETWEEN "7d" PRECEDING AND CURRENT ROW` on a date key, read as the rows come, without building an array. For `SUM`, `AVG`, `COUNT`, `MIN`, `MAX`, `FIRST_VALUE`, `LAST_VALUE` and `NTH_VALUE`; one pass per partition whatever the frame's width (sliding sums, a monotonic queue for `MIN` / `MAX`). `RANGE` with an offset needs one ORDER BY key, a number or a date; null keys are each other's peers; a frame that starts after it ends is a parse error. Without a frame nothing changes.
- **`APPROX_PERCENTILE(x, p)` and `APPROX_PERCENTILES(x, [p, …])` as COLLECT aggregates** (card #1142). A DDSketch per group, within 1 % of the value of the rank the array function reads, with at most 2 × 2048 counters however many rows the group has (`PERCENTILE` keeps every number); it merges by adding counts, so it runs in parallel scans, in `ROLLUP` / `CUBE` and on shards with the same answer. About as fast as `PERCENTILE` (31 ms over 1M rows): the gain is the bounded memory.
- **Thirteen more SDBQL functions** (cards #1143–#1146, #1064, #1065). `DEC_KEY(x)`: a text key that sorts as the decimal, so `SORT DEC_KEY(l.amount)` puts `"9.00"` before `"100.00"`. `TOP_K(arr, k, key?, "desc" | "asc")`: the k largest or smallest by a lambda or a path, ties in input order, sorting only the k kept. `SESSIONIZE(events, "30m", time_path?)`: sessions split by inactivity, `[{start, end, duration, count, events}]`. `NORMALIZE_PHONE(text, country?, format?)`, `IS_PHONE` and `PHONE_COUNTRY`, with libphonenumber's numbering plans (the `phonenumber` crate): `NORMALIZE_PHONE("06 12 34 56 78", "FR")` is `"+33612345678"`, Italy keeps its leading 0; the plans add about 2.5 MB to the binary. `JSON_PATCH` (RFC 6902, all or nothing), `MERGE_PATCH` (RFC 7386) and `RENAME_KEYS`. `UUIDV7_TIMESTAMP` and `ULID_TIMESTAMP` (creation time in ms, null for anything else). `SEMVER_COMPARE` (SemVer 2.0 precedence) and `SEMVER_SATISFIES` (npm ranges: `^`, `~`, comparators, `x`, hyphen ranges, `||`).
- **`DEC_` aggregates read decimals where they lie** (card #1148). In the typed and parallel scans the text is parsed in place, with no copy per row: `DEC_SUM` over 1M rows went from 38.6 to 30.1 ms (`SUM` 26 ms). The columnar and column-block folds still leave the `DEC_` aggregates to the row path.
- **Thirty-two SDBQL functions for application and analytics queries.** Exact decimals: `DEC_ABS`, `DEC_NEG`, `DEC_MIN` / `DEC_MAX` (the value as written, compared as a decimal: `MIN` on text puts `"100.00"` before `"9.00"`), `DEC_AVG(x, scale?, mode?)`, `DEC_FORMAT(x, decimals?, locale?, mode?)`, and `NUMBER_FORMAT` takes a decimal as text, formatted from its digits. Series (shape kept: numbers give numbers, `{t, v}` objects give the same objects): `MOVING_AVG(series, n | "7d", min_points?)`, `EMA(series, alpha | span)`, `PCT_CHANGE(series, periods?)` in percent, `CUMULATIVE_SUM` (decimals as text stay exact), `HISTOGRAM(values, count | [edges])`, `WIDTH_BUCKET(v, low, high, count)` as SQL defines it, `PERCENTILES(arr, [50, 95, 99])` from one sort. Everyday helpers: `SAFE_DIV(a, b, fallback?)` (unlike `/`, null is not read as 0), `COALESCE_EMPTY` (skips blank strings, `[]`, `{}`), `BLANK_TO_NULL`, `COMPACT(arr | obj, recursive?)`, `FLATTEN_OBJECT` / `UNFLATTEN_OBJECT(obj, sep?)`. Arrays: `SLIDING_WINDOW(arr, size, step?)`, `SUM_BY(arr, x -> expr | "path")`, `PARTITION(arr, x -> pred)` → `{pass, fail}` (`PARTITION BY` in `OVER` is unchanged), `SCAN(arr, (acc, x) -> expr, init)`. Business dates: `DATE_OVERLAPS` (half-open, a null end is open), `DATE_BUSINESS_DAYS` / `DATE_ADD_BUSINESS_DAYS` (holidays, timezone, weekend days), `DATE_AGE` → `{years, months, days}`. Network: `IS_IP(str, version?)`, `IS_IPV6`, `CIDR_CONTAINS(cidr | [cidrs], ip)` (IPv4 networks hold IPv4-mapped IPv6 addresses). New `COLLECT … AGGREGATE` functions: `DEC_SUM_IF(x, cond)`, `DEC_MIN`, `DEC_MAX`, `DEC_AVG(x, scale?, mode?)`, `PERCENTILES(x, [50, 95, 99])` and `OBJECT_AGG(key, value)` (null keys skipped, the latest row wins); all merge exactly in parallel scans and `ROLLUP` / `CUBE`, the `DEC_` ones are sent by shards, and a value that is not a decimal fails the query.

## [3.2.0](https://github.com/solisoft/solidb/compare/v3.1.2...v3.2.0) (2026-12-01)

### ⚠ BREAKING CHANGES

- **Removed the unused `src/ai/` contribution/agent/marketplace/validation subsystem.** Drops ~6,180 lines of unused code (9,925 lines deleted across 34 files), its HTTP endpoints (`/ai/contributions`, `/ai/tasks`, `/ai/agents`, `/ai/marketplace`, `/ai/learning`, `/ai/recovery`, `/_api/ai/validate`), the background `RecoveryWorker` spawned on server boot, Lua `solidb.ai` bindings, and `SOLIDB_ENABLE_AI_VALIDATION`. `POST /_api/database/{db}/ai/generate` (generic LLM generation with semantic cache) stays untouched in `src/server/handlers/ai.rs`.

### Added

- **Ordered, bounded aggregates in COLLECT** (card #1136). `ARRAY_AGG(expr ORDER BY k [DESC], … LIMIT n)` (also `COLLECT_LIST` / `PUSH`, of which `ARRAY_AGG` is a new name) keeps a group's first `n` values in key order, and `STRING_AGG(expr, sep ORDER BY k)` joins them in that order: "the three latest payments of each customer" without `INTO`, which keeps every row, nor a window. A group holds about `2n` values whatever its size; equal keys keep row order; the answer is the same in parallel and in `ROLLUP` / `CUBE` subtotals.
- **Exact decimals for money** (card #1139). `DEC_ADD`, `DEC_SUB`, `DEC_MUL`, `DEC_DIV(a, b, scale, mode?)`, `DEC_ROUND(a, scale, mode?)`, `DEC_CMP`, `DEC_SUM` and `DEC_SPLIT` compute on decimals written as text (`"19.90"`) or integers, exactly, with up to 28 significant digits, and return text: `DEC_ADD("0.1", "0.2")` is `"0.3"`, and `DEC_SPLIT("10", 3)` is `["3.33", "3.33", "3.34"]`, parts that add up to the amount. Rounding defaults to `half_even` (banker's); `half_up`, `half_down`, `up`, `down`, `ceil` and `floor` are the others. A float argument is refused, and an operation that needs more digits is an error, never a silent rounding. `DEC_SUM(expr)` is also a `COLLECT … AGGREGATE`, exact in parallel, in `ROLLUP` / `CUBE` subtotals and across shards; a value that is not a decimal fails the query.
- **Five SDBQL functions for everyday queries** (cards #1133–#1138). `GREATEST(a, b, …)` / `LEAST(a, b, …)`: any number of values of any type, nulls skipped, in the type order of `SORT` (dates as ISO text compare as dates), the value returned unchanged. `REGEX_EXTRACT(str, pattern, group?, ci?)`: one group, by number or name, of the first match (`"0042"` from `"INV-2024-0042"`). `HAS(doc, "address.city")` (or `["address", "city"]`) follows a path as `GET` does and tells a missing key from a null one; a top-level key that holds a dot is still found first. `DISTINCT_BY(arr, "path" | x -> key)`: the first item of each key, in order. `DURATION("P1DT2H" | "1h30m")`: milliseconds, for storing and comparing delays and for `DATE_ADD(date, ms, "ms")`; months and years are refused.
- **Zones: data kept near its users** (card #1130). `--zone <name>` (or `SOLIDB_ZONE`) says where a node is; a collection created with `"zones": {"field": "country", "map": {"FR": "eu", "US": "us"}, "default": "eu"}` keeps each document on the nodes of its value's zone. Its shards are split evenly between the zones and placed, by every placement change, on that zone's nodes only; a document's key starts with its value (`FR:…`, made so when no key is given), and a change of the field to another zone's value is refused. The `faults zones` mode checks it on five processes (two zones and a witness): the data files of each node hold no other zone's document, and losing a whole zone leaves the other writing.
- **Aggregates for what `INTO g` was needed for.** `COLLECT … AGGREGATE` takes `ARG_MAX(value, by)` / `MAX_BY` and `ARG_MIN(value, by)` / `MIN_BY` (the value of the row with the extreme `by`; a null `by` skipped, of equal `by` the earliest row), the conditional `COUNT_IF(cond)`, `SUM_IF`, `AVG_IF`, `MIN_IF`, `MAX_IF` and `COUNT_DISTINCT_IF(expr, cond)` (the aggregate of the rows whose `cond` is truthy; `COUNT_DISTINCT_IF` does not count the others as a null value, as `COUNT_DISTINCT(cond ? x : null)` does), `ANY_VALUE(expr)` (the first value that is not null), `FIRST(expr)` / `LAST(expr)` (the group's first / last row, null included), `BOOL_AND(expr)` / `EVERY` and `BOOL_OR(expr)` (truthiness of the values that are not null; null for none) and `STRING_AGG(expr[, separator[, distinct]])` / `GROUP_CONCAT` (text of the values that are not null in row order, `","` by default; null for none). Each keeps one value per group (`STRING_AGG` its texts), merges exactly, so a scan read on several threads, a `ROLLUP` / `CUBE` subtotal and a shard's partial result give the one-pass answer (a subtotal of `FIRST`, `LAST` or `STRING_AGG` follows the rows' order, not its groups'), and all but `COUNT_DISTINCT_IF` and `STRING_AGG` are sent by shards. The functions of two arguments are parsed as the array of both (`[value, by]`), read on every row: they decode the fields they read instead of taking the typed read of the stored bytes, so they run on one thread. The column blocks of a time series fold rows by series then time, so `FIRST`, `LAST`, `ANY_VALUE`, `STRING_AGG`, `ARG_MIN` and `ARG_MAX` are read from the documents there; the columnar fold leaves all of them to the rows. A wrong number of arguments is a parse error (`The aggregate ARG_MAX takes two arguments`).

### Changed

- **No longer published to crates.io.** Since the eight-crate split the server depends on workspace crates that are not published; every crate is now `publish = false`, and the CI `publish` job is gone. A release ships the GitHub release, the binaries and the Docker image; `cargo install solidb` stays at 3.1.2.
- **Engine split into an eight-crate acyclic Cargo workspace.** Extracted `crates/solidb-types`, `crates/solidb-kv` (encapsulating `solistore` and optional `engine-rocksdb`), `crates/solidb-sql`, `crates/solidb-cli` (isolating nine CLI/TUI-only crates from the server manifest), `crates/solidb-storage`, `crates/solidb-cluster`, and `crates/solidb-sdbql` beneath the root `solidb` crate. Eliminated all 17 cross-layer module dependency cycles while keeping root re-exports intact and hot-path release performance flat.
- **Centralized SDBQL fast-path guards and `CollectionCaps` bitflags.** All six SDBQL execution shortcuts (`raw_scan`, `index_count`, `index_sort`, `scan_collect`, `scan_remove`, `block_scan`) now share one allowlist (`guards.rs`) so new `FOR` or `Query` modifiers automatically bypass shortcuts unless opted in. Write-side capability checks (`holds_documents_only`, `raw_write_ready`) now read one `CollectionCaps(u32)` mask (`caps.rs`) from the cached `IndexMetaSnapshot`, eliminating repeated KV index scans per batch.
- **Build dependencies trimmed and integration tests consolidated.** Dropped the unused `sanitizer` dependency (18 transitive crates), gated `image`, `cookie`, and `time` behind `--features lua`, consolidated 145 standalone integration test files into 9 thematic harnesses (active test binaries cut from ~159 to 21), and updated dependencies with patched or unyanked releases.

### Fixed

- **A shard's documents stay on its nodes.** An update, replace or delete on a shard's primary went into the sync log, which every node stored and relayed although none applied it, and a full sync sent every shard's documents to the node asking. Neither happens any more: a shard's copies get its writes from its primary, and a node that holds a shard gets its documents from the placement's copy.
- **The driver reads and writes sharded collections through their shards.** A query sent with the MessagePack driver read only the node's own (empty) copy of a sharded collection, and its writes stayed there and went to every node through the sync log. Queries now go through the shards, as on `/cursor`; a document command (insert, update, delete) on a sharded collection is refused with a message to use a query.
- **Nodes agree on a document two of them wrote at once.** Two nodes replacing the same document at the same moment, outside a transaction, could each keep the other's version, and the cluster then disagreed for good: each node applied the peers' writes in the order they arrived. A peer's version now replaces the stored one only if it is newer by `_updated_at`, then `_rev`, and a write is stamped after the version it replaces, so every node ends with the same version (card #1078).
- **A transaction no longer loses its writes to a sharded collection.** A write to a sharded collection inside a transaction (SDBQL `INSERT`/`UPDATE`/`REPLACE`/`UPSERT`/`REMOVE`, or the transactional document API) was staged into the collection itself, where no read looks, and the commit answered "committed". It is refused now (501) and the transaction stays open. A transaction's query at read committed reads a sharded collection from its shards (it read as empty); at repeatable read and serializable that read is refused, as documented.
- **A peer applies a transaction whole.** A transaction committed on one node reached the others as separate writes, applied collection by collection: a reader on a peer could see a transfer's accounts debited before its ledger line (observed: 2 reads in 8,745 on a 3-node cluster). A commit of several writes is now logged behind a `TransactionBegin` entry, a pull never ends inside it, and the peer writes it in one storage write (0 reads in 10,357 after). Collections with foreign keys, counter fields, blobs or time series keep the write-by-write path. Upgrade every node before committing on the new build: an older node cannot decode the new entry.
- **Transactions run on one node of a cluster, the writer.** Two `serializable` transactions over the same document through two nodes both committed, and one update was lost: each was checked against its own node's data. Every transaction now runs on the writer, a node elected by a majority of the cluster that holds a lease the others renew: another node passes each transaction request on to it as the caller (HTTP and the native driver alike), so a transaction id is valid on any node, and answers the commit once its writes are back there. The begin response names the writer in `node`. A live writer keeps its place; when it is lost or paused, another takes over a few seconds later (`faults cluster`: 4 s after a crash, 9 s after a pause), once its lease has run out everywhere, and applies what the nodes that elected it had received before it takes a write. Meanwhile, and on a node that has just started, transaction requests answer 503. A commit is answered once a majority holds it (504 past 5 s: its outcome is open), and the next writer sets aside, everywhere, the commits no majority had; the old writer reads their documents back from it (card #1086) (`faults cluster`: a node restarting took itself for alone and ran transactions on its stale data, a returning writer took the place back before catching up, and a writer paused for 45 s carried on beside the one elected meanwhile; cards #1079–#1081). Writes outside a transaction are still taken by any node.
- **A unique index holds across a cluster.** Two nodes could each insert the same unique value, and every node then held both documents. A value is now also claimed on the writer node, which refuses one held by another document there or claimed through another node in the last minute. A node that cannot reach the writer, or knows none yet, refuses such writes with 503.
- **A write survives the loss of the node that took it.** A node pulled each node's writes from that node only: a write that had reached one survivor and not another never reached the second once its node was gone, and the two disagreed for good. Each node now keeps the writes of the others it applied in its replication log and serves them; a peer takes one only when it is the next it lacks from that origin, so a copy that starts late never hides a gap (card #1083). `SOLIDB_RELAY_REPLICATION=0` turns it off. A node's own entries are numbered apart from their place in its log.
- **A paused node no longer stalls replication.** Nodes pull their peers together and waited for the slowest: a node paused (a VM suspended, a stalled disk) accepts connections and never answers, so every pull and every commit waiting for a majority waited for its timeouts, and a writer replaced after a pause left the cluster without commits for 40 s. Each connection and page of a pull now has a budget, a peer that stalls or stops sending heartbeats is left out for a while, and a candidate whose vote was split stands again at once (card #1088).
- **A node taken for dead keeps replicating.** It was dropped from the replication peers: a node paused for 45 s took the other two for dead when it woke and stopped pulling from them, as they had stopped pulling from it, and the cluster split for good. It stays a peer now and is pulled again when it answers; only the remove-node API drops it.
- **A node rebuilt after losing its data directory is replicated again.** Started empty under the same node id, its new log numbered from 1, and its peers, which had applied its old log much further, skipped every new entry as already seen. A new log now numbers from the clock in microseconds, above any log the node had before (card #1082). Such a node, started with peers, refuses client writes with 503 until its first full sync is done: before, a unique index arrived after its collection's documents, and a value written meanwhile was not checked.
- **Document counts survive a write during a clean shutdown.** The shutdown wrote the counts, marked them as trustworthy, and exited while the server could still apply a write (a replicated batch, a request in flight): the next start trusted a count without it (`COLLECTION_COUNT` a few documents short after a rolling restart). A count that changes once the shutdown has begun now clears the mark, and the next start recounts (card #1084).
- **Sharded collections keep their replicas, through failures and placement changes** (cards #1091–#1096, found by `faults shards`). A single-document write reached the shard's primary only: replicas fell behind for good and reads returned missing or stale documents, with no failure at all. Each node kept and changed its own shard table, so a promotion or a rebalance made on one node routed writes differently from the others; a rebalance moved no data; remove-node gave shards to nodes without their documents. Now every write is answered once every copy of its shard has it (503 while a copy is unreachable, until the writer node drops it). The writer node alone decides placement: tables carry a version, every node takes the newest, a new copy receives the writes before it is filled from the primary and only then counts, and a primary that stops answering is replaced by a replica about ten seconds later. A change of `numShards` moves every document to its new shard with the collection's writes refused meanwhile; it is no longer capped to the node count (8 asked on 3 nodes gave 3), and a `replicationFactor` above it is refused with 400. A query over a sharded collection read only the first 1,000 rows of each shard held on another node: a scan of 30,000 documents returned 22,000.
- **Replication pulls 80 ms sooner.** A replication frame was written as a header then a body; Nagle's algorithm held the body until the peer's delayed acknowledgement, 40 ms each way on every pull. A frame is one write now.

## [3.1.2](https://github.com/solisoft/solidb/compare/v3.1.1...v3.1.2) (2026-11-29)

### Performance

- **Deleting a file no longer compacts its collection inside the request.** `DELETE /_api/database/{db}/document/{collection}/{key}` on a `blob` collection called a compaction of the whole collection before answering, and on solistore a compaction starts by flushing the memtable that every collection shares: a deleted file of 1 KB took 70 ms on tmpfs (0.2 ms for a document), about 800 ms in an application. The blob's chunks are deleted by the delete itself, as before; the space comes back with background compaction, or at once with `PUT /_api/database/{db}/collection/{name}/compact`. The driver's delete never compacted.

## [3.1.1](https://github.com/solisoft/solidb/compare/v3.1.0...v3.1.1) (2026-11-28)

### Security

- **Dependencies with RustSec advisories are bumped.** `quick-xml` 0.38 → 0.41 under `phonenumber` (RUSTSEC-2026-0194 / -0195: a quadratic duplicate-attribute scan and an unbounded namespace allocation), and, in the fuzz, faults and benchmark lockfiles, `url`, `rustls`, `rustls-webpki`, `quinn-proto`, `zstd` and others. Semver-compatible `cargo update -p`, no code change. A daily GitHub Action (`.github/workflows/audit.yml`) now runs `cargo audit --deny warnings` on every lockfile and opens an issue when one fails.

## [3.1.0](https://github.com/solisoft/solidb/compare/v3.0.0...v3.1.0) (2026-11-25)

### Added

- **`EXPLAIN` is a statement.** `EXPLAIN FOR u IN users FILTER u.email == @e RETURN u` returns one row, the same plan object as `POST /_api/database/{db}/explain` with `analyze: false`: collections, filters, sort, limit, timings, `documents_scanned`, `documents_returned`, `warnings`, and `plan_only: true`. Nothing is read for its values and nothing is written, so a plan of an `INSERT`, `UPDATE`, `REPLACE`, `REMOVE` or `UPSERT` leaves the data alone. `EXPLAIN ANALYZE` of a read runs the query and returns the plan with timings, not the rows (`plan_only` is absent). `EXPLAIN ANALYZE` of a write runs the writes once and returns the plan, not the rows the write would have returned; the cursor's `inserted` / `updated` / `deleted` are the real counts, timings are zero, and `warnings` starts with the reason (measuring the steps would run the writes a second time). The HTTP explain endpoint is unchanged and still does not itself apply mutations. `warnings` also names a `QUALIFY`, a `SAMPLE` or a `ROLLUP` / `CUBE` when the query has one. `EXPLAIN` opens a statement: anywhere else (a subquery, a CTE, a set-operation operand, inside parentheses before `UNION`) it is a parse error, and so is an `EXPLAIN` of `CREATE STREAM` or of a materialized-view statement.

- **`QUALIFY` filters on window functions.** After the body and before `SORT`: `FOR e IN emp QUALIFY ROW_NUMBER() OVER (PARTITION BY e.dept ORDER BY e.salary DESC) <= 3 RETURN e` keeps the three highest salaries of each department. The window calls in `QUALIFY`, and every window call in `RETURN`, are numbered on the rows the body produced, before the predicate and before `SORT`, so a number repeated in `RETURN` is the number from before the filter (the lowest a `ROW_NUMBER() > 1` can return is 2). The same `OVER` call written again, including in a later `LET`, is computed once. A window `LET` in the body is computed while the body runs and `QUALIFY` can read it. A different window call that appears only in a `LET` after `LIMIT` is numbered on the rows that survived `QUALIFY` and `SORT`. A query with no `QUALIFY` still numbers its `RETURN` windows after `SORT`, as before. An error in the predicate fails the query. `SORT` written before `QUALIFY`, or a second `QUALIFY`, is a parse error. A `QUALIFY` with no window function is still applied, and the shortcuts that would have skipped it (a raw scan, an index sort, a count from an index) step aside.

- **`COLLECT … ROLLUP` and `COLLECT … CUBE`, and `GROUPING()`.** The keyword follows the group variables and precedes `INTO`, `WITH COUNT INTO`, `AGGREGATE` and `OPTIONS`; the two are mutually exclusive (`ROLLUP and CUBE each appear once, after the group variables, and not together`). `ROLLUP` adds one row per prefix: the detail groups, then each trailing variable rolled up in turn, then a grand total. `CUBE` adds a row for every subset. On a rolled-up row the variable is JSON `null`; `GROUPING(country)` is 1 when `country` was rolled up and 0 when it is a real key, including on an ordinary `COLLECT` (always 0). Rows come back with detail groups first and the grand total last (by that mask, then by the usual key order, and a null sorts below every value). An empty input with group variables yields no rows, grand total included. More than 31 group variables is an error, even over no rows. `GROUPING` names a group variable (`GROUPING(country)`, not `GROUPING(o.country)`); anywhere but the rows of a `COLLECT` it is an error, in a `FILTER` too, and so is a name that variable list does not have. Aggregates are merged into each super-group, `COLLECT_LIST`, `UNIQUE` and `SORTED_UNIQUE` included: a subtotal's list is its detail groups' lists one after the other, not the rows in arrival order (rows A1, B1, A2 give A1, A2, B1). `INTO` members of a subtotal are the member rows of its detail groups concatenated, in the order those groups were created, so a wide `INTO` multiplies memory. Shards send their detail groups and the extra rows are built after the merge. A `ROLLUP` or `CUBE` with group variables is not answered by a count read from an index.

- **`SAMPLE` on `FOR`.** `FOR d IN events SAMPLE 100 RETURN d` keeps at most 100 distinct rows, chosen uniformly; `FOR d IN events SAMPLE 1 PERCENT` keeps each row with probability 1/100 and preserves scan order. The count form does not preserve scan order, except when the count is at least the size of the source, which returns every row in scan order. `0`, `0 PERCENT` and a following `FILTER` on an empty sample return nothing; `100 PERCENT` returns every row. A negative count, a fractional count (`1.5`; `1.0` is 1) or a percent outside 0 to 100 fails the query. The count and the percent may be bind variables. The sample is of the source, before `FILTER`, `SORT` and `LIMIT`, and of each outer row of a nested `FOR`, for a collection, an array or a range. The whole source is read; the sample only bounds what the later clauses see. A query that samples does not take the raw or index shortcuts that would have returned the source unsampled, is never cached, and a subquery that samples is drawn again for each outer row. A write with `SAMPLE` or `QUALIFY` sent to `/cursor` with `X-Transaction-ID` is refused: send it to `/transaction/{id}/query`.

## [3.0.0](https://github.com/solisoft/solidb/compare/v2.16.0...v3.0.0) (2026-11-24)

SoliDB 3.0 runs on solistore alone, and Lua is a build option. The release
binaries and the Docker image have neither RocksDB nor Lua: 54.8 MB
instead of 66.3 for RocksDB alone (faithful release build), 4.7 MB less
again for Lua, and a build without RocksDB's C++.

### ⚠ BREAKING CHANGES

- **RocksDB is no longer built in (card #992).** It is the Cargo feature `engine-rocksdb`, off by default. A 3.0 server refuses a RocksDB data directory and changes nothing in it. **Before upgrading, stop the 2.x server and run `solidb-migrate-engine <data-dir>` from the 2.16 archive**, which converts the directory to solistore in place (see the storage engine page); the 3.0 archives no longer ship the tool, which needs both engines. A directory that cannot be migrated yet can be served by a 3.0 built with `--features engine-rocksdb`. A build with neither engine now stops with a clear error.

- **Lua is an optional feature, off by default.** The Lua runtime (custom script endpoints, services, WebSocket scripts, Lua triggers and jobs, the Lua REPL, `solidb scripts test`) is the Cargo feature `lua`; the published binaries and Docker image are built without it. **An instance that runs scripts must be built with `cargo build --release --features lua` before it upgrades.** Without it, scripts are stored, listed and replicated as before, and running one answers 501, as with `--no-lua`. The server binary is 4.7 MB smaller (80.3 against 85.0 MiB). mlua 0.11 → 0.12.

## [2.16.0](https://github.com/solisoft/solidb/compare/v2.15.0...v2.16.0) (2026-11-23)

Multivector indexes searched by MaxSim (ColBERT, ColPali), vector search by
text, and scalar quantization that saves memory inside the HNSW graph
(product and binary quantization withdrawn). Parquet and Arrow import.
Versioned collections can be restored to an instant, name instants, keep
their history through a truncate and in their shards, and replicate their
versioning; `SYSTEM_TIME AS OF` no longer answers with today's documents.

### Added

- **Restore a versioned collection to an instant.** `POST …/collection/{name}/restore` with `{"as_of": …}` or `{"tag": "v1"}`, and optionally `{"keys": [...]}`: every document that differs from its version then is written again, every one that did not exist then is removed, every one removed since comes back. These are ordinary writes, versioned and replicated, so a restore is undone by restoring to an instant before it. Answers how many documents were restored and removed.

- **Named instants of a versioned collection.** `POST …/collection/{name}/version-tags {"name": "v1"}` names now (or `"as_of"`), `GET` lists them, `DELETE …/version-tags/v1` removes one. `SYSTEM_TIME AS OF VERSION_TAG("orders", "v1")` and `DOC_AS_OF(…, VERSION_TAG(…))` read the collection as it was then, to the microsecond; an instant may now also be written `{"micros": n}`. The version of each document in effect at a named instant is kept past `SOLIDB_MAX_VERSIONS`. Names are replicated and carried by a full sync.

- **Multivector search (ColBERT, ColPali).** A vector index created with `"multivector": true` reads a field holding a list of vectors (one a token, or a page-image patch), each a node of the graph. `VECTOR_SEARCH(coll, idx, [[…], […]], k)` (or `"vectors"` in `POST …/search`) finds each query vector's nearest nodes, then scores the documents they belong to exactly by MaxSim, the sum over the query vectors of the best score among the document's vectors, as LanceDB does. A document's vectors are replaced whole when it is written and removed with it; a filter applies as with one vector. On 1,500 documents of 6 to 18 token vectors, the top 10 by MaxSim are found at recall ≥ 0.95 against an exhaustive MaxSim. A multivector index takes no `embedding_source` and no text query. Indexes are saved with the whole config in V6; V5 indexes read as before.

- **Vector search by text.** `VECTOR_SEARCH("docs", "idx", "cheap flights", 10)` embeds the text with the provider and model that embed the index's documents (`embedding_provider`, OpenAI when unset, and `embedding_model`), so the query and the documents are comparable, then searches as with a vector. `HYBRID_SEARCH(…, null, "cheap flights")` embeds its text query itself; `POST …/vector/{collection}/{index}/search` takes `{"text": …}` in place of `vector`. A text already embedded is not sent to the provider again (the last 1,024 kept). An index whose vectors come from elsewhere (no `embedding_source` nor provider) refuses a text, as does a provider that answers in another dimension.

- **Import Parquet and Arrow.** `POST …/collection/{name}/import` reads a Parquet file or an Arrow IPC stream or file, told by its first bytes or by `?format=parquet|arrow`: one document a row, a null left out, a list (fixed-size or not) as an array, so an exported embedding comes back as a vector, a struct as an object, a timestamp as its ISO-8601 text. The upload is kept in a temporary file and read by record batches, with the same modes and checks as a JSON lines import. What SoliDB exports comes back as the same documents: a column of values of several kinds is now marked in the export (`solidb:json` field metadata) and read back as those values.

- **Version history of a sharded collection.** A versioned sharded collection keeps its history in its shards: each node gives the shards it holds the collection's versioning, when it changes and when a shard is created there. `SYSTEM_TIME AS OF` gathers each shard's history; `DOC_AS_OF`, `DOC_HISTORY` and `SNAPSHOT_DIFF` ask every shard, so a document that moved between shards keeps its whole history. A sharded collection that is not versioned refuses a historical read. Restore and named instants are not available on sharded collections yet.

### Changed

- **Enabling versioning records the collection as it stands.** History started at the first write after versioning was turned on, so a document written before and never since was missing from `AS OF` reads, even at the current instant. Enabling it now writes a baseline version of every document, and a tombstone for each one deleted while versioning was off. History starts at that instant: `AS OF` an earlier one finds nothing. On a large collection this work is done by the request that enables it.

- **Truncating a versioned collection keeps its history.** Its history was wiped with its documents; each document now gets a delete tombstone instead, so `AS OF` an instant before the truncate still finds it and a restore brings it back. Unversioned collections truncate as before.

- **Vector indexes are saved in a new format (V6)**, which holds a quantized graph's codes. Indexes saved by 2.15 are read; one quantized before (its codes kept beside an f32 graph) is converted when it is loaded.

### Fixed

- **`SYSTEM_TIME AS OF` no longer answers with today's documents.** The simplest historical query, `FOR d IN c SYSTEM_TIME AS OF @t RETURN d` (with or without `LIMIT`), took a shortcut that ignored the clause on any collection; so did a sharded collection and a columnar one. `VALID_TIME` was ignored the same way on those. A columnar collection, which keeps no history, now refuses `SYSTEM_TIME`.

- **Scalar quantization saves memory, and is applied at creation.** Past the 10,000 vectors at which an index builds its HNSW graph, `quantization: "scalar"` had no effect: the graph searched its f32 vectors, the byte codes were kept beside them for a search that never ran, so memory grew while the statistics reported 4× less; and asking for it at creation only stored the setting. The graph now keeps one byte a dimension and no f32 copy (a quarter of the memory), and searches re-score 4 candidates a result against the documents' vectors, at the same recall as f32. An index created quantized is quantized at creation, so every node builds the same one. On 1,000,000 vectors of 768 dimensions: server memory 10.95 → 8.38 GiB, 385 searches a second against f32's 860 at `ef` 100 (2,081 against 3,350 at eight clients), same recall. Product quantization (`"pq"`, 16× less vector memory) and binary quantization (one bit a dimension) were tried in this release and are refused: binary kept 0.54 of the true neighbours at 1M vectors; PQ held 8.10 GiB where scalar holds 8.38, since the documents keep their own copy of each vector, at a third of scalar's speed. Quantizing copies only the sample it trains on, so a large index no longer runs out of memory doing it.

- **Version history is capped on every write path.** A transaction, and `insert_batch` writing a key deleted before, added versions past `SOLIDB_MAX_VERSIONS` without pruning them: one transaction rewriting a document 120 times kept 121 versions.

- **Versioning is replicated.** Turning versioning on or off stayed on the node it was set on: a replica kept no history, or one stamped with its own apply time, so `AS OF` depended on the node that answered. The setting is now replicated and carried by a full sync, and a replica records a replicated write at its origin's time.

- **`FOR d IN c SORT d._key` returns the documents of a sharded collection.** Sorting by `_key` or `_id` without a `LIMIT` read the primary-key index of the local collection, which holds none of a sharded collection's documents: the query returned nothing.

## [2.15.0](https://github.com/solisoft/solidb/compare/v2.14.0...v2.15.0) (2026-11-18)

Columnar collections take tags (their rows as they were, read and restored),
branches (a collection that starts from a tag's rows without copying them)
and shards across a cluster, with aggregations computed on each shard.
Collections export as Parquet and Arrow. Vector search finds the true
nearest neighbours on clustered data, follows a filter inside the graph,
builds its index on every core and keeps each vector once. A new data
directory is created on solistore.

### Added

- **Sharded columnar collections.** `POST …/columnar` with `num_shards`, `shard_key` (a column) and `replication_factor` splits a columnar collection across the nodes of a cluster: a row goes to the shard its key hashes to, each shard (`{name}_s{n}`, a columnar collection) on the nodes of its assignment. The node an insert reaches checks the rows, gives them their ids and writes every copy of their shard, here or over HTTP; SDBQL answers as one collection would: a `COLLECT` of `COUNT`, `SUM`, `AVG`, `MIN` and `MAX` is computed on each shard and only its groups travel (their exact sums merged), any other query reads every shard's rows; a drop takes the shards with it. How the collection is split is replicated with its creation, so every node reads and writes it. Deletes, truncate, column changes, indexes, retention, compaction, tags and branches are refused on it for now.

- **Collections exported as Parquet and Arrow.** `GET …/collection/{name}/export?format=parquet` (one zstd-compressed file) or `?format=arrow` (an Arrow IPC stream), and `GET …/columnar/{c}/export?format=…`, for the tools that read training data that way: pyarrow, pandas, Polars, DuckDB, LanceDB. A document collection's columns are found by reading it once (`_key` first, numbers as `int64` / `float64`, a field of a vector index as a fixed-size list of `float32`, the server's instants as timestamps, anything of several kinds as its JSON text), then written by batches of 8,192: nothing holds the whole export. A columnar collection is written from its blocks with its schema, its `timestamp` columns as timestamps. Behind the `export-arrow` Cargo feature, on by default (the `arrow` and `parquet` crates).

- **Tags of a columnar collection.** `POST …/columnar/{c}/tags {"tag": "q3"}` names the collection's rows as they are; `FOR r IN c OPTIONS {tag: "q3"}` reads them later as they were, whatever was inserted, deleted, compacted, pruned or changed in the schema since; `POST …/tags/q3/restore` (Admin) makes them the collection's rows again, and `DELETE …/tags/q3` (Admin) frees what only that tag kept. Blocks are never changed in place, so taking a tag copies nothing but the rows not yet sealed into a block; a write that replaces or removes a block a tag names keeps a copy first (`col_kept:`). Local to the node: not replicated, not dumped; a restore is refused while the node replicates. A **branch** (`POST …/columnar/{c}/branches {"branch": "trial", "from": "q3"}`, or from a tag taken for it) is a columnar collection that starts with a tag's rows, read in place, and writes its own: a block it rewrites becomes its copy (`col_detached:` marks the parent's as no longer read), the parent and the branch never see each other's writes. A collection with branches, and a tag a branch reads, cannot be dropped; a branch's writes are not replicated.

### Changed

- **A new data directory is created on solistore.** Through 2.13.0 it was created on RocksDB unless `SOLIDB_ENGINE=solistore` said otherwise; now it is solistore unless `SOLIDB_ENGINE=rocksdb` says otherwise. Nothing changes for a directory that holds data: it is opened with the engine recorded in its `ENGINE` file (RocksDB, for one from before that file), and upgrading converts nothing. To move a RocksDB directory, stop the server and run `solidb-migrate-engine <data-dir>`, as before. The server's start-up log now names the engine (`Storage engine initialized: solistore`). Building from source, the `engine-solistore` feature is on by default; `cargo build --no-default-features` gives a binary with RocksDB alone, whose new directories are RocksDB's. See RocksDB & solistore.

### Fixed

- **Vector indexes build 6.7× faster and search 2.5 to 4× faster.** The HNSW graph kept its nodes, links and vectors in maps keyed by document key: every distance hashed a string, every link was a cloned string, every search allocated a set of them. Nodes are now numbered, vectors sit in one contiguous array (normalised once for cosine), the visited set is reused, and a whole index is built on as many threads as the process may use. On 300,000 vectors of 128 dimensions (4 cores): build 652 s → 97.5 s (pgvector: 24 s), top-10 searches at `ef` 40 1,557 → 5,529 a second at one client and 10,358 → 30,257 at eight (pgvector: 2,168 and 10,957), filtered searches 297 → 965 (pgvector: 1,039); recall unchanged or better. Indexes saved by earlier versions are read and renumbered at load; the new format is saved behind a marker of its own.

- **Vector search finds the nearest neighbours on clustered data.** The HNSW graph linked each new vector to its M nearest only. On clustered vectors, which is what embeddings are, every link stayed inside its cluster, the graph fell apart into islands, and a search that entered the wrong one never left it: recall@10 stayed near 0.64 whatever `ef` (20,000 vectors of 64 dimensions, 100 clusters). Links are now chosen with the HNSW paper's heuristic, which keeps a candidate only if it is nearer to the new vector than to the neighbours already taken: recall@10 0.9995 at `ef` 40, 1.0 at 200. Building an index takes about twice as long (10.5 s → 23 s for those 20,000 vectors); search speed is unchanged.

- **A filtered vector search returns its k rows, and follows the filter in the graph.** `VECTOR_SEARCH(…, {filter: …})` checked one fixed round of 4·k candidates, so a filter that 10% of the documents pass returned about 4 of the 10 nearest (recall@10 0.40). The filter is now followed in the HNSW walk: every vector on the way is walked through, only those that pass are kept, and `ef` bounds the vectors kept that pass, so a selective filter widens the walk instead of returning fewer rows. Each vector is checked on the fields the filter names, read once and kept in memory between queries (with what traversals keep, forgotten by any write of the document). On 1,000,000 vectors of 128 dimensions (4 cores): recall@10 0.97 at `ef` 40, 0.99 at 100, and 734 searches a second at one client, 3,579 at eight; pgvector reaches 0.83–0.92 and at most 586 and 3,432. **`ef` now counts the documents that pass**, not the candidates: the same `ef` gives a filtered search a higher recall and more work than before, so a value tuned for the earlier behaviour may be lowered. An index below its graph threshold still widens a plain search.

- **Creating a vector index over a large collection no longer holds the collection in memory.** The documents were all read and decoded before their vectors were taken: on a million documents with 128-dimension embeddings the server peaked at 6.6 GB while the index was built. They are now read one at a time, and of each only the field the index reads (and its embedding source): 1.7 GB.

- **A vector index keeps each vector once, and is saved in pieces.** Once an index has its HNSW graph, the graph's array is the only store of its vectors; a map by document key held them a second time. An index is saved in pieces of 16 MB under a new generation, then a header that names it, and read back piece by piece: it was one value, built in one buffer (800 MB for a million vectors of 128 dimensions) and held as much again in the storage engine's memory. On that index the server ends a benchmark run at 4.35 GB instead of 5.3 (1.83 GB instead of 2.63 with a 64 MB block cache), at the same speed. Indexes saved by earlier versions are read, and saved in the new form the next time. `VectorIndex::get` of a cosine index with a graph returns the vector normalised.

- **`benchmarks/compare` has a vector harness** (`solidb-vec`): recall@k against exact answers computed by the harness, then requests/s and latency, for plain and filtered searches, on SoliDB, pgvector and LanceDB (`vec.sh`, `vec_lance.py`).

- **A data directory's `ENGINE` marker survives a power loss.** It was written without an fsync, after the engine had created its files: a power loss soon after a directory was made left it empty, and no start could open the directory (`unknown storage engine ""`). It is now written before the engine opens, to a file of its own that is fsynced and renamed into place, and an empty marker is read as absent. Found by the fault harness's new power-loss runs (`faults/power.sh`, on LazyFS).

- **`libz-sys` 1.1.31 → 1.1.33** (RUSTSEC-2026-0544, a heap buffer overflow in the zlib bindings RocksDB's build links). Whether SoliDB reached the affected path was not established; the upgrade is the advisory's fix.

- **Windows: the transaction log is emptied again.** The log is emptied once its contents are applied, at startup and at a checkpoint. On Windows that was refused (`Failed to truncate transaction WAL: Access is denied`): the file is opened in append mode, which there gives no right to change its length. So it grew without bound and was read whole at every start. It is now emptied through a handle of its own. Not run on Windows since the change: the unit tests and the fault harness pass on Linux.

- **`solidb-migrate-engine` raises its open-file limit.** It opens every table of the directory it copies and ran under the shell's limit, commonly 1024: a 38 GB directory (418 tables) failed with `Too many open files` after copying everything, leaving the directory unchanged. It now raises the soft limit to the hard one before it starts, as the server does, and an error of that kind says which limit to raise.

## [2.14.0](https://github.com/solisoft/solidb/compare/v2.13.0...v2.14.0) (2026-11-18)

Field rules (required fields, types, bounds and allowed values checked on the
driver's fast write path), point-in-time restore, foreign keys on edges that
link several collections and deferred on import, a periodic constraint check
on a cluster, row policies and change events on columnar collections, more
aggregates computed from the column arrays, and Windows as a service and in
the notification area. Transaction writes are now replicated on a cluster.
`VARIANCE` and `STDDEV` may differ from earlier versions in their last digits.

### Changed

- **`VARIANCE` and `STDDEV` no longer depend on the order of the values.** They were a running mean and spread, rounded at every value, so the last digits changed with the order the documents were read in, which is why they stayed on one thread and out of the columnar arrays. They are now computed from the exact sum of the values and the exact sum of their squares, rounded once: the same number in any order, on any number of threads, and at least as close to the true value (values near `1e9` no longer lose digits). **A result may differ from the one an earlier version gave in its last digits.** The array functions of the same names changed with them. A scan split over several threads now also takes `STDDEV`, `VARIANCE`, `MEDIAN`, `PERCENTILE` and `APPROX_COUNT_DISTINCT`.

- **The numbers a `MEDIAN` or a `PERCENTILE` keeps count for an eighth of a row against `SOLIDB_MAX_INTERMEDIATE_ROWS`.** Each counted as a whole row, so a median over more values than the ceiling (5,000,000 by default) was refused, and three percentiles of one column over 2,000,000 rows too. A number is eight bytes, where a row is at least several times that.

### Fixed

- **A replicated document keeps its origin's `_rev`, `_created_at` and `_updated_at`.** A node that applied a peer's write (from its log, in a full sync, or in a point-in-time restore) rebuilt the document and gave it a new revision and new dates, so the same document had a different `_rev` on every node, and its dates said when it was applied. It is now stored with what its origin stamped it with. A payload that carries no `_rev` is stored as before. Checked by the restore test; not observed on a cluster.

- **In a transaction, a read by key after a write to the same collection scanned the collection.** Since 2.10.2 a transaction's reads see its own writes, and every read through an index steps aside for a scan once the transaction has written the collection. `FOR a IN accounts FILTER a._key == @k …` was sent to that scan too, although the read by key already returns what the transaction staged: the second `UPDATE` of a transfer read all 10,000 accounts. It is read by key again. Measured on the bank benchmark, one client, every commit fsynced: 154 → 8,886 transfers a second over five round trips, 152 → 16,681 in one request (`run_transaction`); at 32 clients 589 → 61,726 and 581 → 92,638. A filter on `_id` is read the same way.

- **A columnar write sent as part of a transaction is refused.** `POST …/columnar/{c}/insert`, the two row deletes and the truncate, sent with the `X-Transaction-ID` header the document routes stage a write with, were carried out at once as if the header were not there: the rows were visible before the commit and stayed after a rollback. They now answer `501 OperationNotSupported` (`inserting into a columnar collection is not supported in a transaction`), as an SDBQL `INSERT INTO` a columnar collection inside a transaction already did.

- **One name, one collection: a columnar collection and a document collection can no longer share a name.** `CREATE MATERIALIZED VIEW m AS …` (or creating a document collection `m`) was accepted while a columnar collection `m` existed, and a columnar collection could be created under the name of a document collection or a view. A query went on reading the columnar one, so the other was unreachable by name. Each is now refused with `409 CollectionAlreadyExists`. An instance that already holds such a pair keeps both.

### Added

- **Foreign keys: an edge end that links several vertex collections.** A key named one parent collection, so `_from` or `_to` of an edge collection whose vertices live in several collections could not carry one. `POST …/foreign-keys` with `"references": ["people", "firms"]` now declares one key per collection on the field (`fk_from_people`, `fk_from_firms`), all or none: an edge is checked against the collection its end names, an edge to any other collection is refused, and a delete in either collection restricts or cascades. For any field that holds an `_id`. `solidb-dump` and `solidb-restore` carry them.

- **Import: foreign keys checked once the file is in.** An import into a collection that has a foreign key refused a child whose parent was not loaded yet, so parents had to come first. `POST …/collection/{name}/import?foreign_keys=defer` (an administrator of the database) stores the documents without looking their parents up, then checks the collection's keys and lists the orphans in its answer (`"orphans": [{"foreign_key", "field", "references", "count", "sample"}]`). Nothing is taken back. Schema, field rules, unique values and counters are checked as usual.

- **A periodic check of foreign keys and unique values.** On a cluster, two nodes that accept conflicting writes at the same moment can leave an orphan or two documents with one unique value; the checks that find them ran only on demand. With `SOLIDB_CONSTRAINT_CHECK_SECS` set, a node runs them on that schedule over every collection that carries a foreign key or a unique index, logs a warning per collection concerned, and exposes `solidb_fk_orphans` and `solidb_unique_duplicates` (by database and collection) on `/metrics`. It reports and repairs nothing. Off by default: a pass reads those collections whole.

- **Point-in-time restore.** A checkpoint goes back to the instant it was taken; with the replication log kept, a server can now be restored to any instant after it. `SOLIDB_SYNC_LOG_KEEP_SECS` keeps the log's entries that long (and writes the log from the start, even with no peer). `POST /_api/backup` records where the log stood (`log_position` in its answer, a `SYNC_LOG_POSITION` file in the checkpoint). `POST /_api/backup/log` with `{"path", "after"}` writes the log's entries after that point to an archive, and says whether any is missing. `solidb --data-dir <copy of the checkpoint> --replay-log <archive> --replay-until 2026-11-17T14:02:00Z --replay-only` replays them up to that instant. Not restored this way: sharded collections, and anything written while the log was not kept. The log costs a second write per document write; its cost with this option has not been measured again.

- **A row policy applies to a columnar collection.** `ROW_POLICY("metrics", "doc.tenant == CURRENT_USER")` was refused (and, declared on `_columnar_metrics`, had been stored and never applied): whoever could read the database read every row. It is now kept with the collection and applied to every query that reads it, for everyone but an admin: rows returned, filtered, counted or aggregated are those the policy keeps, as on a document collection. Under a policy a query builds the rows for the policy to see, so it is slower than the same query without one (the column arrays are not used). `POST …/columnar/{c}/query` and `…/aggregate`, and the driver's equivalents, take one comparison and cannot apply a policy: they answer `403` to a caller it binds, who reads the collection with a query. Not covered: a policy is not checked on `INSERT INTO` a columnar collection.

- **Columnar: the first rows of each group are found in the column arrays.** `FOR r IN c LET n = ROW_NUMBER() OVER (PARTITION BY r.country ORDER BY r.amount DESC) FILTER n <= 3 …` built every row of the collection, numbered them all, then dropped nearly all of them. Each block now keeps the rows that can be among the first of their partition, compared in the arrays, and only those are numbered and built. On 2,000,000 rows (throwaway server on a workstation, `/cursor`, cache off): the top 3 of 50 countries 4,298 → 62 ms, the top 100 overall 44 ms, the top row of each of 100,000 users 1.4 s. The partition and the order are columns; the filter is `n <= k`, `n < k` or `n == 1`. `RANK` and the other window functions still build the rows (4.4 s there).

- **A columnar write sends a change event.** A changefeed or a live query on a columnar collection never fired. An insert, a delete (by ids, by filter, by retention) and a truncate now send one event each, whatever the number of rows, with the count and the first and last of the row ids (`{"type": "insert", "key": "<first id>", "data": {"rows": 5000, "first": "…", "last": "…"}}`): a changefeed receives it and a live query that reads the collection runs again. Sent on the node that took the write; rows a peer applies are not announced there. Triggers on a columnar collection are still refused.

- **A columnar index that falls behind is rebuilt on its own.** An index holds the rows present when it was built and inserts do not add to it, so with a load every night its share of the collection shrank until someone called `POST …/index?rebuild=true`. An insert that leaves an index with fewer than half of the rows (and 4,096 rows or more outside it) now starts a rebuild in the background, on the node that took the insert; queries go on being answered meanwhile, by the old index and the blocks. A peer rebuilds its own on demand, as before.

- **Columnar: `BIT_AND`, `BIT_OR` and `BIT_XOR` are computed from the column arrays.** They sent the whole query to the rows.

- **`PERCENTILE` and `APPROX_COUNT_DISTINCT` are aggregates.** `COLLECT … AGGREGATE p = PERCENTILE(doc.amount, 95)` (also `QUANTILE`, and a third argument `"interpolation"`) and `n = APPROX_COUNT_DISTINCT(doc.user)` answer what the functions of those names answer over the group's values. Until now the only way was `COLLECT … INTO g` and the function over `g`, which holds every value of every group as a row. What follows the first argument is a number, a string or a bind variable (`PERCENTILE(doc.amount, @p)`), not an expression of the row; a rank that is not a number from 0 to 100 gives `null`, as the function does. A second argument to an aggregate that takes one (`SUM(doc.x, 2)`) now says so instead of `Expected RightParen, got Comma`.

- **Columnar: `STDDEV`, `VARIANCE`, `MEDIAN`, `PERCENTILE` and `APPROX_COUNT_DISTINCT` are computed from the column arrays.** Only `COUNT`, `SUM`, `AVG`, `MIN`, `MAX` and `COUNT_DISTINCT` were; any other aggregate built every row first, at about the same cost whatever it computed. On 2,000,000 rows grouped by a string column of 50 values (throwaway server on a workstation, `/cursor`, cache off, best of three): `STDDEV` 1,768 → 8 ms, `MEDIAN` 1,773 → 13 ms, the 95th percentile 1,808 → 12 ms, the approximate distinct count 1,840 → 22 ms. The results are those of the rows.

- **Columnar: an exact distinct count is eight times faster, and several percentiles of one column keep its numbers once.** `COUNT_DISTINCT` of a column of integers or of floats kept a hash set per group and per thread, merged them, then handed every value to the query, which hashed it again. The values are now appended as they are read and sorted when twice as many as the last time, and when every row of the collection is in a block the query is handed the count: on the same 2,000,000 rows, 100,000 distinct users over 50 groups, 394 → 49 ms. `p50 = PERCENTILE(r.x, 50), p95 = PERCENTILE(r.x, 95), p99 = PERCENTILE(r.x, 99)` (and a `MEDIAN` of the same expression), on any collection, keep the numbers of `r.x` once and count them once against `SOLIDB_MAX_INTERMEDIATE_ROWS`: 22 ms for three percentiles and a median there, 13 ms for one. A `SORT` on a `STDDEV` or a `VARIANCE` followed by a `LIMIT` hands over only the groups that can be returned.

- **Columnar indexes: the listing says how far behind an index is.** An index holds the rows present when it was built and nothing rebuilds it, so its share of the collection shrinks with every insert, and only `rows` hinted at it. `GET …/columnar/{c}/indexes` and `GET …/index/{column}` now also give `collection_rows` and `missing`, the rows the index does not hold (which are still found, compared in their blocks).

- **Foreign keys: both ends of an edge collection in one call.** `POST /_api/database/{db}/collection/{name}/foreign-keys/ends` with `{"from": "people", "to": "firms", "on_delete": "cascade"}` declares the key of `_from` and the key of `_to`, which took two calls. Both are declared or neither: when the second is refused, the first is taken back. The answer holds both keys (`{"from": {…}, "to": {…}}`).

- **A columnar collection can be read in a transaction at `repeatable_read` and `serializable`.** The read was refused (`reading a columnar collection is not supported in a transaction at repeatable_read or serializable`), which kept a roll-up or a check against analytical data out of such a transaction. It is now tracked as a read of the whole collection: the commit is refused with a conflict when any row of it was inserted or deleted since, as for a document collection read by range, and goes through otherwise. Rows, aggregates folded from the arrays and counts are all covered. A columnar insert is still not part of a transaction.

- **Field rules: required, a type, bounds and allowed values of a field, without leaving the driver's fast write path.** `PUT /_api/database/{db}/collection/{name}/rules` with `{"rules": [{"field": "name", "required": true, "type": "string"}, {"field": "price", "type": "number", "min": 0, "max": 1000}, {"field": "status", "in": ["open", "paid"]}]}` declares what the collection asks of top-level fields; `GET` reads them, `DELETE` removes them. Every write of the collection is held to them (the document API, SDBQL, the native driver, transactions, an import) and one that breaks a rule is refused with `400` (`Schema validation failed: 'price' must be at least 0`), nothing written. A JSON schema sends the driver's inserts and updates the decoded way; rules do not: the fields they read are decoded with those the indexes read, and checked there. Measured in process, driver inserts of six-field documents into a collection with one index: 3.41 µs a document with no validation, 3.60 with three rules, 5.69 with the equivalent JSON schema (bulk: 1.77, 1.94, 3.01). Documents already stored are not checked. Rules are replicated and sent to a node that joins, and `solidb-dump` / `solidb-restore` carry them, as they now do a JSON schema (see below). The admin console lists a collection's rules in its panel, adds one from a form and removes one. The driver has `get_field_rules` and `set_field_rules`, with methods in the Rust, Python, Ruby, Node.js, PHP, Go and Elixir clients; a schema set through the driver is replicated as one set over HTTP is. See HTTP API › Collections › Field Rules.

- **Windows: an icon in the notification area.** `solidb-tray.exe`, in the Windows archive beside `solidb.exe`, starts the server without a console window, sends its output to a log file, and shows by its colour whether the server answers: grey stopped, amber starting or stopping, green when `/_api/health` answers, red when the server ended on its own, with a notification that says why. *Stop* and *Restart* ask the server to stop as Ctrl-C does, so it closes its database. *Quit* leaves the server running and the icon takes it back at its next start. The menu also opens the data folder, the log and the settings (`%LOCALAPPDATA%\SoliDB\tray.conf`: port, data directory, arguments), and *Start with Windows* starts it when you sign in. The server runs in the user's session; this is not a Windows service. The code is the `tray/` crate, outside the workspace. See Tooling › solidb-tray.

- **Windows: SoliDB as a service.** `solidb-service.exe`, in the Windows archive, runs the server as a Windows service: `solidb-service install` (as administrator) registers it to start with the machine, `start`, `stop`, `status` and `uninstall` do what they say. The service starts `solidb.exe` without a window, sends its output to a log file and, when it is stopped or the machine shuts down, asks the server to stop as Ctrl-C does, so it closes its database. Settings are in `%ProgramData%\SoliDB\service.conf` (port, data directory, arguments) and the server reads a `.env` in that folder. A server that ends on its own is started again. A signed-in user may start and stop the service without elevation, so the notification-area icon drives it when it is installed. See Tooling › solidb-service.

### Fixed

- **Cluster: the writes of a transaction are replicated.** The replication log is fed by the handlers that take a write, and a transaction's writes are stored by its commit, below them. They were stored and never logged: on a cluster, every document inserted, updated or deleted inside a transaction (over HTTP, the driver or a Lua script) stayed on the node that took the commit, and only what its deletes cascaded into reached the peers. A commit now reports every write it stored, in order and with the numbers its counters gave, once the batch is written; a transaction rolled back, or refused at commit, reports nothing. A node on its own, whose log is deferred, copies nothing. **If you run a cluster and use transactions, the nodes differ by what was written that way: compare them, or let the peers take a full sync.**

- **A trigger or a foreign key on a columnar collection says why it is refused.** Both were refused as if the collection did not exist (`Collection 'metrics' does not exist`, `404 CollectionNotFound`). They now answer `400` with `'metrics' is a columnar collection: a trigger fires on the documents of a collection, and a columnar insert sends no event`, and `… a foreign key links the documents of two collections`, on the child side and on the referenced side alike.

- **A row policy on a columnar collection is refused** (an earlier step, superseded: it is now applied, see above). No read of a columnar collection consults a row policy. `ROW_POLICY("metrics", …)` answered `404 CollectionNotFound`, which said nothing of why, and `ROW_POLICY("_columnar_metrics", …)`, on the collection that backs it, was stored and never applied: an administrator who declared it had no reason to think the rows were open. Both are now refused: `'metrics' is a columnar collection: row policies do not apply to it, and whoever may read the database reads all of its rows`. The columnar page says so, and that its writes send no change event.

- **A JSON schema reaches the other nodes, and a dump.** A schema set on one node stayed on that node: a peer written to directly stored what the origin refused, a node that joined had none, and a dump did not hold it. A schema (and the field rules) set or removed over HTTP is now replicated, sent with the collection's indexes to a node that joins by full sync, written by `solidb-dump` and declared by `solidb-restore` once the documents are in. A replicated write is not checked against either: the origin accepted it, and it may be older than the schema.

- **A JSON schema is checked in a transaction and in an import in upsert mode.** A collection's schema was checked by an insert, an update and SDBQL, and not by the writes of a transaction (`POST …/transaction/{id}/…`, the driver's transactions) nor by `Collection::upsert_batch` (an import with `mode=upsert`): both stored a document a plain insert refused. The statement that breaks the schema is now refused when it is staged, with the same `400 Schema validation failed`, and the transaction goes on.

- **Offline sync: a client is sent the writes of documents only.** `POST /_api/sync/pull` turned every entry of the replication log into a change for the client, and a client knows three: a document inserted, updated, deleted. So an index created on a subscribed collection arrived as an update of a document named after the index, the creation of a collection or a database, a truncate and a columnar insert as an insert, a blob chunk as an update. Only foreign key and counter definitions were left out. Entries that are not the write of a document are no longer sent; the client's position still moves past them.

- **Counter fields with `SOLIDB_DURABILITY=full` (solistore): inserts share their fsync.** On an instance that fsyncs every write, an insert into a collection with a counter was fsynced under the counter's lock, even with `durable: false`: one fsync per insert and nothing shared, about 455 inserts a second whatever the number of clients, where a collection without a counter reached 3,600 from 32. The insert is now written under the lock without waiting for the disk, and waits, the lock released, for a sync that the inserts waiting share, as it already did on RocksDB and in the default mode; it is still acknowledged only once it is on disk. Single inserts over HTTP at 1 / 8 / 32 clients: 428 / 457 / 462 → 427 / 1,601 / 3,482 a second (3,552 without a counter); every run ended with the numbers 1 to n, no gap. Needs solistore 0.4.2 (`Db::write_unsynced`).

- **Windows: the server starts on a machine without the Visual C++ runtime.** `solidb.exe` and the three tools beside it asked for `MSVCP140.dll` and `VCRUNTIME140.dll`, which only Microsoft's Visual C++ Redistributable brings: on a Windows where nothing had installed it, the server answered a double click with "MSVCP140.dll was not found" and did not start. The C runtime is now linked into the executables (`.cargo/config.toml`, `crt-static` for `x86_64-pc-windows-msvc`). Through 2.13.0, install the Visual C++ Redistributable first.

- **Sharded collections: an `UPDATE` no longer overwrites a concurrent write.** `FOR d IN c UPDATE d WITH {n: d.n + 1} IN c` computed its value from the document the query read and sent it to the shard with nothing to compare: eight writers incrementing one document 25 times each left 43, not 200. The revision the query read now goes with the write, the shard that holds the document refuses a stale one, and the row is evaluated again on the current document (its FILTERs, its LETs, then `WITH`), as on an unsharded collection since 2.9.1; a row that no longer matches is left alone, and a writer that keeps being overtaken gets a `409` to retry. `PUT …/document/c/key` with `If-Match` is honoured on a sharded collection for the same reason, where it was refused. Also, on any collection: an `UPDATE "key" WITH … OPTIONS {mergeObjects: true}` (or `keepNull: false`), and `INSERT … OPTIONS {overwriteMode: "update"}` with either, read the document and wrote the merge with nothing held in between; they now do both under the key's lock. Not covered yet: `UPSERT`, `REPLACE` and updates with `OPTIONS` on a sharded collection.

- **A document that is not an object is refused.** `INSERT 7 INTO things`, `FOR i IN 1..5 INSERT i INTO things` and `POST …/document/things` with a number, a string or an array for a body all answered success and stored a document that held nothing but its system attributes: the value was dropped. They now answer `400`, `the document must be an object, got a number`, on every transport, and nothing is written. `OPTIONS {ignoreErrors: true}` skips such a row.

- **An admin of one database writes its `_jobs` from a Lua script.** 2.13.0 let an admin limited to one database write that database's `_jobs` through the document API and SDBQL, and the documentation said the same of a script. A script writes as its caller, and its caller was taken for an admin from the global `admin` role alone: a service script called by `admin@shop` was refused `_jobs` in `shop` with `403`, by `db:collection("_jobs"):insert(…)` and by `db:query("INSERT … INTO _jobs")` alike. Both now write. Another database's `_jobs`, an editor, `_scripts` and `_env` are refused as before.

## [2.13.0](https://github.com/solisoft/solidb/compare/v2.12.1...v2.13.0) (2026-11-17)

Users and roles from a shell (`solidb user`), an admin reset of another
user's password, and a document workload measured against PostgreSQL: a
query made of nested subqueries, a `COLLECT` behind a range on an index and
a `REMOVE` by range are 3 to 32 times faster. No change to SDBQL results or
to the HTTP API.

### Added

- **`solidb user`: users and roles from a shell** ([#11](https://github.com/solisoft/solidb/pull/11), by Arnauld Nyaku). `list`, `create`, `delete`, `passwd`, `roles`, `grant` and `revoke`, the way `createuser`, `dropuser` and `ALTER ROLE … PASSWORD` do for PostgreSQL. Creating a user took three curl calls with the password on the command line. `solidb user create shop_app --role editor --database shop` creates the user and assigns the role, limited to one database; if the role cannot be assigned, the user is not kept. Passwords are never taken on the command line: the admin's comes from `SOLIDB_PASSWORD`, `--password-file` or a prompt, the one being set is typed twice or read with `--password-stdin`. Exit codes: 3 not found, 4 already exists, 5 authentication or permission refused, so a provisioning script can take "already exists" as done. See Tooling › solidb user.

- **`PUT /_api/auth/users/:username/password`** (admin only) sets a user's password without the current one, for a user who has lost theirs; `PUT /_api/auth/password` only changes the caller's own and asks for the current one. 12 characters minimum, `404` for an unknown user, `204` when done. The old password stops working at once; tokens already issued stay valid until they expire. The change is replicated.

- **`benchmarks/document_workload.py`**: the nightly job of an indicator engine in a document model (182,500 documents of 25 fields, one per metric and day, indexes on `d` and `[m, d]`; 1,000 indicators of 5 metrics). It starts a throwaway server, generates the data deterministically, times a worker query, a `COLLECT` over the year and over 30 days and a `REMOVE` by range, with a bind value that changes at every run and an answer refused when it comes from the query cache, and checks every result against a computation of its own.

### Changed

Measured with that benchmark on 8 cores / 16 threads (RocksDB), medians of 6 runs.

- **A subquery over an array already in memory is walked where it is.** `(FOR x IN <variable | expression> [FILTER …]* RETURN …)` — a `LET` of the row, a bind variable, a range — went through the whole pipeline: the row's variables, the array and its documents were copied for every run. Each element is now bound in one copy of the variables. With the next entry: one query that makes 500 `DOCUMENT()` calls, runs 10,000 `AVG((FOR x IN ds FILTER … RETURN …))` subqueries and writes 1,000 documents takes 32 ms instead of 98 ms.

- **A `LET` or a `RETURN` over many rows is evaluated on the scan threads.** For 256 rows or more, when the expression holds a subquery or a `DOCUMENT()` call, writes nothing and calls only pure functions and reads (no `RAND`, `NOW`, `UUID`, user function or window function); never in a transaction. Same rows, same order, the same first error. `SOLIDB_SCAN_THREADS` bounds the threads, `1` turns it off.

- **A `COLLECT` behind a range on a single-field index no longer builds rows.** `FOR x IN c FILTER x.d >= @from COLLECT … AGGREGATE …` read every document the index named into a row, on one thread, before grouping: 1,066 ms for 182,500 documents, 69 ms for 15,000. The documents are grouped from their stored bytes as the index names them, on several threads, in the index's order: 34 ms and 5 ms. `>` and `>=` only; EXPLAIN says "COLLECT folded into the index read".

- **`FOR x IN c FILTER … REMOVE x IN c` keeps keys, not rows.** The FILTER is checked on the stored bytes, on several threads, and only the keys of the documents it keeps are held; a batch delete reads its documents a batch at a time, decodes only the fields its indexes hold (when the collection keeps no versions and nobody subscribes to its changes) and drops cached results once: 90,500 documents with two indexes removed in 302 ms instead of 1,393 ms. Index entries, foreign keys, change events and the replication log are unchanged. A delete of several documents no longer forgets graph neighbourhoods document by document: what traversals keep of the collection goes as a whole.

- **SDBQL: computed object keys, `MERGE` of an array, a quoted key after `[*]`.** Three things the language refused. `{[expr]: value}` computes a key when the object is built, beside keys written as they are: `FOR u IN users RETURN {[u._key]: u.age}`; it was `Expected field name in object`. `MERGE([{a: 1}, {b: 2}])` merges the objects of one array, as `MERGE_RECURSIVE` already did; it was `all arguments must be objects`. So `MERGE(FOR … RETURN {[k]: v})` turns rows into one object. And `ds[*].v['1']` reads the key `'1'` in each element; it used to index the array of results with it, which gave `null`, so `AVG(ds[*].v['1'])` failed with `Unknown function: AVG`. That message was wrong in itself: a function that exists and is given arguments it has no form for (`AVG(3)`) now answers `AVG: not applicable to (number)`. One effect: in a `FILTER`, such a call drops its row, as any function given a value it cannot take does; it used to fail the whole query as an unknown function would.

- **Foreign keys in the Python, Ruby, Node.js, PHP, Go and Elixir clients.** The four driver commands had methods in the Rust client alone. Each of these libraries can now list the foreign keys of a collection (and those that refer to it), declare one with its `on_delete`, `by` and `name`, drop it, and list the documents that refer to a missing parent before declaring it: `create_foreign_key` / `createForeignKey` and its three companions, next to the index methods. See each client's page.

- **Counter fields in the Python, Ruby, Node.js, PHP, Go and Elixir clients.** The five driver commands for counter fields had methods in the Rust client alone. Each of these libraries can now declare a counter (`create_counter` / `createCounter`, with `start`, `reset`, `prefix`, `padding` and the rest), list the counters of a collection with their next number, set the next number, drop a counter, and hand the numbering to another node. See each client's page.

- **Windows: an installer.** A release carries `solidb-windows-amd64-setup.exe` beside the `.zip`. It installs SoliDB in Program Files and offers to run it as a Windows service started with the machine, to show the icon in the notification area at sign-in and to add the tools to the `PATH`. Running the installer of a newer version upgrades in place: the service is stopped, which closes the database, the files are replaced and the service is started again. Uninstalling removes the service, the files, the shortcuts and the `PATH` entry, and leaves the data. In English and French; `/VERYSILENT` installs without the wizard. The installer is not signed, so Windows SmartScreen asks before running it. The script is `tray/installer/solidb.iss` (Inno Setup). See Tooling › Windows installer.

### Changed

- **Time series with column blocks: a row query reads only the blocks that can hold its rows.** Blocks answered aggregates; a query that returns rows (`FOR p IN c FILTER p.ts == @t RETURN p`) read the whole collection unless an index served it. It now passes over every block whose times or series say that none of its points can pass the FILTER, and reads the documents of the others as before, in the same order. Measured over HTTP on a million points (500 series, 101 blocks): the points of one instant 1,453 ms → 15.5 ms; one hour of every series 916 → 38 ms; one series over one hour 1,491 → 45 ms; a series that does not exist 1,402 → 0.4 ms. A series alone, with no span of time, is unchanged (861 ms): every block holds points of it, and an index on the field is still the answer. See Time series › Column blocks.

- **Pruning a time series removes its old points as one range.** `POST …/collection/:name/prune` deleted each old document on its own, in batches of 10,000. A collection that holds nothing but its documents (no index of any kind, no history, no foreign key pointing at it, no subscriber) now loses them as one range delete: the keys are counted, not the documents read. 200,000 of 400,000 points: 163 ms → 54 ms. With an index the prune goes on in batches (287 ms), and a key you chose yourself among the old ones is left alone, as before. `deleted` stays the exact count.

- **Updating or replacing many documents of a collection without indexes costs what inserting them costs.** A batch of updates built every stored document and every new one as JSON values for its checks (unique values, foreign keys, counters, index entries, events), whether or not the collection had any: 4.3 ms for 1,000 documents against 1.7 to insert them. A collection with nothing but its documents to maintain (no index of any kind, no counter, no foreign key, no history, no schema, no subscriber) now reads each document, changes it and writes it: 1.85 ms. Over HTTP, 1,000 documents replaced by `INSERT … OPTIONS {overwrite: true}`: 9.3 ms → 5.9 ms; a batch `UPDATE` or `REPLACE` gains the same way. With an index, see the next entry.

- **A FILTER with no index to serve it is checked on the stored documents: a scan that keeps few rows is six to twelve times faster.** `FOR p IN c FILTER p.metric_id == @m RETURN p.value` with no index on the field decoded every document of the collection and bound each in a row for the FILTER to drop. The leading FILTERs that compare fields of the loop variable with constants or bind variables (`==`, `!=`, `<`, `<=`, `>`, `>=`, `IN`, joined by `AND` / `OR` / `NOT`) are now checked on each document's stored bytes, and only a document they keep is decoded; the FILTER clauses then run on those rows as before. On any collection, and inside the ranges a time series' column blocks leave to read. A million points of 500 series, over HTTP: the 2,000 rows of one series 808 → 121 ms (990 → 132 ms on a plain collection), the same returning whole documents 1,521 → 128 ms, 10,000 rows of one host 842 → 133 ms, 4,000 rows by a numeric comparison 937 → 118 ms. `EXPLAIN` says so (`optimizer: FILTER on 'c' checked on the stored documents: only those it keeps are decoded`) and reports the documents read, not the rows kept. A FILTER that calls a function, compares two fields or reads another row's value is run as before, and so is every FILTER behind it. An index is still what makes such a read fast: this is the scan that is left when there is none.

- **A `COLLECT` behind a range on an index: 3.8 ms → 3.4 ms for 15,000 documents, and `/cursor` no longer copies its rows for the query cache.** `FOR x IN c FILTER x.d >= @f COLLECT … AGGREGATE …` read the documents of its first 128 index entries on the query's thread before any other thread was asked, a tenth of the query with the others idle; only the entries are read first now, and their documents while the other threads read theirs. And an answer of `/cursor` that fits in one batch was copied whole to be kept by the query cache (0.15 ms for 500 small rows): the cache and the response now share the rows. Measured by `benchmarks/document_workload.py` (30 days of 365, 500 groups, client-side median): 3.8 → 3.4 ms; the year, 19.2 → 18.9 ms. On one thread a document of that range costs 0.09 µs of index walk, 0.56 µs to fetch and 0.25 µs to fold, which is where the rest is.

- **A batch of updates on an indexed collection no longer builds each document twice.** With an index, a batch built the stored document and the new one as whole JSON values (their attributes copied, `_key`, `_rev` and both dates formatted) for the checks and the index entries to read, and took out and put back the entry of every index for every document, changed or not. The checks now read the documents' attributes where they are stored, and an index whose values a document did not change is left alone. 1,000 documents of five attributes, one index, in process: an update of an attribute that is not indexed 4.3 ms → 2.1 ms (inserting them: 1.6 ms), a replacement that keeps the indexed value 4.3 → 2.3 ms, an update of the indexed attribute 4.3 → 2.7 ms. The whole values are still built for a collection with a schema, with history, or with an index on `_key`, `_id`, `_rev`, `_created_at` or `_updated_at`; there the unchanged index entries alone are spared (4.8 → 3.6 ms with two indexes). An update of a single document skips unchanged index entries too.

- **`INSERT … OPTIONS {overwrite: true}` over several rows is written in batches.** Each row used to read the stored document, make its own write and its own entry in the replication log. The documents whose key is new now go in as one insert and those whose key is stored as one replacement: all the inserts or none, all the replacements or none, where an error on the third row used to leave the first two written. Measured over HTTP on 1,000 documents: 8.2 ms → 5.0 ms when the keys are new, 10.0 ms → 9.3 ms when every document is replaced; a replacement itself costs more than twice an insert, which is what remains. A statement that names a key twice, `RETURN OLD` / `NEW`, the other overwrite modes and `ignoreErrors` still go row by row. A batch `UPDATE` announces its changes once instead of once per document.

### Fixed

- **An admin of one database writes that database's `_jobs`** ([#12](https://github.com/solisoft/solidb/pull/12), by Arnauld Nyaku, and `64791a78`). `_jobs` is written by name with Admin only, and "admin" was read from the global `admin` role: an admin limited to one database was refused its own database's `_jobs` over HTTP (the driver already allowed it), so a Soli application had to run as a global admin just to enqueue its jobs. The document, transaction and import endpoints, and a query that writes on `/cursor`, `/sql` or the transactional query endpoint, now take an admin of the query's database. Nothing else opens: another database's `_jobs`, `_scripts`, `_env` and the other protected collections answer `403` as before, and row policies still look at the global role. Lua scripts are not covered yet.

- **Columnar: a filter on a `timestamp` column compares instants.** On `/query`, `/aggregate`, a delete by filter and the driver, `GT`, `GTE`, `LT` and `LTE` on a `timestamp` column kept no row when the values were dates written as text, and `EQ` found only the exact writing that was inserted. The stored value and the filter's are both read as instants: ISO 8601 text with or without an offset, a date alone, or a number of seconds or milliseconds; `IN` and `NE` included. A range against something that is not a date answers `400`. Indexes no longer serve a `timestamp` column. SDBQL `FILTER` is unchanged.

## [2.12.1](https://github.com/solisoft/solidb/compare/v2.12.0...v2.12.1) (2026-11-16)

Columnar collections on a table that keeps changing: indexes are built in
the background, survive the removal of the oldest rows and take a seventh
of the space; the aggregate endpoint takes a filter and no longer reads row
by row; more SDBQL aggregations are answered from the column arrays.

A node on 2.12.0 does not read a columnar index written by 2.12.1: after a
downgrade, drop the index and create it again. 2.12.1 reads the indexes of
2.12.0 as they are.

### Added

- **Columnar indexes built in the background.** `POST /_api/database/:db/columnar/:collection/index?wait=false` answers `202` at once with a `job` id and builds the index on a thread of the server; `GET …/columnar/:collection/index/:column` reports the build (`status`, `rows_done`, `rows_total`), then the index (`rows` it holds, `size_bytes`). The build is written in the collection's metadata before it starts, so one that a restart interrupts is started again when the collection is next read, under the same job; `DELETE …/index/:column` calls a running build off. Without `wait=false` the endpoint answers as before, once the index is built. `?rebuild=true` builds an index again from the rows as they are, which brings under it the rows inserted since. `GET …/indexes` reports, for each index, the rows it holds and its size, and the builds that have not ended. In a cluster the index is announced to the peers when the build is accepted, and each builds its own. See Columnar › Advanced Indexing.

- **`POST …/columnar/:collection/aggregate` takes a `filter`**, the one `/query` takes (a comparison, or `{"and": […]}` / `{"or": […]}`): only the rows it keeps are aggregated, with or without `group_by`. The endpoint used to ignore the field and answer for every row, so "the average per metric over the last 30 days" came back as the average over everything. The average per metric over the last 30 days of 3.65 million rows: 32 ms for 500 groups.

- **`benchmarks/columnar_index.py`**: a history of metric values (500 metrics × 20 perimeters × 365 days = 3.65 million rows, generated the same at each run) loaded into a columnar collection on a throwaway server, with the time of the load, of the index builds, of an insert of 10,000 rows with and without indexes, of five questions and of a delete of half the rows, and the sizes. Every answer is checked against the generator's formula. The figures below come from it, on the same machine, 2.12.0 then 2.12.1.

### Changed

- **A grouped aggregate over the HTTP endpoint and the driver reads the blocks once.** `aggregate` with `group_by` listed the rows by id, then found each one again by id in a set of rows built for it alone, once per group column, and read the aggregated column once more per group: 124.8 s for 500 groups of 3.65 million rows. The groups are now folded in one pass over the column arrays: 0.33 s. The results are the same, down to a group key that reads as a number coming back as a float.

- **Deleting by filter removes the rows where the filter found them.** `POST …/columnar/:collection/delete` with a `filter` listed the ids of the rows, then looked for each one again among the blocks: 9.5 s for the 1.81 million rows older than six months, out of 3.65 million. 0.15 s now: a block whose rows all go is removed as one key.

- **A columnar index takes a seventh of the space.** The positions of an entry were stored as a JSON array, about eight bytes a row: two sorted indexes on 3.65 million rows took 56 MB, for 29 MB of rows. They are stored as packed distances: 7.6 MB. Entries written by 2.12.0 and earlier are still read.

- **An index goes on answering after the oldest rows are removed.** A retention, or a delete of everything before a date, moves every row that stays; an index then answered for none of them until it was created again, and nothing said so. It now keeps how many rows left the front and answers for the rows it held. A delete in the middle still leaves it answering for the rows before the first one removed; `rows` in `GET …/indexes` says how many that is.

- **Building an index does not hold up inserts.** The build held the collection's write lock from the first row read to the write. It now holds it to take the rows as they stand and again to write, and starts again if a write moved a row in between (a delete, a replicated row with an older id); rows appended meanwhile are simply after those the index holds. Dropping an index removes its entries, its metadata and the schema flag in one write.

- **More columnar aggregations are answered from the column arrays.** What 2.12.0 still computed from rows, about a second per million, is folded from the arrays: conditions with `NOT`, `NOT IN`, a comparison of two columns, a column of values of several kinds, and any condition computed from the columns (`CONTAINS(r.host, "db")`, `r.a + r.b > 10`); keys and aggregate arguments that are expressions of the columns (`SUM(r.price * r.qty)`, `COLLECT k = UPPER(r.host)`, `r.bytes % 10`, `DATE_TRUNC(r.ts, "hour")`, `TIME_BUCKET` of weeks, of months, with options); and `COUNT_DISTINCT`. Measured on a million rows: `SUM(r.price * r.qty)` by host 1,269 ms → 6 ms; `r.status NOT IN [200]` 1,313 → 2.3 ms; two columns compared 1,243 → 3.1 ms; `COUNT_DISTINCT(r.user)` by status 1,322 → 11 ms; weekly buckets 1,307 → 11 ms; `DATE_TRUNC` to the hour 1,476 → 136 ms; monthly buckets 1,420 → 264 ms. Still from rows: a key or an argument that is a column of values of several kinds, a key whose values are integers and floats together (`r.bytes / 100`), a function that is not pure (`RAND()`), an aggregate other than the six above.

## [2.12.0](https://github.com/solisoft/solidb/compare/v2.11.0...v2.12.0) (2026-11-16)

Counter fields: a collection declares that a field is numbered by the
database, with no gap and never twice the same number. Columnar collections
get a retention, columns that can be added, renamed and dropped, compaction,
and a memory budget; their filters, counts and aggregations are answered
from the column arrays, and a block is decoded as it is read.

Two changes are not backward compatible. The `minmax` columnar index type
is removed (see "Removed"). And a columnar block written by 2.12 is not
read by 2.11: take a backup (`POST /_api/backup`) before upgrading an
instance that holds columnar collections.

### Added

- **Counter fields.** A document or edge collection can declare that a field is numbered by the database (`POST /_api/database/:db/collection/:name/counters`): every inserted document gets the next number, 1, 2, 3…, never the same one twice and with no gap. The counter's state is stored in the write that stores the document, so an insert that is refused, a rollback and a refused commit take no number; a transaction's inserts are numbered when it commits. The number may start again each day, week, month or year of a timezone and be written between a prefix and a suffix that hold the date (`INV-2026-11-0041`), with a start value and an endpoint to set the next number on a collection that already holds numbers. The client neither sets nor changes the field, and a unique index is created on it. A merge by key (an import in upsert mode, an offline client's sync) numbers the documents it creates. By default the write that takes a number is synced before it is acknowledged (`durable`), and the inserts that wait together share that fsync. In a cluster one node numbers and the others refuse the insert with its name; the numbering is handed over by the node that holds it, or taken over by another (`force`) when that node is lost, going on after the highest number it holds. Not on sharded collections. The driver, replication, a full sync, `solidb-dump` and `solidb-restore` carry counters. The admin console lists a collection's counters beside its indexes and foreign keys, declares and drops them, and sets the next number. The Rust client has `create_counter`, `list_counters`, `set_counter_next`, `move_counter` and `delete_counter`. See Counters.

- **Retention for columnar collections.** A columnar collection only grew: rows went away by an explicit delete or with the collection. `PUT /_api/database/:db/columnar/:collection/retention` with `{"seconds": n}` (Admin) has rows removed once they are older than that, counted from the instant in the id each row got when it was inserted. A background pass does it once a minute, and `POST …/columnar/:collection/prune` does it at once. Rows are stored in insertion order, so a block whose rows are all too old is removed as one key; only the block the cutoff falls in is written again. The setting is replicated and each node removes its own rows. An index on a column is not used after a removal until it is created again; filters still answer right. See Columnar › Retention.

- **A columnar collection's columns can change.** The columns were fixed when the collection was created: a new metric meant another collection and a reload. `POST /_api/database/:db/columnar/:collection/columns` adds a column (only the schema is written; the rows already there read `null` in it, so it is nullable), `PUT …/columns/:column` with `{"name": "new"}` renames one and keeps its values, and `DELETE …/columns/:column` drops one with its values. All three need Admin and are replicated. A rename and a drop write the blocks again without reading rows one by one (about 40 ms on 200,000 rows); a column with an index has to lose its index first. See Columnar › Changing the Columns.

- **Compacting a columnar collection.** An insert of 4,096 rows or more is sealed as a block of its own, so a loader sending 5,000 rows at a time left thirteen blocks where one of 65,536 would do, and a delete left blocks holding what they kept; nothing merged them. `POST /_api/database/:db/columnar/:collection/compact` merges the runs of neighbouring blocks that fit in one and answers `{"blocks_before": 200, "blocks_after": 16}` (that one took a second, on a million rows). The rows, their order and what queries answer do not change, and the indexes are not touched. It runs when asked. See Columnar › Compacting.

- **`SOLIDB_COLUMNAR_BLOCKS_MB`: a budget for the decoded blocks of columnar collections.** Every block of a columnar collection was decoded once and kept for good, so memory grew with the data and nothing bounded it. The blocks kept for all collections together are now held to a budget, by default a quarter of the memory the process may use and at least 1 GiB: past it, the collections read longest ago give their blocks back and read them again at their next query. A collection that alone is larger than the budget is read from disk at each query, which is much slower than from memory. Its aggregations (`FOR … COLLECT … AGGREGATE`) then read a few blocks at a time and hold only those and their groups, so a collection larger than memory can be aggregated; a query that returns rows still loads every block while it runs.

### Changed

- **More columnar aggregations are answered from the arrays.** `FOR r IN c FILTER … COLLECT … AGGREGATE …` over a columnar collection was folded from the column arrays only for a conjunction of `==` and numeric ranges, plain column keys, and blocks without a `null`; anything else built every row as an object. The arrays now also answer `!=`, `IN […]`, `OR`, ranges of strings and booleans, comparisons with `null`, a constant written on the left, a key that is `TIME_BUCKET(r.ts, "1h")` (a fixed interval, on a column of integers), and columns that hold nulls: a null is below every value to a comparison, a group of its own as a key, and passed over by an aggregate, as on a document collection. Measured on a million rows: `FILTER r.status IN [404, 500]` grouped by host 1,118 ms → 3.0 ms; `r.status != 200` 1,062 → 2.5 ms; a range of strings 942 → 2.4 ms; an hourly `TIME_BUCKET` 1,067 → 10 ms; the average of a column holding nulls, by host, 255 → 10 ms. Still computed from rows: `NOT` and `NOT IN`, a comparison of two columns, a key or an aggregate that is another expression, `COUNT_DISTINCT`, buckets of weeks or months.

- **Columnar filters are answered from the column arrays, block by block.** A comparison in a `FILTER` (or in `POST …/columnar/:collection/query`) built its whole column as values, and the rows it kept were then looked up again by id. It is now compared in the arrays of the blocks, and a block of integers or floats whose smallest and largest value rule the comparison out is passed over, so a range bounded on both sides (`r.t >= a AND r.t < b`) reads the blocks that hold it; no index has to be declared for that. Ranges of float columns are answered the same way. An equality still uses a hash, sorted, bitmap or bloom index where one exists; a range against a number no longer uses a sorted index, which was slower than no index. Measured on a million rows of six columns: one row by an integer value 69 ms → 0.6 ms; a hundred rows of a range 200 ms → 0.8 ms (485 ms with a sorted index before); the rows of one host within a range 128 ms → 1.5 ms; eighty rows of a float range 702 ms → 0.6 ms. A count whose `FILTER` the collection answers whole (`FOR r IN c FILTER … COLLECT WITH COUNT INTO n`, `LENGTH(FOR r IN c FILTER … RETURN 1)`) is counted in the arrays and builds no row: 500,000 rows of a range counted in 1.2 ms, where the rows were built first (726 ms). `EXPLAIN` now reports `columnar_scan` for such a loop and for an aggregate folded from the arrays, `columnar_count` for such a count, names the index an equality used, and says how many columns are built and which `FILTER` columns the collection answered. **Fixed with it:** `FILTER r.col < n` (or `<=`) on an integer column lost the rows holding `null`, which SDBQL orders below every number (8 rows returned for 200,008, in builds of `main` after 2.11.0 only); and two integers past 2^53 are compared as integers.

- **A `FOR` over a columnar collection no longer builds every row.** Anything that was not a `COLLECT` read the whole collection as objects, every column of every row, before a `FILTER` ran or a `LIMIT` cut. Now only the columns the query reads are built; the `FILTER`s that compare a column with a constant of its kind (a string or a boolean with `==`, an integer with `==` `<` `<=` `>` `>=`, joined by `AND` / `OR`, with literals or bind variables) are answered from the column, or from an index on it, and only the rows kept are built; and a `LIMIT` with no `FILTER` stops the read. Measured on a million rows of six columns: `LIMIT 10` 0.70 s → 0.6 ms; one row by an integer value 0.99 s → 0.07 s; a hundred rows of a range 0.96 s → 0.20 s; the rows of one host, one column returned, 0.97 s → 0.13 s; a filter on a float column, which is still compared row by row, 0.93 s → 0.71 s. The results are those of a document collection holding the same rows.

- **A columnar block is decoded as it is read.** A block was stored as one value, so the first query after a start (or after the memory budget had taken a collection's blocks back) decoded every column and every row id of every block, whatever it read. A block is now stored in parts: a head with the bounds of each numeric column, then the ids and each column on their own. A query decodes the columns it reads; a block whose bounds rule the filter out, or take every row, decodes nothing; the ids are decoded when a row is returned or looked up by id. Measured on four million rows of ten columns after a restart: the first query (a hundred rows of a range, one column) 727 ms → 209 ms, with 270 MB resident instead of 435; every later query as before, and the same memory once every column has been read (the values of that test, random floats, do not compress — data that does keeps less). Counting two million rows of a range 9.2 ms → 2.4 ms: the count no longer gathers the positions it counts. Blocks written by 2.11 and earlier are still read and are stored the new way when a write stores them again (a row deleted from the block, a compaction that merges it, a column dropped or renamed); **a block written the new way is not read by 2.11**, so take a backup before going back.

- **Creating a columnar index no longer takes time quadratic in the rows.** `POST …/columnar/:collection/index` wrote its entries a row at a time, each row reading the list of its value back, adding itself and writing the list again: 0.8 s for 20,000 rows, 11.7 s for 80,000, and more than a minute for 200,000, with the collection's writes held meanwhile. The entries are now built in memory and written in one batch with the schema: 6 ms for 20,000 rows, 17 ms for 80,000, and on a million rows 0.2 s for a hash index over five values and 2.1 s for a sorted index over a million. An index is also written whole or not at all, where a failed write used to leave part of one.

- **A columnar collection takes a third less memory.** The blocks of a columnar collection are kept decoded in memory with the ids of their rows, and each id was a string of 36 characters: about 70 bytes a row, half of what a row of a few columns takes. Ids that are UUIDs written the usual way, which is what the server generates, are now kept as their 16 bytes; a block holding any other id keeps texts. Measured on ten million rows of six columns: 1.40 GB of resident memory before, 0.90 GB after, the same query rates and load time. Nothing changes on disk, where ids are still stored as text.

### Removed

- **Removed: the `minmax` columnar index type.** It kept the smallest and largest value of every 1,000 rows so that a range could skip chunks. Every block now keeps the bounds of its numeric columns and a range skips the blocks they rule out with no index, so the index was no longer read. `POST …/columnar/:collection/index` with `"index_type": "minmax"` answers `400`; a collection that still holds one loses it the first time it is loaded (its column is left with no index, which is how it already answered), and a peer on an older version that logs one is not an error. **Fixed with it:** dropping a `bitmap` or `bloom` index left its entries on disk, and a `bitmap` index created again on the column answered an equality from the entry of a value no row held any more: `POST …/query` returned rows holding another value.

### Fixed

- **An import no longer drops the last line of a file without a final newline.** `POST /_api/database/:db/collection/:name/import` read a JSONL file line by line and threw away whatever followed the last newline: the last document of a file that does not end with one was neither imported nor counted as failed (`{"count": 2, "failed": 0}` for three documents). It is now imported like the others. The answer also carries `error` when something failed, the reason the first document or batch was refused, which was only in the server's log.
## [2.11.0](https://github.com/solisoft/solidb/compare/v2.10.4...v2.11.0) (2026-11-16)

Columnar collections store their rows in blocks and answer aggregations
from arrays, replicate to the other nodes, and take deletes and SDBQL
inserts; time series collections get column blocks. Benchmarks against
ClickHouse, DuckDB, QuestDB and TimescaleDB are in `benchmarks/compare`.
One behaviour change: a columnar insert is checked against the schema,
see the first entry of "Changed".

### Added

- **`SOLIDB_WORKER_THREADS`.** Sets the number of async worker threads; unset, there is one per CPU as before. With as many workers as CPUs and fewer busy connections than that, a worker that finishes a request finds nothing to run and goes to sleep, and the next request pays for waking it. Measured on 8 hardware threads with 6 workers instead of 8: single inserts from 8 clients went from 219,000 to 275,000 a second; at 32 clients point reads went from 822,000 to 717,000 a second and index reads lost 17%. It is a setting for a server with a few busy connections, which is why it is not the default.

- **Column blocks: time series aggregations that read arrays, not documents.** A `timeseries` collection can declare a time field and the fields its aggregations read (`PUT /_api/database/:db/collection/:name/blocks`). The documents stay the source; beside them, the declared fields of each range of points are kept as arrays, sealed as points arrive and merged up to 65,536 points per block. A `FOR … FILTER … COLLECT … AGGREGATE` that filters on the time and on string fields and groups by fields or by `TIME_BUCKET` is answered from them, with the same results as from the documents (integer sums stay integers, float sums are exact). A block is thrown away when a document of its range is written or deleted, and one read from disk is checked against its documents' keys before it is used. See [Time Series › Column Blocks](https://solidb.solisoft.net/docs/timeseries#blocks).

- **Rows of a columnar collection can be deleted.** The only way to remove a row was to drop the collection. `DELETE /_api/database/:db/columnar/:collection/row/:id` deletes one row, `POST …/columnar/:collection/delete` deletes by `ids` or by `filter` (a comparison, or an `and` / `or` of them) and returns the count, and `PUT …/columnar/:collection/truncate` (Admin) empties the collection and keeps its columns. A block that loses rows is written again once per call. The driver has `delete_columnar_rows` and `truncate_columnar`. All three replicate. See [Columnar › Deleting Rows](https://solidb.solisoft.net/docs/columnar#deleting).

- **A columnar query orders and pages over HTTP.** `POST …/columnar/:collection/query` took a single comparison and a `limit`; `order_by` and `offset` were ignored without an error, and `{"and": […]}` was refused. It now takes what the driver's query takes: `columns` (all of them when left out), a `filter` that is a comparison or an `and` / `or` of filters, `order_by` (`"column"` or `"column DESC"`, on a returned column), `offset` and `limit`. The driver's `query_columnar` gains `offset`.

- **SDBQL inserts into a columnar collection.** `INSERT {…} INTO metrics` and `FOR e IN events INSERT {host: e.host, value: e.ms} INTO metrics` used to answer that the collection did not exist; rows went in only through `POST …/columnar/:collection/insert`. The rows of the query are now inserted in one call, checked against the schema, sealed as blocks when there are 4,096 or more, and replicated; `inserted` in the response counts them. Not in a transaction, with no `OPTIONS` and no `RETURN NEW`. `UPDATE`, `UPSERT` and `REMOVE` on a columnar collection are refused with a message that says so (`501`) instead of `CollectionNotFound`.

### Changed

- **A columnar insert is checked against the schema.** A columnar collection stored whatever a row held: a string in an `int64` column, no value in a column that is not nullable, a column the schema does not have; a row that was not an object was skipped without an error, and an unknown column type at creation (`"decimal"`) silently became `string`. An insert is now refused as a whole with `400`, naming the row and the column (`row 1: column 'cpu' is float64, got a string`), and so is a collection with an unknown type. An integer in a `float64` column is accepted and stored as a float (`3` is read back as `3.0`), which keeps the column in one array. **Behaviour change:** columns are created `nullable: false` unless the request says otherwise, so an application that left such columns out of its rows must now declare them `"nullable": true` in a new collection, or send a value. Rows already stored, and rows received from another node, are untouched. `"indexed": true` in a column definition is ignored: it marked the column without building an index, and `POST …/index` then refused to build one.

- **Columnar collections store their rows in blocks.** A row of a columnar collection used to be one key per cell, read with one point read per cell: every query took time proportional to the whole collection, whatever it asked. Rows now live in blocks of up to 65,536, one typed array per column (integers, floats, dictionary-coded strings, booleans, with a null mask), and the newest few in a tail. Existing collections are converted the first time they are loaded. A `FOR … FILTER … COLLECT … AGGREGATE` that compares columns with constants, groups by columns and aggregates with `COUNT`, `SUM`, `AVG`, `MIN` or `MAX` is computed over the arrays, on several threads, with the same results as before (integer sums stay integers, float sums are exact). The endpoints, the driver commands, replication and dumps are unchanged. A float inserted a few rows at a time is also read back exactly now: it went through JSON text, which lost the last digit of some values.

- **The newest point of a series is read from the column blocks.** `FOR p IN c FILTER p.series == @s SORT p.time DESC LIMIT 1 RETURN …` over a time series collection with column blocks, sent over the driver, is answered from the blocks when they hold every document (nothing written since the last seal), the series is the blocks' one string field and the `RETURN` reads only their fields: the series is a run of rows ordered by time, and its last row is the answer, with no index walked and no document read. When two points of the series share the newest instant, when a `FILTER` beyond the equality does not keep the newest row, or while points wait to be sealed, the index answers as before, with the same result. Measured on the time series benchmark: 59,453 → 70,900 requests a second at one client, 308,119 → 394,000 at eight.

- **Column blocks are sealed several at a time behind a bulk load.** The thread that seals blocks behind the writes built one block at a time, about 800,000 points a second, while a bulk load writes faster than that: at the end of a load of 8.64 million points, 1.9 of its 6.5 seconds were spent waiting for that thread. When whole blocks wait, it now reads them in one pass and builds them on several threads (half the processors, the rest being the writers'), and `POST …/blocks/seal` does the same on all of them. That load went from 1.32 to 1.58 million points a second. A block still ends where the next one starts and is still thrown away by a write that falls in it.

- **Time series inserts over the driver are stored without being decoded.** An `insert` or `bulk_insert` sent over the driver is stored straight from the client's MessagePack when the collection allows it, which until now meant a plain `document` collection only. A `timeseries` collection stores the same thing and now takes that path too; an update is still refused, with the same message. And a document that arrives without a `_key` gets a key made for it (a UUIDv7), which no stored document can hold: the write no longer reads the key back first. Measured on the time series benchmark: single inserts 63,040 → 67,150 a second at one client and 271,524 → 282,456 at eight.

- **A driver connection stays awake for its next request.** A worker thread with nothing to run goes to sleep, and the request that arrives next pays for waking it: measured on single inserts from 8 clients, one futex call per request and a server using 3.5 of its 8 threads. A connection that was answered within 40 µs now waits that long for its next request without sleeping, as long as the connections sending requests are no more than the worker threads. On the time series benchmark at 8 clients, single inserts went from 218,524 to 271,524 a second and the latest point of a series from 285,331 to 306,936; at one client every row gained 2 to 9%. The price is processor time: one client asking without pause keeps a core busy where it used half of one. With more connections than workers nothing changes.

- **A COLLECT served by a compound index no longer decodes documents.** `FOR d IN c FILTER d.a == x AND d.b >= y COLLECT … AGGREGATE …`, where an index on `[a, b]` serves the FILTER, folds the documents the index names from their stored bytes instead of building each one as a row. EXPLAIN reports it as `COLLECT folded into the index read`.

### Fixed

- **Columnar collections reach the other nodes.** Creating or dropping a columnar collection was never written to the replication log, and nothing sent over the driver was: a peer did not have the collection, so the rows it received from `POST …/columnar/:collection/insert` were dropped with a warning. Create, insert and drop are now logged from one place for HTTP and the driver, and a peer applying a create also creates the storage behind it, with the compression the origin was asked for. An index created or dropped on a column is replicated too, and built on each node from its own rows (a node still on an older version refuses a batch that carries one: upgrade every node before creating columnar indexes). Replaying a log over a collection that is already there leaves its rows alone. A node that joins is now sent each columnar collection whole by the full sync — its definition, its rows under their ids, then its indexes — so one created before this version, or while the node had no peer, arrives too; the operations the snapshot already reflects are not replayed from the logs afterwards. Both nodes of a full sync must run this version for that: an older serving node sends no columnar collection, and the joining node then replays the logs as before.

- **A columnar index no longer hides the rows inserted after it.** An index on a column of a columnar collection is written when it is created and names rows by their position. Nothing kept it up afterwards, so `POST …/columnar/:collection/query` and `…/aggregate` filtered on a column with a `sorted`, `hash`, `bitmap` or `bloom` index never returned a row inserted later (present in every version that has columnar indexes). The collection now records how many rows each index holds: the rows after them are compared directly, and a delete or a replicated row with an older id, which move positions, shorten what the index answers for. A filter returns what it returns with no index, whatever was written since. An index made by an earlier version is not used until it is dropped and created again, and an index made before a large load only speeds up the rows it holds: recreate it after the load.

- **An `and` of columnar filters no longer loses rows.** In a columnar filter `{"and": [a, b]}` (the driver's `query_columnar` and `aggregate_columnar`, and now the delete by filter), each condition after the first was only evaluated on as many leading rows as the conditions before it had kept: of four rows where `s == "c"` matched two, `v > 4` was asked about the first two rows only, and the matching third row was never returned. Each condition is now evaluated on every row.

- **No dead write-ahead log kept beside a large write buffer.** On the solistore engine a retired log file was kept at its full length to be written over, which with a 2 GB write buffer was 1.5 GB of log per file left on disk after everything had been flushed. Above a 256 MiB buffer the file is now removed.

## [2.10.4](https://github.com/solisoft/solidb/compare/v2.10.3...v2.10.4) (2026-11-14)

Graph traversals and shortest paths several times faster, and a graph
benchmark against Neo4j, Memgraph and ArangoDB (`benchmarks/compare/graph.sh`).
An edge collection gets two more indexes, and an unweighted `SHORTEST_PATH`
may return a different path of the same length: see "Changed".

### Changed

- **Graph traversals and shortest paths are several times faster.** On
  20,000 vertices and 200,000 edges (solistore, one client, short runs; the
  full benchmark is `benchmarks/compare/graph.sh`): the vertices within two
  hops in 36 µs where 2.10.3 took 560, within three hops in 0.27 ms where
  it took 7.3, a shortest path in 27 µs where it took 10.8 ms.
  - An edge collection gets two more indexes, on `[_from, _to]` and on
    `[_to, _from]` (at creation, or at the first traversal of a collection
    that predates this). Their entries hold both ends of an edge, so a
    vertex's neighbours are read without its edge documents. An edge write
    maintains four index entries where it maintained two.
  - A breadth-first traversal that binds no path goes level by level: the
    edges of a whole level, then its vertices in one batched read. Only the
    fields the query reads of the vertices and the edges are decoded.
  - `SHORTEST_PATH` without a weight searches from both ends at once. It
    returns a shortest path, not necessarily the one a search from the
    start would have found first.
  - The neighbourhoods, vertices and edges a traversal reads are kept
    between queries, per collection. A write to one document drops what
    was kept of it and, for an edge, of the neighbourhoods of its two ends;
    a batch, a truncate or an index change drops the collection's:
    `SOLIDB_GRAPH_CACHE_MB` megabytes per map at most (256 by default, `0`
    turns it off).

## [2.10.3](https://github.com/solisoft/solidb/compare/v2.10.2...v2.10.3) (2026-11-14)

Path searches that read the edge index instead of the whole edge collection,
and a timeseries prune that stops at its cut-off.

### Fixed

- **`SHORTEST_PATH` no longer reads the whole edge collection.** It,
  `ALL_SHORTEST_PATHS`, `K_SHORTEST_PATHS` and `K_PATHS` loaded every edge
  into memory for each start vertex, then looked through all of them at every
  step of the search. On 10,000 vertices and 100,000 edges a shortest path
  ran into the query time limit (44 to 80 s); it now answers in 0.2 to 0.4 s,
  reading each visited vertex's edges from the `_from` / `_to` index as a
  traversal does. More than 5,000,000 edges no longer fail the query.
- **Pruning a timeseries collection stops at the cut-off.** It read every
  key of the collection and held every key to delete in memory. Documents
  are keyed by time, so it now stops at the first one recent enough and
  deletes in batches of 10,000: with nothing to prune among 1,000,000
  points, 6 ms instead of 399 ms. The docs described a prune "handled at the
  storage engine level" that the code never had; they now say what it does.

## [2.10.2](https://github.com/solisoft/solidb/compare/v2.10.1...v2.10.2) (2026-11-14)

A transaction's queries see its own writes, and a transaction waiting for a
lock is no longer overtaken until its wait runs out.

### Added

- **A transaction's queries see its own writes.** A document read by key
  already read as the transaction staged it (2.9.4); a scan, a FILTER served
  by an index, a sorted page, a count, a COLLECT, a join or a subquery read
  committed data only: after an `INSERT`, `FOR d IN c FILTER d.field == @x`
  in the same transaction did not find the document, an updated one showed
  its old value, a deleted one was still there. They now read the stored
  documents with the transaction's writes laid over them, at every isolation
  level, over HTTP and the driver. Once a transaction has written to a
  collection, its queries on that collection scan it instead of reading an
  index, until the commit. Not covered: `FULLTEXT`, vector and geo searches,
  graph traversals over the edge index, and `AS OF` reads.

### Fixed

- **A transaction that waits for a document lock is no longer overtaken until
  its wait runs out.** A release woke the transaction that had waited longest,
  but one that asked before it ran took the lock; under a steady stream of
  writers to one document a waiter could lose every time and be refused with
  "waited 500 ms" although the lock had been free many times over. Once a
  transaction has waited a quarter of `SOLIDB_TX_LOCK_WAIT_MS` (125 ms by
  default), those that arrive queue behind it.
- **The Elixir client declares Jason**, which `SoliDB.AIClient` calls: every
  request with a body raised `UndefinedFunctionError` unless the application
  depended on Jason itself.
- The Rust client's documentation examples compile again, and CI now runs the
  tests of `solidb-client` and `sdbql-core`.

## [2.10.1](https://github.com/solisoft/solidb/compare/v2.10.0...v2.10.1) (2026-11-14)

A statement's writes are all or nothing, UPSERT by a unique index, an index
check, and two fixes for nodes that join a cluster and for TTL indexes. One
change can fail a statement that used to succeed: see "Changed".

### Changed

* **A statement writes all of its rows or none.** Outside a transaction a
  plain `FOR … INSERT`, `UPDATE` or `REMOVE` of 2 to 100 rows wrote one
  document at a time; it is now one batch, as above 100 rows (card #846).
  Above 100 rows, an `UPDATE` row that broke the schema or named a missing
  document was skipped with a log line, and a `REMOVE` of a missing key was
  ignored: both now fail the statement, as they did below 100. Several rows
  updating one document build on each other at any size. Statements with
  `OPTIONS`, `REPLACE`, `UPDATE … RETURN NEW`, `RETURN OLD` on an update or
  a remove, `UPSERT`, and sharded collections stay row by row; so does, up
  to 100 rows, a statement whose written value reads stored data (a
  subquery, `DOCUMENT()`): each row still sees the rows before it.

### Added

* **`UPSERT` by a unique index.** A search that names exactly the fields of
  a unique hash or persistent index (`UPSERT {email: @e} …`) finds its
  document through that index, where it inserted a new document every run.
  `OLD` is bound in the UPDATE expression. An UPSERT whose document is
  created or changed by another writer between its read and its write is
  evaluated again under the document's lock, by key as by unique value: no
  lost update (cards #845, and #799 for unsharded collections).
* **`POST /_api/database/{db}/index/{collection}/check`**, and the driver's
  `check_indexes`: per index, the entries that are missing, those no
  document accounts for, and the unique values held by more than one
  document. Read-only (card #849). `…/foreign-keys/check` now needs Read
  instead of Write.

### Fixed

* **A node that joins a cluster no longer replays an old drop or truncate
  over newer data.** One node's `DeleteCollection` or `TruncateCollection`
  removed or emptied, on the joining node, a collection another node had
  recreated or refilled before the full sync (card #853).
* **A TTL index takes a float timestamp.** A document whose TTL field held
  seconds as a float (`1794500000.0`) never expired, silently. It expires
  like the integer it truncates to (card #850).

## [2.10.0](https://github.com/solisoft/solidb/compare/v2.9.5...v2.10.0) (2026-11-13)

Foreign keys, and a fix for nodes that join a cluster.

### Added

* **Foreign keys.** A collection can declare that a field holds the `_key`
  of a document of another collection of its database, or null:
  `POST /_api/database/{db}/collection/{name}/foreign-keys` with
  `{"field", "references", "on_delete": "restrict" | "cascade" | "set_null"}`.
  A write that names a parent that is not there is refused with a `409` on
  every path (document API, SDBQL, the driver and its raw writes, Lua,
  imports, a transaction's commit, checked as a whole). Deleting a parent is
  refused, deletes its children or sets their field to null, in the same
  atomic write (card #833).
* **References by `_id`, and on edges** (`"by": "id"`, the default for an
  edge's `_from` and `_to`): a deleted vertex no longer leaves its edges
  (card #836).
* `POST …/foreign-keys/check` lists the documents a key would be refused
  for; `GET` lists a collection's keys and those that refer to it.
* Driver commands `list_foreign_keys`, `create_foreign_key`,
  `delete_foreign_key`, `check_foreign_key`, the Rust client's methods, and
  a panel in the admin console (card #838).
* `solidb-dump` writes foreign keys and `solidb-restore` declares them
  after the data, also with `--drop` (card #837).
* On a cluster, a key's definition and the writes a delete cascades into
  are replicated (card #835). Not available on sharded collections.

### Fixed

* **A node that joins a cluster no longer brings back deleted documents.**
  After its full sync it replayed every peer's log from the start, so a
  document inserted on one node and deleted on another reappeared on it.
  The full sync now says how far each node's log is in the copy, and those
  document writes are not applied again (card #844).
* A full sync carries each collection's index definitions and foreign keys.
  A joining node only received those made while the replication log was
  active.
* Deleting an index that serves a foreign key answers the conflict, over
  HTTP and over the driver, instead of "not found".

### Performance

With a foreign key from an order to its customer, on the comparison harness
(a million orders, rocky-build2, medians of three runs): load 437,413
documents per second against 468,173 without, inserts 39,402 per second
against 41,402 at one client and 150,174 against 159,927 at 32; updates of
another field unchanged. PostgreSQL 18.6 with `references`: 223,249 against
297,445, 29,087 against 33,001, 104,942 against 141,266. A collection that
takes part in no key pays nothing.

## [2.9.5](https://github.com/solisoft/solidb/compare/v2.9.4...v2.9.5) (2026-11-12)

SDBQL: four behaviours that surprised while writing queries by hand. Two
of them change what a query that used to succeed answers.

### Changed

* **The sum of integers is an integer.** `SUM([5, 10])` answers `15`, not
  `15.0`; so do `COLLECT … AGGREGATE s = SUM(d.n)` and `SUM(d.n) OVER (…)`.
  One float among the values makes the sum a float. `SUM` of no number is
  `0` (it was `-0.0`). A typed client that read the sum of an integer field
  as a float has to accept an integer.
* **A mistake in a `FILTER` fails the query.** A function that does not
  exist or a bind variable that was not sent dropped every row and the
  query answered `[]` with success (card #794). Row-level evaluation errors
  still only drop their row.

### Fixed

* **A traversal started from an `_id` or a document** finds its edges:
  `OUTBOUND c._id follows` returned nothing, `_id` carrying the database and
  edges not (card #819). Edges written with `_from: a._id` are followed.
* **Any keyword is a field name, as written**: `{on: 1}`, `{to: x}`, `d.to`.
  `{sort: 1}` made a field `order`, and `d.order` read the field `sort`.

## [2.9.4](https://github.com/solisoft/solidb/compare/v2.9.3...v2.9.4) (2026-11-11)

Transactions: the two upper isolation levels check what was read, locks
wait, and durable commits cost less at one client and at many.

### Features

* **`repeatable_read` and `serializable` check what a transaction read.**
  The two levels were accepted and behaved as `read_committed`. What a
  transaction's queries read is now recorded and checked at commit: a
  document read by key must still be at the revision read (or still
  absent), a collection read by a scan or an index must not have been
  written since. Otherwise the commit is refused with a `409` and nothing
  is written. Elle finds both levels serializable on the fault harness's
  append workload. `read_committed`, the default, is unchanged. Columnar
  and sharded collections cannot be read in a transaction at these levels.
* **A transaction waits for a document lock.** A lock another transaction
  held was refused at once with a `409`. It is waited for, up to 500 ms
  (`SOLIDB_TX_LOCK_WAIT_MS`; `0` keeps the old behaviour); a deadlock is
  refused at once. At `read_committed`, an `UPDATE d WITH {n: d.n + 1}`
  whose document changed while it waited is evaluated again on the current
  document. Writes at the two upper levels do not wait. Transactions that
  take contended documents in different orders deadlock: write them in
  one order. Card #797.
* **A query reads its transaction's own writes by key**, at every level,
  over HTTP and over the driver. Scans and index reads still see committed
  data only.

### Performance

Bank benchmark, every commit fsynced, in containers of 8 CPUs
(`benchmarks/compare`, `results/2026-11-10` and `2026-11-11`).

* **Durable commits in groups** (solistore engine, card #804). Under load
  a driver connection prepares its commit and hands it to one thread,
  which writes every commit waiting as one batch with one fsync; no
  connection thread sleeps through an fsync. A busy server also looks at
  its sockets every 4 tasks instead of every 61
  (`SOLIDB_IO_POLL_INTERVAL`). 32 clients: 85,820 → 108,620 transfers a
  second in one request, 57,170 → 71,740 over five round trips, 28,320 →
  35,070 among 10 hot accounts. `SOLIDB_TX_GROUP_COMMIT=0` turns it off.
  Reads at 32 clients: point reads +13%, a longer p99 for index reads
  (240 → 350 µs; card #818).
* **A durable commit stays on its worker while the server is quiet.** One
  client: 13,920 → 18,460 transfers a second in one request (median 58 →
  51 µs), 7,290 → 9,730 over five round trips.
* **Locks that wait**, 10 hot accounts, 32 clients: 16,990 → 27,330
  transfers a second in one request, p99 42 → 5.4 ms, no transfer refused.
* **solistore 0.4.0**: the leader of a small fsynced group inserts its
  members' writes and wakes them once; a WAL file is allocated ahead of
  its writes; cached blocks are read without the cache's lock.
* **Cheaper transactions**: a commit moves each document instead of
  copying it; `run_transaction` is decoded straight off its frame; a
  sorted page with a `DOCUMENT()` per row reads them as one batch; an
  index-ordered read plans faster.

## [2.9.3](https://github.com/solisoft/solidb/compare/v2.9.2...v2.9.3) (2026-11-10)

Transactions in one request over the driver, cheaper transactions and
fsynced writes, and a SQLite fix in the Rust client.

### Features

* **A transaction in one request over the driver: `run_transaction`.** The
  server begins it, runs the steps in order (`insert`, `update`, `delete`
  or `query`, each as inside `transaction_command`) and commits. A step
  marked `require_rows` whose query returns no row rolls it back and the
  answer says which (`{"committed": false, "stopped_at": i}`); a failing
  step rolls it back and its error names the step. The Rust client has
  `run_transaction(db, steps)` with `TransactionStep::query` / `insert` /
  `update` / `delete` and `TransactionOutcome`. A money transfer is one
  round trip instead of five: on the bank benchmark, see the numbers in
  `benchmarks/compare/README.md`. Card #797.

### Performance

* **A transaction's writes stay values from staging to commit.** A staged
  update is read straight from the stored bytes into the value it is staged
  as, merged with the changes there, and written at commit from that value
  (`serialize_api_value`, byte for byte what the `Document` path wrote),
  where it used to go through a `Document` and back three times: timestamps
  parsed and formatted, every field cloned. The commit also checks a
  document's revision from the stored header instead of reading it whole.
  On the bank benchmark, CPU per one-request transfer 81–83 → 76–77 µs at
  one client and 110 → 104 µs at 32; 12,300 transfers/s at one client
  (p50 64 µs), 66,400 at 32.
* **solistore 0.3.2: fsynced writers wait without spinning.** A writer
  waiting for its group's fsync is woken alone by the leader that decided
  for it, the lead is handed to the next writer in line, and the members
  of a group being fsynced sleep instead of yielding the CPU in a loop. At
  32 fsynced writers (`SOLIDB_DURABILITY=full`) it halves the CPU per
  write (inserts 63–65 → 33–35 µs, updates 67 → 33–34 µs) and adds 5–6%
  of throughput with a lower p99 (inserts 89,858–93,320 → 94,609–99,929/s
  on 100,000 orders); one writer is unchanged. Card #798.
* **Driver transactions keep the async workers free.** The commit, which
  waits for its fsync, runs under `block_in_place`, so the other
  connections of that worker are not held up behind it; and a staged query
  that reaches documents only by key (`FOR d IN c FILTER d._key == @k …
  UPDATE …`, a single `INSERT`) runs inline instead of going through the
  blocking pool and back. About 10% less CPU per transfer at 32 clients.

### Security

* **The Rust client bundles SQLite 3.54** (`rusqlite` 0.40 → 0.41,
  `libsqlite3-sys` 0.39): RUSTSEC-2026-0459 / CVE-2026-119375, where SQLite
  before 3.54.0 could return uninitialised page-cache memory when opening a
  database beside a `-wal` of another page size. It concerns the client's
  offline sync only; the server does not link SQLite. `openssl` 0.10.82
  (RUSTSEC-2026-0463, `aes::unwrap_key`, which SoliDB does not call) on the
  Linux TLS path. Card #791.

## [2.9.2](https://github.com/solisoft/solidb/compare/v2.9.1...v2.9.2) (2026-11-09)

Transactions over the native driver can run queries that write, which
roughly doubles durable transaction throughput against the HTTP API.

### Features

* **A query that writes runs in a driver transaction.** Sent inside
  `TransactionCommand` (every SDK does so between `begin_transaction` and
  the commit), its writes are staged on the transaction as through
  `POST …/transaction/{id}/query`, with the same revision guard (an
  `UPDATE` computed from a document that changed since the query read it
  fails the transaction with a conflict); the driver used to refuse it.
  A conditional write such as a debit filtered on the balance can now go
  over the MessagePack protocol instead of HTTP: on the bank benchmark
  (`benchmarks/compare/bank.sh`, every commit fsynced, solistore), a
  transfer of five round trips went from 4,064 to 7,442 per second at one
  client (p50 236 → 131 µs), 19,218 to 37,864 at 32, and 5,142 to 9,280
  among 10 hot accounts (PostgreSQL 18: 10,555, 67,383 and 8,339), every
  check clean. Card #797.

## [2.9.1](https://github.com/solisoft/solidb/compare/v2.9.0...v2.9.1) (2026-11-09)

Correctness fixes found by the fault harness (`faults/`, card #792): SDBQL
`UPDATE` no longer loses concurrent writes, and the client SDKs'
transactions now contain their writes.

### Bug Fixes

* **`UPDATE d WITH {n: d.n + 1}` no longer loses concurrent updates** (card
  #796). The `WITH` value was computed from the document as the `FOR` read
  it, then written under the key's lock without checking the document was
  still that version, so a write in between was overwritten. Measured with
  `faults isolation` (10 clients, 8 hot keys, 10 s): 24,785 of 405,507
  committed appends lost through `/cursor`, and 8,112 of 125,047 inside
  transactions at `serializable` (the level changed nothing). When the `UPDATE` (or
  `REPLACE`) names a document the query read, the write now carries its
  `_rev`; if the document moved on, the row is evaluated again under the
  key's lock, its `FILTER`s and `LET`s and then `WITH`, and skipped if it no
  longer passes, so two queries claiming `FILTER d.status == "pending"`
  cannot both take a job. A pipeline that cannot be re-run for one row (a
  nested `FOR`, `COLLECT`, a join, an expression that writes) fails with a
  conflict (409) instead. Inside a transaction the stale write is refused
  with a conflict. One statement updating a document from several rows now
  builds on each row's write instead of keeping the last. 0 lost appends
  after the fix, throughput within 2%; tests/sdbql_update_guard_tests.rs.
* **Rust client: a transaction's writes now go into it.** `begin_transaction`
  kept the transaction's id and nothing else: `insert`, `update` and `delete`
  went out as plain commands, so they applied at once and survived a
  `rollback` (which answered Ok), and on a pool of connections (`connect()`
  opens four) the `commit` landed on a connection that did not know the
  transaction ("Transaction not found"). While a transaction is open they are
  now sent as `TransactionCommand` on the connection that began it, a
  read-only query runs there too, and `bulk_insert`, `batch` and a second
  `begin_transaction` are refused. Found by the fault harness (`faults/`,
  card #792); `tests/driver_client_transaction_tests.rs`.
* **The other SDKs' transactions stage their writes too** (JS, Python, Go,
  PHP, Ruby, Elixir). None of them could send a write inside a transaction:
  `begin_transaction` then `insert` wrote at once. While a transaction is open
  their `insert` / `update` / `delete` / `query` are now sent as
  `transaction_command` (Elixir: through `in_transaction/2` or
  `transaction/3`), on the connection that began it. Fixed on the way, each
  found by the new tests against a 2.9.0 server: the JS, Python and Ruby
  clients logged in only one of their four pooled connections, so three
  requests in four were refused; JS and Python returned no id from
  `begin_transaction`; the Go and Elixir clients returned the server's
  response map as the result and **every error as a success** (Go: an insert
  had no `_key`); the Elixir client did not compile and could not send a
  command (`Msgpax.pack` iodata); every PHP `query` and `explain` failed
  without ext-msgpack (a `stdClass` the required msgpack library refuses); JS
  errors read "[object Object]"; the Python package did not declare
  `requests`. Each SDK has a transaction test against a running server.
* **`POST …/transaction/{id}/query` reads `bindVars`**, the spelling `/cursor`
  takes, as well as `bind_vars`. It read only `bind_vars` and dropped the
  other without a word, and an unbound variable evaluates to null: a filtered
  `UPDATE` sent with `bindVars` matched nothing and reported success.

## [2.9.0](https://github.com/solisoft/solidb/compare/v2.8.0...v2.9.0) (2026-11-09)

Measured with `benchmarks/compare` on rocky-build2 (Ryzen 9 9950X; the
database on 4 cores and 16 GB; 1,000,000 orders; the solistore engine;
every client decoding rows into the same structs), a build of this
release's code against the best of PostgreSQL 18, MongoDB 9, ArangoDB 3.12
and SurrealDB 4, at 32 clients: bulk load from 8 connections 476k
documents/s (PostgreSQL 302k); a key read 742k/s (378k); an indexed
equality of ~10 documents 224k/s (177k); a one-day window sorted and
limited 114k/s (68k); the same joined to customers 72k/s (44k); an update
189k/s (MongoDB 115k); a full-scan COLLECT over 1M orders 36 ms
(PostgreSQL 70 ms). Still behind: the join at one client (76 µs against
PostgreSQL's 71) and inserts fsynced before they are acknowledged at 32
clients (83k/s against PostgreSQL's 90k).

### Performance

* **Driver writes are stored from the client's MessagePack.** An insert, a
  bulk insert or a merge update arriving over the native driver is
  transcoded straight into its stored form, only the fields an index reads
  are decoded, and the reply is written from the stored bytes. It used to
  be decoded into a JSON tree, copied, encoded again and freed. A
  collection that needs a decoded document (a schema, versioning, a vector
  index) and an active replication log keep the old path. Server CPU per
  operation on solistore: bulk load 14.4 → 8.0 µs per document, inserts at
  concurrency 32 33.0 → 28.3 µs. The write locks hash keys with SeaHash
  instead of SipHash, and index keys of string fields are sized once.
* **Reads copy and evaluate less.** A whole document is copied into a
  response as runs of its stored entries instead of key by key; an
  index-ordered `FILTER … SORT … LIMIT` checks its FILTER on the stored
  bytes; a `LET v = DOCUMENT(id)` read only as `v.field` fetches those
  fields alone. Server instructions per request: key read −12%, indexed
  equality −15%, sorted window −26%, join −17%.
* **A full-scan `COLLECT` splits across threads on solistore too**, now
  that solistore has snapshots and split points: grouping 1M orders by
  status takes 64 ms on 4 threads, where it took 394 ms on one.
* **solistore 0.3.1**: point reads 37–55% faster, a multi-get read as one
  batch, full scans twice as fast warm, and writes past the level-0
  trigger slowed gradually instead of sleeping 1 ms per commit group
  (sustained-insert p99 2.3 → 0.7 ms).
* **The Rust client in `clients/rust-client`** reads each response into a
  kept buffer with one `recv` and decodes it by hand: ten orders −15% at
  the median, twenty −13%, a quarter fewer client instructions.

### Changed

* **Parsed queries are kept by their exact text**: up to 1,000 texts and
  4 MiB, the least recently used quarter evicted past either, texts over
  16 KiB never stored. A value spliced into the text misses every time, so
  values belong in bind variables. `/metrics` has
  `solidb_query_parse_cache_hits_total`, `_misses_total` and `_entries`.
* **Connections on the multiplexed port set `TCP_NODELAY`**, so a response
  that leaves in several writes no longer waits for the client's delayed
  ACK.

### Bug Fixes

* **Two query texts could share one parsed tree.** The parse cache was
  keyed by a 64-bit hash of the text with fixed keys, so two texts that
  collided, or a text crafted to collide, ran the other's query. It is
  keyed by the text itself.

## [2.8.0](https://github.com/solisoft/solidb/compare/v2.7.3...v2.8.0) (2026-11-08)

Measured with `benchmarks/compare` on rocky-build2 (Ryzen 9 9950X; the
database on 4 cores and 16 GB; 1,000,000 orders; the solistore engine),
2.7.3 → this release, against the best of PostgreSQL 18, MongoDB 9,
ArangoDB 3.12 and SurrealDB 4: bulk load from 8 connections 116k → 410k
documents/s (PostgreSQL 291k); a key read at concurrency 32 563k → 699k/s
(366k); an indexed equality of ~10 documents 112k → 179k/s (170k); a one-day
window sorted and limited 24k → 85k/s (67k); the same joined to customers
20k → 54k/s (47k); an update 113k → 183k/s (MongoDB 112k).

### Performance

* **Document writes cost about half the CPU, and concurrent bulk inserts
  into one collection no longer run one at a time.** Document keys are now
  locked one by one instead of in 256 striped mutexes, of which a batch of
  1,000 keys took nearly all. Index maintenance reads only the indexed
  fields; the schema and vector-index definitions are cached; change events
  are built only when someone subscribes; a bulk insert serialises its
  documents and builds its index entries before taking the locks and checks
  existence with one multi-get; the native driver decodes write commands
  directly; and a deferred replication log no longer costs a JSON encoding
  per write. Cycles per operation: bulk load −50 to −60%, insert −37 to
  −57%, update −32 to −45%.
* **Index reads over the driver are copied from the stored bytes more
  often, and small ones skip the blocking pool.** An equality read through
  an index that names at most 64 documents is answered on the connection's
  worker. A `FILTER … SORT f LIMIT n` read in index order and returning
  documents or their fields is copied from the stored bytes, each candidate
  checked against the FILTER on a decode of only the fields it reads; when
  it returns computed rows (`LET c = DOCUMENT(…) RETURN {…}`), each row
  decodes only the fields the query uses. Server CPU per request on
  solistore: equality −33%, key read −27%, sorted window −79%, join −65%.
* **A full-scan `COLLECT` reads its fields from the stored bytes, and on
  RocksDB splits the scan across threads.** When the group keys and
  aggregate arguments are fields of the loop variable and each FILTER
  compares a field with a constant or a bind variable, they are read
  straight from the stored MessagePack and no document is decoded (EXPLAIN:
  `reading only amount, status from the stored bytes`): about 6,400 → 2,800
  instructions per document. On engines with snapshots (RocksDB today), a
  collection of 65,536 documents or more is split into key ranges read at
  one snapshot and merged, when every aggregate merges exactly (COUNT, SUM,
  AVG, MIN, MAX, COUNT_DISTINCT, BIT_*): 1,264 → 270 ms for 1M orders on 4
  cores, with the same answer as one thread. New setting
  `SOLIDB_SCAN_THREADS` (default: the CPUs the process may use; `1` turns it
  off). Storage scans now borrow the engine's bytes instead of copying each
  key and value.

### Changed

* **The block cache is sized from the memory available.** In production it
  defaults to 40% of (memory − 1 GiB), at least 64 MiB, where memory is the
  process's cgroup limit when there is one, else the host's total: 6 GiB in
  a 16 GiB container, 25 GiB on a 62 GiB host. It was a fixed 512 MB. On a
  host shared with other services, set `--block-cache` /
  `SOLIDB_BLOCK_CACHE`; `--dev` keeps 128 MB. The startup log says how much
  and why; `/metrics` has `solidb_block_cache_capacity_bytes`.
* **`SUM` and `AVG` add exactly and round once**, in `COLLECT … AGGREGATE`
  and on arrays, so the result no longer depends on the order of the
  values (which a parallel scan needs). Ten `0.1` now sum to `1.0` (was
  `0.9999999999999999`); `AVG([0.1,0.2,0.3])` is `0.19999999999999998` (was
  `0.20000000000000004`). `SUM([])` is still `-0.0`; the `+` operator is
  unchanged.

### Bug Fixes

* **A driver `update` with `merge: true` could lose a concurrent write.** It
  read the document outside its lock and wrote back every field from that
  read; it now reads and writes under the lock.
* **A write racing an index creation could keep the old index
  definitions** until the next index change, leaving documents out of the
  new index.

## [2.7.3](https://github.com/solisoft/solidb/compare/v2.7.2...v2.7.3) (2026-11-08)

### Performance

* **A two-sided range is read as one interval, and `SORT … LIMIT` on its
  field in index order.** `FILTER o.created_at >= @lo AND o.created_at < @hi`
  on a single-field index read every entry on one side of one bound and
  checked the other per row; it now reads only the entries between the two
  bounds, whatever the operators, their order, or the side the field is on.
  With `SORT o.created_at DESC LIMIT 20` the interval is walked from its
  upper end and the walk stops at the 20th row that passes the FILTER. On
  1,000,000 orders, a one-day window: 2.2 s → 0.11 ms sorted and limited,
  5.3 ms for all 1,370 rows, 0.18 ms joined to the customers. Thirty-two of
  those queries at once used to get the server OOM-killed in 16 GB. A
  compound index read in SORT order is now bounded by the sort field's
  ranges too. The walk is taken only when no other index read of the FILTER
  counts fewer entries, and falls back to read-and-sort for several sort
  keys, a hint, a sparse index with a range that admits null, or an array or
  object in the range.
* **A full-scan `COLLECT` groups documents as it reads them.**
  `FOR x IN c [FILTER … | LET …]* COLLECT …` read the whole collection into
  rows before grouping, so memory grew with the collection: 100,000 orders
  of 500 bytes got a server in a 1 GB container OOM-killed answering a
  five-group query, and a collection larger than
  `SOLIDB_MAX_INTERMEDIATE_ROWS` could not be aggregated at all. Each
  document is now decoded, filtered, folded into its group and dropped, and
  only the fields the clauses read are decoded. Memory is one row per group
  plus what `INTO` and the list aggregates keep, which the ceiling still
  bounds; the documents read no longer count against it. On 1,000,000
  orders, `COLLECT status … AGGREGATE COUNT(), SUM(amount)` went from 6.2 s
  and 5.7 GB of extra memory to 0.92 s and none. A FILTER served by an
  index, a columnar, sharded or search-view source, and `SYSTEM_TIME` or
  valid-time loops keep the previous path; a row policy is applied per
  document.

### Bug Fixes

* **The Docker image starts, listens and stops.** Every image published
  from v2.5.0 to v2.7.2 exited at once: its base, `debian:bookworm-slim`
  (glibc 2.36), was older than the host the release binary is built on
  (glibc 2.39). The base is now `debian:trixie-slim`. Once started, the
  server would have bound loopback, which a published port cannot reach;
  the image now sets `SOLIDB_HOST=0.0.0.0`, as the k8s manifests do. And
  `sh -c` no longer swallows `docker stop`'s SIGTERM: the server is PID 1
  and shuts down cleanly. The release job now runs the image (version,
  `/_api/health` on the published port, a clean stop) before pushing it.
* **A `LIMIT` after a `COLLECT` limits the groups.** With no `SORT` and no
  `FILTER`, `FOR d IN c COLLECT k = d.k LIMIT 2 RETURN k` grouped only the
  first two documents, and `COLLECT WITH COUNT INTO n LIMIT 1` counted one
  document. EXPLAIN made the same mistake.
* **EXPLAIN reports what runs after an index read and through a
  `COLLECT`.** It listed `filters: []` after an index read and counted
  every row the index returned as returned; the FILTERs now run and are
  listed with the rows they kept. `documents_returned` counted the rows
  before grouping; it now counts the groups. An index-ordered read reports
  the rows it read and the walked range's entries as `estimated_rows`.
* **A projected scan reads `doc["a.b"]` correctly.** That expression reads
  the key `a.b`, or the path `a` → `b` when the key is absent. A scan that
  decoded only the fields a query reads kept `a.b` and dropped `a`, so the
  path read null.

## [2.7.2](https://github.com/solisoft/solidb/compare/v2.7.1...v2.7.2) (2026-11-05)

### Features

* **EXPLAIN without running the query: `"analyze": false`.** EXPLAIN runs
  the query to time each step, so explaining a slow query cost as much as
  running it. `POST …/explain` with `"analyze": false` builds the plan
  without reading a document or writing anything: each loop, its
  subqueries' included, gets the access the planner chooses for its FILTER
  (`"estimated": true`), an index-ordered SORT is named, timings and counts
  are zero, and the response carries `"plan_only": true`. `analyze`
  defaults to `true`, so existing callers see no change.
* **The planner reads the cheapest index, not the first that applies.**
  When two or more index reads could serve a FILTER (a compound index, a
  single-field equality, `IN`, prefix or range, a trigram, the union of an
  `OR`), it counts the index entries each would read, without loading a
  document, and reads the smallest. Counting stops once a read can no
  longer beat the cheapest so far. On 200k documents,
  `status == "open" AND amount >= x` went from 556 ms (every open row,
  through `status`) to 0.24 ms; `owner_id IN @team AND (a == @x OR b == @y)`
  from 274 ms to 0.26 ms; `amount >= 1000 AND amount < 1100` from 624 ms to
  5 ms. A range from any conjunct is now a candidate, not only the
  first. A trigram read that would step aside for the scan is never chosen.
  EXPLAIN reports the count chosen as `estimated_rows`. Equal counts keep
  the previous order.

### Bug Fixes

* **EXPLAIN follows `indexHint`.** EXPLAIN named the planner's own choice
  even when the loop's `OPTIONS { indexHint }` made the query read another
  index. Both the run and `"analyze": false` now report the hinted index
  when it serves (with no `estimated_rows`: nothing was compared), add a
  warning naming the hint when it cannot, and fail with the query's own
  error when a `forceIndexHint` cannot serve — a warning instead for a
  subquery no row reaches, which the query would only fail on if one did.

## [2.7.1](https://github.com/solisoft/solidb/compare/v2.7.0...v2.7.1) (2026-11-05)

### Bug Fixes

* **A trigram index no longer makes a search slower than the scan.** 2.7.0
  intersected the trigrams' entry lists in alphabetical order, so a term
  holding a common trigram (`CLI` in every "Client …" name) read that list
  in full, once per such trigram: on 200,000 accounts,
  `LIKE(a.name, "%client 1234%", true)` took 220 ms with the index against
  192 ms without. Each list is now counted up to a bound that grows only
  until one trigram fits under it; the rarest list is read and intersected
  with the other short ones: 3.7 ms. When even the rarest trigram is in more
  than a quarter of the collection (`%sarl%` in every "… SARL" name), the
  query scans instead of fetching documents one by one: 232 ms, where 2.7.0
  took 925 ms.

## [2.7.0](https://github.com/solisoft/solidb/compare/v2.6.4...v2.7.0) (2026-11-05)

### Features

* **Trigram indexes for `LIKE "%term%"`.** A search box's
  `LIKE(doc.name, "%term%", true)` could only be scanned. An index created
  with `"type": "trigram"` on one field stores the distinct trigrams of the
  field's text (`LIKE`'s own text: strings as they are, other values
  stringified) and serves both `d.f LIKE p` and `LIKE(d.f, p[, true])`
  whenever the pattern has a literal run of three characters or more: the
  documents holding every trigram are read and the FILTER re-checked.
  Characters are folded (lowercased then uppercased) so case-insensitive
  matches and pairs such as `ß`/`ẞ`, `ſ`/`s`, `σ`/`ς` are never missed. An
  `OR` of such conditions on indexed fields is read as their union. A
  trigram index serves nothing else (`==`, ranges, SORT) and cannot be
  unique or span several fields.

* **Non-sparse indexes: `"sparse": false`.** A regular index leaves out
  documents whose index fields are all null or missing, so `== null`,
  `IN [null, …]`, and `!=` / `NOT IN` with nothing fixed before them could
  only be scanned. An index created with `"sparse": false` (HTTP API and
  replication spec) holds one entry per document, a missing value as null,
  and the planner reads those shapes from it: an equality or `IN` on null,
  the ranges around an excluded value, `<` / `<=` with the null rows
  included, null counts from the index alone, and all-null combinations of a
  compound index. Unique constraints still let several documents hold null.
  Existing indexes, and indexes created without the option, stay sparse.
  `GET …/index/:collection` reports `sparse` for regular indexes.
* **EXPLAIN names the `OR` branch that forces a scan.** When an `OR` is not
  read as a union of indexes, `warnings` gets `optimizer: OR scanned, no
  index serves the branch \`…\` (an index on \`f\` would serve it)`, or
  says no index can serve the condition (a `LIKE "%…%"`, a function call).
  EXPLAIN also writes FILTER expressions as SDBQL (`d.a == 1 OR d.b == 2`):
  comparisons, logical and arithmetic operators, arrays and objects printed
  as the parsed tree (`BinaryOp { left: … }`).
* **EXPLAIN plans a subquery that no row reaches.** On an empty collection,
  or when the FILTER before it matches nothing, a correlated subquery (a
  Soli `includes`, `LET x = (FOR … FILTER x.f == doc.g …)`) was only noted
  in `warnings`. Its loops are now planned from the shape of their FILTER,
  outer values standing in as non-null placeholders, without being run, and
  listed with `"estimated": true` — nested subqueries too.

### Performance

* **An `OR` union no longer reads branches it cannot use.** Each branch is
  planned before any is read; one that no index serves sends the FILTER to
  the scan straight away, instead of after reading the others' rows.

### Bug Fixes

* **An index no longer drops null and missing rows from `<`, `<=` and
  SORT.** A regular index is sparse: a document whose index fields are all
  null or missing has no entry, and SDBQL ranks null below every value. So
  with an index on `f`, `FILTER d.f <= 5` (and `<`, `>= null`) returned only
  the rows with a value, and `SORT d.f ASC [LIMIT n]` — or `DESC` without a
  LIMIT, or with one reaching past the indexed rows — left out the rows
  without one. On `{f:1}`, `{f:null}`, `{}`, `{f:9}`, `FILTER d.f <= 5` gave
  `[k1]` instead of `[k1, k2, k3]`, and `SORT d.f ASC LIMIT 2` `k1, k4`
  instead of `k2, k3`. A sparse index now serves a range only when another
  term rejects null (`f >= 1 AND f <= 5`, `f <= 5 AND f != null`), an
  ascending sort only when every document has an entry, and a descending one
  as long as it does not run out of indexed rows; otherwise the query scans.
  Whether a sparse index holds every document is counted once and cached
  until the collection's next write, so a repeated ascending
  `SORT … LIMIT` stays a read of its first entries. A non-sparse index
  (`"sparse": false`) keeps all of them indexed.

## [2.6.4](https://github.com/solisoft/solidb/compare/v2.6.3...v2.6.4) (2026-11-04)

### Performance

* **A composite index serves its first field alone.** With no single-field
  index on `a`, `FILTER d.a == x` (or `IN`) scanned the collection even when
  a composite index `[a, …]` existed; it now reads that index's `a` prefix,
  and `COLLECT WITH COUNT` / `LENGTH(…)` count it from the index. On 200k
  documents: 174 ms → 19 ms for 5,000 rows, a count 407 ms → 0.9 ms.
* **`!=` and `NOT IN` after the fixed fields of a composite index.**
  `FILTER d.owner_id == @me AND d.status != "Completed"` with an index
  `[owner_id, status]` reads the ranges on each side of the excluded value
  instead of scanning; rows whose `status` is null or missing are still
  returned (188 ms → 2.8 ms).
* **`IN` lists holding `null` in a composite index.** `d.opportunity_id IN
  [null, ""] AND d.account_id IN @keys` with `[opportunity_id, account_id]`
  is read from the index (208 ms → 0.4 ms). A lookup where some combination
  of the fixed values is all null still falls back: such rows are not
  indexed.
* **`OR` is read as a union of indexes** when every branch has one, for a
  FILTER that is an `OR` or has one among its AND'd terms (186 ms → 12 ms);
  rows are deduplicated and the FILTER re-checked.

### Features

* **EXPLAIN shows the paths execution takes.** Subquery loops (`LET`,
  `FILTER`, `RETURN`, nested) are listed after the query's own with a
  `subquery` label, explained against the first row that reaches them.
  `access_type` reports `index_sort` (rows read in SORT order, with
  `sort.index`) and `index_count`, which showed as `full_scan`; a `_key` read
  names `"primary key"`. The admin console shows them.

## [2.6.3](https://github.com/solisoft/solidb/compare/v2.6.2...v2.6.3) (2026-11-04)

### Performance

* **A composite index serves `IN` and a range.** A composite index was used
  only when `==` terms covered every one of its fields, so `FILTER d.state IN
  [...] AND d.run_at <= @now` — Soli's job claim, against the
  `[state, run_at, priority]` index Soli creates for `_jobs` — was served by
  the single-field `state` index and read every pending, scheduled and failed
  job. Leading fields fixed by `==` or `IN`, then one range on the next
  field, are now read as one bounded range of the index per combination of
  values; every FILTER is still re-checked per document. On a 172k-job queue
  with 50 due: 390 ms → 0.21 ms per claim.
* **`indexHint` can name a composite index.** The hint was dropped (and
  `forceIndexHint` failed) unless `==` terms covered all its fields; it is now
  honoured as soon as the FILTER fixes the index's first field.

## [2.6.2](https://github.com/solisoft/solidb/compare/v2.6.1...v2.6.2) (2026-11-04)

### Bug Fixes

* **A composite index serves equality lookups that include `null`.**
  `FILTER d.company == X AND d.archived_at == null` always fell back to a
  full scan, because the composite lookup gave up as soon as one requested
  value was null. Only rows whose indexed fields are all null are left out of
  the index, so the lookup now declines only then. Results are unchanged
  (explicit nulls and missing fields both match, as with the scan). On 500k
  documents: count 3.7 s → 0.1–0.46 s, `SORT … LIMIT 5` 3.8 s → 0.06–0.36 s.

## [2.6.1](https://github.com/solisoft/solidb/compare/v2.6.0...v2.6.1) (2026-11-03)

### Performance

* **`FILTER … SORT … LIMIT` is served from a composite index.** With an
  index `[a, b]`, `FOR d IN c FILTER d.a == x SORT d.b DESC LIMIT n` read
  every matching document, sorted them all and kept n. It now walks the
  index range under `a == x` in `b` order (backwards for DESC), re-checks
  every FILTER per document and stops at offset + n, with results identical
  to the ordinary path (ties in key order). Measured on 500k documents: 1.9 s
  → 3 ms for the first page of a 497k-row tenant sorted by creation date.
* **AND'd equalities are counted from a composite index.** `FILTER d.a == x
  AND d.b == y COLLECT WITH COUNT INTO n` (and the `LENGTH(FOR … RETURN 1)`
  form) read every matching document; a composite index whose leading fields
  are exactly the condition fields now answers it from its entries. Measured
  on 500k documents: 1.6 s → 0.15 s for a 497k-row count, 0.66 s → 7 ms for a
  15k-row one.

## [2.6.0](https://github.com/solisoft/solidb/compare/v2.5.1...v2.6.0) (2026-11-02)

### Performance

* **Truncating an empty collection writes nothing.** A truncate wrote
  twelve range tombstones, one per data prefix, whether or not the
  collection held anything. Each one costs every later read of the shared
  keyspace column family until compaction retires it, and test runners
  truncate every collection, mostly empty ones, on every run: a dev server
  took 101k tombstones in twenty minutes. A collection with nothing in any
  data range now gets none. A collection holding data still gets all
  twelve: skipping only its empty ranges could split a concurrent insert's
  batch (its document kept, its index entries deleted, or the reverse).
* **solistore 0.2.0: range tombstones are indexed instead of scanned.**
  Every read on the solistore engine tested each range tombstone in turn,
  and each new iterator copied all of them. They are now looked up by binary
  search (2.64 ms → 435 ns per lookup at 100k tombstones over 2,400 ranges),
  and a memtable is flushed once it holds 4,096 of them.
* **A subquery runs once per distinct set of outer values it reads.** 2.5.1
  reused only subqueries that read nothing from the row. An inner subquery
  that read an outer loop's row (`FOR col … (FOR m IN comments FILTER
  m.card_id IN (FOR c IN cards FILTER c.column_id == col._key …))`) still
  ran once per comment: 7.2 s on 168 columns, 1,079 cards and 2,022
  comments, now 15 ms. The ORM's habit of naming every loop variable `doc`
  no longer defeats the reuse.
* **A reused subquery result is shared, not copied, into each row.**
  `FOR m IN comments LET cs = (FOR c IN cards RETURN c)` deep-copied the
  1,079 cards into each of 2,022 rows: 2.1 s, now 3.3 ms. One-argument
  builtins such as `LENGTH(ids)` also read their argument in place instead
  of copying it on every call (1.1 s → 1.7 ms).
* **`x IN (subquery)` and `x == FIRST(subquery)` can use an index.** Only
  where the plan would otherwise scan, only for `_key`, `_id` and Persistent
  or Hash indexes, and with rows returned in scan order, so results and
  `LIMIT` without `SORT` are unchanged.
* **A correlated FILTER with no index reads its collection once per query.**
  `FOR card IN cards LET ms = (FOR m IN comments FILTER m.card_id ==
  card._key …)` scanned comments once per card (2.9 s); a read-only query
  now hashes them once on the filtered field and probes per row (10 ms).
  Applies to nested `FOR … FOR … FILTER b.k == a.k` joins too, only to
  deterministic keys, and within the row ceiling.
* **Two metadata reads per subquery run are cached per query** (the columnar
  check and the auto-index flag, about 10% of a correlated subquery run).

### Bug Fixes

* **2.5.1 returned wrong groups from a subquery using `COLLECT … INTO g`
  without `KEEP`.** Each group member holds every variable in scope, the
  outer row's included, but the memo judged the subquery from the names
  written in it and reused the first row's result for every row. Such a
  subquery is now never reused.

## [2.5.1](https://github.com/solisoft/solidb/compare/v2.5.0...v2.5.1) (2026-11-01)

### Performance

* **An uncorrelated subquery runs once per query, not once per row.**
  `FOR m IN comments FILTER m.card_id IN (FOR c IN cards FILTER c.column_id IN
  (FOR col IN card_columns …) RETURN c._key)` re-executed the inner `FOR` for
  every comment, and the second level multiplied again: on 2k comments, 1k
  cards and 168 columns one such query held a core for about two minutes,
  where the same query with the subquery bound by a `LET` took 0.18 s. A
  subquery that reads nothing from the current row now runs the first time it
  is needed and its rows are reused, and `x IN (subquery)` gets the hash-set
  lookup `x IN @bindVar` already had. Only in a read-only query, and only for
  a subquery that writes nothing and calls only deterministic functions;
  anything else still runs per row. Found on a live card board whose six live
  queries were re-run by every browser tab at each write.

### Security

* **Dependencies past eight RustSec advisories.** zstd 0.14.3 / zstd-safe
  8.2.0 / zstd-sys 2.1.2 (stream data leaking across a reused context,
  uninitialized memory on a failed legacy frame, `Seekable::decompress`, the
  wasm allocator shim), rustls-webpki 0.103.16 and webpki-root-certs 1.0.11
  (distrusted intermediates accepted), tokio 1.54.1 (`AsyncFd::new` I/O
  safety), libz-sys 1.1.31 (build script leaking the environment), and
  quinn-proto 0.11.19. Lockfile only: zstd came in through tower-http's
  compression, and compression-codecs 0.4.46 moved it to 0.14.

## [2.5.0](https://github.com/solisoft/solidb/compare/v2.4.1...v2.5.0) (2026-10-31)

### Performance

* **A scan no longer deep-copies the variables bound before it.** Every row
  of a `FOR` clones the query context, and the clone copied each value: a
  scan of 2k documents after `LET`s holding a few hundred ids and pairs spent
  ~1 s cloning them (4 ms now). Bound values are shared between rows and
  copied only when written. Found on an app's activity feed, 2.2 s on average.
* **An idle standalone node no longer scans every collection every 5 s.**
  The shard-healing loop listed every collection of every database looking
  for orphaned shards, even with no shard table at all, where nothing can be
  orphaned. It now returns at once in that case; that scan was the node's
  whole idle CPU cost.

### Changed

* **solistore comes from crates.io.** It was a git dependency, which
  crates.io refuses even when optional, so 2.4.0 and 2.4.1 were not
  published there. solistore 0.1.0 is now on crates.io, solidb depends on
  it by version, and the next release publishes solidb to crates.io again.

## [2.4.1](https://github.com/solisoft/solidb/compare/v2.4.0...v2.4.1) (2026-10-20)

### Performance

* **`solidb-migrate-engine` builds solistore's tables directly, about 3×
  faster.** Each column family is loaded with solistore's `Db::ingest` as
  bottom-level tables, built on up to eight threads, instead of written in
  4 MiB batches through the WAL, a flush and every compaction. 35.5M entries
  (39.3 GB): 8 min 45 s → about 3 minutes. The sync log is copied alongside
  the main database instead of after it, column families are verified in
  parallel, and a progress line every million entries shows how far the
  copy has got. (2.4.0 shipped without this: it needed a solistore commit
  that had not been pushed.)

## [2.4.0](https://github.com/solisoft/solidb/compare/v2.3.1...v2.4.0) (2026-10-20)

### Added

* **solistore, a second storage engine, behind `--features engine-solistore`.**
  A pure-Rust engine (github.com/solisoft/solistore) compiled in beside
  RocksDB, which stays the default. Every data directory records its engine
  in an `ENGINE` file and is always opened with the engine that wrote it; an
  unmarked directory with RocksDB `OPTIONS-*` files is RocksDB's, and any
  other unmarked one is refused rather than guessed at. `SOLIDB_ENGINE`
  (`rocksdb` or `solistore`) picks the engine for a *new* directory only.
  Durability on solistore is eventual by default (a background fsync every
  `SOLIDB_DURABILITY_INTERVAL_MS`, 100 ms); `SOLIDB_DURABILITY=full` fsyncs
  every commit, and transaction commits wait for their fsync in both modes.
  A binary built without the feature refuses a solistore directory by name
  instead of reporting it as a corrupt RocksDB MANIFEST. The release binaries
  and the Docker image are built with the feature, and the archives now
  include `solidb-migrate-engine`.

* **`solidb-migrate-engine <data-dir>`** moves a stopped server's data
  directory from RocksDB to solistore in place. It copies every column
  family and the sync log, verifies the copy (entry count and a hash per
  column family), and keeps the RocksDB directory beside it as
  `<dir>.rocksdb-backup-<time>`. On failure the data directory is untouched.
  Needs the `engine-solistore` feature. 35.5M entries (39.3 GB) migrate in
  about 9 minutes.

* **Storage engine counters in `/metrics`.** `solidb_storage_*_total` reports
  flush and compaction bytes on both engines, and on solistore also WAL bytes
  and fsyncs, commit groups and write stalls. `solidb_storage_engine_info`
  names the engine.

* **`NEAR(collection, center, radius, field)`.** Documents whose geo-indexed
  field lies within `radius` meters of `center`, closest first, ties broken
  by `_key`. `center` is `{lat, lon}` (also `latitude` / `longitude` / `lng`),
  a GeoJSON Point, or `[lon, lat]`. The radius is inclusive. A stored value
  that is not a point is skipped. No geo index on `field` is an error, rather
  than an empty result. `FILTER` applies to that list, and a `LIMIT` with no
  `SORT` keeps the nearest. `EXPLAIN` reports the access as `geo_near` and
  names the index. A row policy still hides documents the caller must not see.

* **`SNIPPET(hit, width)`.** A passage of `width` characters from a
  `FULLTEXT` or `SEARCH_INDEX` hit, cut around the words that matched
  rather than taken from the start of the field. The offsets are recorded
  while the document is scored, so an existing fulltext index needs no
  rebuild. A fuzzy match shows the stored word. The whole field is returned
  when it is shorter than `width`. Hits now carry `field` and `spans`
  (`[[start, end], …]`, character offsets in that field).

* **`FULLTEXT` option `phrase`.** `{phrase: N}` keeps a hit only when the
  query's words occur in order, with at most N extra tokens between the
  first and the last (`0` means adjacent). A repeated word must be repeated,
  and a word shorter than the index minimum still has to appear. The hit's
  spans are that one occurrence, so `SNIPPET` quotes the phrase. A fuzzy
  near-miss can stand in for a word unless `distance` is `0`. The in-memory
  `PHRASE()` boolean is unchanged, and an existing index needs no rebuild.
  Candidates are read best first until enough of them hold the phrase, at
  most 5,000 documents, so documents holding every word out of order do not
  crowd out the one that holds the phrase.

### Changed

* **Fulltext results are ranked with BM25.** A hit scored +10 per
  occurrence of a query word and +5 per word within two edits of one, with
  no inverse document frequency and no length normalization, so a chunk
  full of common words ("les", "des", "pour") outranked the one holding the
  rare word the query was about. Candidates were also pre-selected by how
  many query words they held, so with `HYBRID_SEARCH` (limit 10, 120
  candidates scored) the chunk with the rare word could be dropped before
  scoring. `FULLTEXT()`, `SEARCH_INDEX()`, `HYBRID_SEARCH()` and graph RAG
  now use BM25 (k1 1.5, b 0.75), with each word's document frequency read
  from the index's postings and Lucene's non-negative IDF, so words found in
  most documents weigh next to nothing without a stop-word list; candidates
  are pre-selected by the IDF of the words they hold. With a distance, a
  near-miss counts as half an occurrence and short words get fewer edits
  (none up to 2 letters, 1 up to 5). `matched` lists the query words a hit
  holds (it was always empty). Scores are on a new scale and only rank the
  hits of one query; `HYBRID_SEARCH` min-max normalizes them as before.

### Performance

* **Counts through a single-field index read no document.**
  `FOR v IN c FILTER v.f == x COLLECT WITH COUNT INTO n RETURN …` and
  `LENGTH(FOR v IN c FILTER v.f == x RETURN 1)` (the Soli ORM's `count` with a
  `where`) count the entries of the index on `f`: about 220 to over 12,000
  queries a second on 5M documents. Over the driver with the query cache
  off, `RETURN v | v.f | {k: v.f}` after the same FILTER copies the stored
  bytes of the documents the index names.

* **Driver authentication remembers a verified password for 60 s.** Every
  driver connection ran Argon2 (~21 ms), which showed on the first query of
  each Soli worker. Only successes are kept, keyed by a salted hash of user,
  password and stored hash: a wrong password still costs Argon2 and counts
  against the rate limit, and a changed password stops matching at once.

* **Scans no longer copy their rows.** Iterators yield `Bytes`, and stripping
  a keyspace prefix is a slice of the same buffer.

### Fixed

* **A server out of file descriptors no longer floods its log.** A failed
  accept returned at once and was logged every time: 100 GB of "Too many
  open files" in 12 minutes under 256 connections. The accept loops now wait
  100 ms after a resource error and log it at most once a second, and on unix
  the soft open-file limit is raised to the hard limit at startup (capped at
  2^20; 10,240 on macOS).

## [2.3.1](https://github.com/solisoft/solidb/compare/v2.3.0...v2.3.1) (2026-10-12)

### Performance

* **An index is found in any FILTER directly after the `FOR`.** The planner
  looked only at the first one. In `FOR e IN events FILTER e.draft != true
  AND (e.parent_key == null OR e.parent_key == "") FILTER e.date2 >= @today`
  nothing in the first FILTER can use an index — `!=`, and an `OR` holding
  `== null` — so the whole collection was read even with an index on
  `date2`. Consecutive FILTERs are now combined into one `AND` to choose the
  index, in execution, `EXPLAIN`, auto-indexing and `indexHint` /
  `forceIndexHint` alike. Rows the index returns are still checked against
  every FILTER, in order, so results do not change.

## [2.3.0](https://github.com/solisoft/solidb/compare/v2.2.1...v2.3.0) (2026-10-12)

### Removed

* **The `/_api/distributed/*` endpoints.** They advertised two-phase commit
  across shards but never applied a write: every participant endpoint
  answered "prepared" and "committed" without staging anything, and each
  coordinator request built a new, empty coordinator, so `prepare` and
  `commit` could not find the transaction `begin` had opened. Sharing the
  coordinator would have let any caller make the server POST to an address of
  its choosing. Transactions remain ACID on the node that receives them; none
  spans shards or nodes.

### Added

* **Query latency and result-cache series on `/metrics`.** Client queries on
  `POST /_api/database/{db}/cursor` and on the driver's query command are
  now measured:
  * `solidb_query_duration_seconds`, a histogram labelled `kind="read"` or
    `kind="write"`, with buckets from 1 ms to 5 s and `+Inf`. There is no
    label per query text.
  * `solidb_slow_queries_total` counts executions at or above 100 ms, the
    threshold of the `_slow_queries` collection. It includes failures,
    panics and timeouts, and driver queries.
  * `solidb_query_cache_hits_total`, `solidb_query_cache_misses_total`
    (expired entries included) and the `solidb_query_cache_entries` gauge.
    A cache hit executes nothing and is not in the histogram.

  A query that outlives the client's 30-second timeout is counted when the
  executor stops, with its real duration. Lua scripts, triggers and the
  queue worker are not included. Counters are kept per thread, so a query
  does not wait on other cores to count itself.

* **Read a document inside a transaction.**
  `GET /_api/database/{db}/transaction/{tx_id}/document/{collection}/{key}`
  returns the document as the transaction sees it: its own staged insert or
  update, a 404 after its own delete, otherwise the committed document under
  a shared lock. The route did not exist, so the Soli framework's `find`
  inside `Model.transaction` got a 405 and read every key as missing.

### Fixed

* **A cached query result could outlive the data it was computed from.**
  With the result cache on, the next identical `/cursor` or driver query was
  answered with the old rows until the TTL ran out after any of these:
  * dropping a database or a collection and recreating it under the same
    name;
  * truncating a collection;
  * creating or dropping an index. A `FULLTEXT` query on a collection with
    no fulltext index answers `[]`, and that `[]` was cached. A result
    computed while a new persistent index was still being backfilled could
    stay cached with rows missing.

  Each of these now drops the affected entries. A query already running
  when the change lands can no longer store its result. The invalidation is
  done in storage, so changes made through the driver, replication or Lua
  are covered too.
* **`/metrics` refused the documented `Authorization: Bearer` token.** Since
  1.0, a scraper sending `Authorization: Bearer $SOLIDB_METRICS_TOKEN` — the
  form in the getting-started guide and the Monitoring page's Prometheus
  example — got 401: the route sat behind the general auth middleware, which
  took the token for a JWT and rejected it before the metrics handler could
  check it. Only `X-Metrics-Token` worked. Both work now; an admin JWT still
  does, and a wrong token is still refused.
* **UPDATE could not move an edge.** The update merge skipped every attribute
  whose name starts with `_`, so `UPDATE k WITH {_from: …}` — and the UPDATE
  branch of an `UPSERT`, `PATCH` over REST, and the `OPTIONS {keepNull,
  mergeObjects}` path — kept the old `_from` / `_to` while the other fields
  changed, with no error; traversals went on following the old endpoint.
  INSERT and REPLACE were never affected. Only the five server-owned
  attributes (`_key`, `_id`, `_rev`, `_created_at`, `_updated_at`) are skipped
  now; any other `_`-prefixed attribute, `_from` and `_to` included, is merged
  like ordinary data, and an edge is still validated after the merge.

## [2.2.1](https://github.com/solisoft/solidb/compare/v2.2.0...v2.2.1) (2026-10-07)

### Fixed

* **A server started with `--daemon` never gave freed memory back.**
  jemalloc stops its background purge threads in the child of a `fork()`, and
  `-d` forks, so on a daemonized server pages freed after a burst stayed
  resident for as long as the process ran. A dev server up five days held
  9.2 GB (RSS + swap) against 918 MB actually allocated; restarted on 2.2.1 it
  sits at 854 MB. The purger is now restarted after daemonizing. Servers run
  in the foreground (systemd, Docker) were not affected.
* The startup line `jemalloc: background_thread=…` reported the boot option,
  so it said `true` while the purger was off. It now reports the live setting
  and warns when it is off.

## [2.2.0](https://github.com/solisoft/solidb/compare/v2.1.0...v2.2.0) (2026-10-03)

### Added

* **Blob downloads answer `Range` requests.** `GET /_api/blob/{db}/{coll}/{key}`
  now honours one `Range: bytes=a-b`, `bytes=a-` or `bytes=-n` with
  `206 Partial Content`, the matching `Content-Range` and `Content-Length`, and
  the same `Content-Type` / `Content-Disposition` as a full download. Audio and
  video blobs stream and seek in browsers and podcast apps; iOS Safari would
  not play them without it. Every download, `HEAD` included, now sends
  `Accept-Ranges: bytes`.
  * A range past the end answers `416` with `Content-Range: bytes */size`. A
    malformed or multi-range header, or one under `If-Range`, is ignored and
    the whole blob is sent with `200`, as RFC 9110 allows.
  * Only the requested bytes are sent. Uploads now record the chunk layout in
    the blob document — `chunk_size` when every chunk but the last has the
    same length, `chunk_sizes` otherwise — so a range starts reading at the
    chunk that holds its first byte. Blobs stored before this change have no
    layout: their chunks are read from the first one and the bytes before the
    range dropped, and reading stops at the range's end.
  * Multipart uploads are stored in 1 MiB chunks, like resumable and Lua
    uploads, instead of in whatever pieces the network delivered.
  * Sharded blob collections still answer `200` with the whole blob.

### Changed

* **RocksDB 11.8.1** (was 10.10.1), through rust-rocksdb 0.53 (was 0.46).
  * Data written by 2.x opens unchanged.
  * Data written after the upgrade still opens with the previous binary.
    Checked both ways on a real data directory: 10.10.1 → 11.8.1 → 10.10.1 →
    11.8.1, with counts, index lookups and updates verified at each step.
  * New SST files use RocksDB's format 7, which every RocksDB since 10.4 reads.
  * After a crash, WAL replay now stays within the memtable budget instead of
    holding the whole WAL in memory.
  * Measured with the engine benchmark at 5M documents: no change.
  * At 30M documents (one run each): updates +39%, missing-key reads +21%,
    index scans +15%, peak memory slightly lower.
  * The minimum supported Rust is now 1.91, the floor rust-rocksdb 0.53
    declares.

### Fixed

* **The licence names SoliSoft.** `LICENCE.md` still carried the O'Saasy
  template's "Copyright 2025, 37signals LLC", so its anti-SaaS clause named
  the wrong licensor.
* **Builds clean on Rust 1.99.** It deprecates `Atomic*::fetch_update` and adds
  clippy's `double_must_use`; counters now floor at zero through a helper that
  compiles on every toolchain from the MSRV up.

## [2.1.0](https://github.com/solisoft/solidb/compare/v2.0.5...v2.1.0) (2026-09-29)

### Added

* **Role assignments can be limited to one database.** `POST
  /_api/auth/users/{user}/roles` with a `database` was refused (and rows that
  already carried one granted nothing). It now grants the role's actions on
  that database only — a global permission is narrowed to it, one the role
  already limits to another database is dropped — and never instance-level
  operations. The database must exist. A limited assignment appears as
  `role@database` in a user's roles; role names can no longer contain `@`.
  Editing the role updates its limited assignments too.

* **Offline sync detects and resolves conflicts.** `GET /_api/sync/conflicts`
  and `POST /_api/sync/resolve` returned "not implemented" and `push` always
  applied the last write. The server now records, per synced document, the
  sync-log sequence and `_rev` of its last write and the device that made it. A
  pushed change is held as a conflict, not applied, when the document changed
  after the client's last-seen sequence — by another device's push, or by an
  ordinary write — and is listed until resolved with `local`, `remote` or
  `merged`. A device never conflicts with itself; a change with no vector, or
  for a document never synced, is last-write-wins as before. Bookkeeping is in
  `_sync_conflicts` / `_sync_versions` (not readable or writable by name) and
  stays on the node that took the push.

* **Queries that write can use every clause inside a transaction.** `POST
  …/transaction/{id}/query` used to refuse JOIN, graph traversals, COLLECT and
  windows in a query that writes. It now runs the ordinary executor with its
  writes staged on the transaction, so those clauses, `SORT`/`LIMIT` and
  `RETURN` (including `NEW`/`OLD`) work, and `result` carries the query's rows.
  `OPTIONS` and `REPLACE` are still refused inside a transaction, and so are
  streams, materialized views and state-changing functions, which would apply
  at once and survive a rollback.

* **UPDATE, REPLACE, REMOVE and INSERT on sharded collections take `OPTIONS` and
  bind `OLD` / `NEW`.** They failed with "not supported on sharded collections
  yet". They now write row by row through the shard coordinator (a new
  `replace` call, forwarded as `PUT …?replace=true`). Like the single-node
  path, a read-then-write is not atomic against a concurrent writer of the same
  document. A node that predates `replace=true` would merge and answer
  success, so the reply carries `x-replace-applied` and a `REPLACE` forwarded to a
  peer without it fails with an error instead; upgrade every node first.

* **`solidb-restore` reads SQL dumps.** `INSERT INTO t (cols) VALUES (...)`
  statements (mysqldump `--complete-insert`, pg_dump `--column-inserts`, sqlite
  `.dump`) become documents in a collection named after the table; other
  statements are skipped. An INSERT without a column list, or a value it cannot
  read (a function call, a hex literal), is reported and skipped, not guessed.

* **`FILTER doc._id == …` / `IN […]`** is served as a primary-key lookup
  instead of a scan.

* **Offline sync accepts delta changes.** `POST /_api/sync/push` used to refuse
  any change with `is_delta`. The `delta_patch` (RFC 6902) is now applied to the
  stored document atomically (`Collection::patch_document`); a patch for a
  document the server does not have, or one that does not apply, is refused and
  changes nothing.

* **Trigger `filter` is evaluated.** It was stored and ignored. It is an SDBQL
  expression over `doc`, `old` and `event`; the trigger fires only when it is
  truthy, and a filter that errors does not fire. Saving a trigger with a
  filter that is not a single expression, or that writes, is rejected, and a
  filter runs with read-only permissions.

* **Driver: columnar `filter` and `order_by` work.** `AggregateColumnar` and
  `QueryColumnar` rejected any filter and ignored `order_by`. `filter` is JSON:
  `{"column","op","value"}` or `{"and":[..]}` / `{"or":[..]}`; `order_by` is
  `"col [ASC|DESC]"` on a returned column. A malformed aggregation, or several
  aggregations with `group_by`, is now an error instead of being dropped.

* **Driver: `GeoWithin` (polygon search)** returns the documents whose indexed
  point lies inside a `(lat, lon)` ring (at most 10,000 vertices).

* **Driver: `PruneCollection`, `GetCollectionSharding` and filtered
  `VectorSearch` work.** They returned "not supported". `PruneCollection`
  takes a new optional `older_than` (RFC 3339, required in practice);
  `VectorSearch.filter` is a JSON object of `field: value` equalities.
  `RepairCollection` drives the server's shard coordinator, like
  `POST …/repair`.

### Fixed

* **Driver role commands granted nothing.** `CreateRole` stored permission
  strings that did not read back as a role, and `AssignRole` stored a row
  without `assigned_by`, which did not parse. Both now share the HTTP API's
  checks and storage. Driver permissions are `"read"` (everywhere) or
  `"write:tenant_a"` (one database). `DeleteRole` protected `developer` instead
  of the built-in `editor`.
* **`If-Match` on a sharded collection is refused** instead of being dropped;
  the coordinator cannot compare-and-swap, so a concurrent write was silently
  overwritten. `PUT …?replace=true` honours `If-Match` on other collections.
* **Updates to a collection sharded by a field other than `_key`** were routed
  by `_key` and missed the document. They now find its shard; changing the
  shard-key value is refused.
* **A 409 or 404 from another shard node** came back as an internal error, so
  `OPTIONS {ignoreErrors: true}` did not skip it.
* **`solidb-restore` read backslashes as escapes in PostgreSQL and SQLite
  dumps**, where they are literal: a value ending in `\` swallowed every later
  statement. Only MySQL dumps (detected, or `--sql-dialect mysql`) and `E'…'`
  strings escape now.
* **Two storage engines in one process shared shard configurations** (the cache
  was keyed by keyspace id alone). Affects tests and tools, not a single server.

* **Two writes of the same unique value in one transaction both committed.**
  Each staged write was checked against committed data only, so a second
  insert (or update) of a unique value already claimed earlier in the same
  transaction went through. Commit now refuses it and writes nothing.

* **A custom role granted no permissions at all.** A role stored through
  `POST /_api/auth/roles` failed to load when permissions were resolved (its
  name lives in `_key`, which the document body omits), so only the built-in
  roles ever took effect — for global assignments as well. Custom roles now
  resolve.

* **`FILTER doc._key == …` (and any indexed lookup) on a sharded collection
  returned nothing.** The lookup ran against the logical collection, which
  holds no documents; sharded collections now use the scan, which reads the
  shards.
* **`NEW` after a sharded `UPDATE`** was the patch, not the merged document,
  when the shard was local.
* **Documents read from a sharded collection reported a physical `_id`**
  (`db:c_s1/key`); it is now `c/key`.

* **LLM requests no longer resolve `OLLAMA_URL` on every call.** The SSRF
  verdict is cached briefly and warmed when the URL is written.

* **Cluster status `log_entries`** reported the current sequence number; it now
  reports the entries the sync log retains.

* **The SSRF guard's DNS lookup is bounded.** A resolver that never answered
  blocked the calling thread for as long as the OS allowed. Lookups now time
  out after 5 s, at most 32 run at once, and webhook delivery resolves the
  host once, on the blocking pool, instead of twice on a runtime worker.

* **Truncate left version history and pending-embed markers behind.** After
  truncating a versioned collection, an `AS OF` read still returned the
  deleted documents; markers for documents that no longer existed kept the
  embedding worker busy. Both are now removed and the pending gauge is
  decremented.

* **Resharding no longer deletes local documents it could not confirm.** It
  never asked remote nodes whether a migrated batch had arrived (the cluster
  manager was not passed to the verifier), and when verification found
  nothing it trusted the batch and deleted the source anyway. Remote
  documents are now confirmed via `_verify`, and a batch that cannot be
  confirmed is kept for the next pass.
* **Sliding-window streams** drop events older than the window when the window
  fires, not only when a new event arrives.

* **Driver `CreateColumnar` always failed** ("Columnar CF not found"): it did
  not create the backing collection the way the HTTP endpoint does.

* **Vector index quantize/dequantize did nothing.** The collection methods
  saved the config and returned zeroed stats without touching the index, and
  dequantize was a no-op. They now quantize and restore the index, and the
  HTTP response reports `vectors_quantized` and real sizes.
* **Cluster heartbeats carried `cpu_usage_percent: 0` and `memory_used_mb: 0`.**
  They now report the process's CPU and resident memory. Nodes marked
  suspected or dead are logged.

* **Driver: `TransactionCommand` was not transactional.** The inner command
  ran outside the transaction, so a write committed at once and `Rollback`
  undid nothing. `Insert`, `Update` and `Delete` are now staged on the
  transaction and applied at commit. A read-only `Query` runs against committed
  data, as it does over HTTP; a query that writes, and any other inner
  command, is refused with a `TransactionError`.

## [2.0.5](https://github.com/solisoft/solidb/compare/v2.0.4...v2.0.5) (2026-09-29)

### Performance

* **Simple driver reads skip decoding altogether.** `FOR v IN c [LIMIT …]
  RETURN v`, `RETURN v.f` and `RETURN {k: v.f, …}` over a plain collection,
  with the query cache off, now copy the stored MessagePack bytes of each
  document straight into the response instead of decoding every value and
  encoding it again (the bytes are the same; tests check it). A 50-row query
  went from 43.5 to 26 µs of SoliDB CPU. On the framework benchmark's server
  (Ryzen 9 9950X, SoliDB on 4 reserved cores), a Soli `/db` page with the query
  cache off went from 137,900 to 237,300 requests/s (+72%), p99 1.7 → 1.2 ms,
  against 190,600 for Kemal + PostgreSQL measured in the same session.
* Stored document headers are read without bincode's serde path, and a
  collection's shard configuration is cached instead of read on every query.

### Fixed

* **JavaScript client: responses larger than ~64 KB were corrupted.** When
  a response arrived in three or more socket reads, a chunk smaller than the
  data already buffered was copied past the end of the buffer and lost; the
  client failed to decode and the connection hung on the next request.

## [2.0.4](https://github.com/solisoft/solidb/compare/v2.0.3...v2.0.4) (2026-09-29)

### Performance

* **Uncached reads cost ~26% less CPU, key lookups ~27% less.** Over the
  native driver, SoliDB CPU per request: a 50-row query with the cache off
  59.5 → 44 µs; a `get` by `_key` on 800,000 documents 16.3 → 11.9 µs.
* `RETURN` moves fields out of the rows it consumes instead of cloning them
  (`RETURN doc.x`, `RETURN {a: doc.a, b: doc.b}`); a projected document that
  holds exactly the requested fields is returned as is.
* Driver connections read each command with one `recv` instead of two, and
  encode responses without an intermediate copy.
* A document's system fields are UTF-8-checked only when a query uses them.
* A driver `get` decodes straight to the returned value, without parsing and
  re-formatting the timestamps.

## [2.0.3](https://github.com/solisoft/solidb/compare/v2.0.2...v2.0.3) (2026-09-28)

### Performance

* **A primary-key update costs ~40% less CPU on a node without peers.** Every
  document write also appended an entry to the replication log — a second
  RocksDB and a second WAL write, under a lock all writers shared — which on a
  standalone server nothing reads. A node started without `--peer`, and that
  has never replicated with one, now writes the log only once a peer or an
  offline-sync device connects, and keeps writing it from then on, across
  restarts. Measured on 800,000 documents, driver updates by `_key`: 74 → 45 µs
  of SoliDB CPU per update.
* Sync log entries are stored as MessagePack instead of JSON, where the
  document bytes were written as an array of decimal numbers (~4× their size).
  Entries written by earlier versions are still read.
* A document write no longer takes the query cache's write lock when nothing
  is cached for its collection.

### Documentation

* Offline sync: a device's first pull is not a copy of the database (the
  change log keeps recent changes, and on a server without peers starts at the
  first device); load initial data with a query.

## [2.0.2](https://github.com/solisoft/solidb/compare/v2.0.1...v2.0.2) (2026-09-28)

### Performance

* **Small reads cost about a third of the CPU they did.** Measured on a
  50-document collection projected to 3 fields, 32 connections, SoliDB CPU per
  request: native driver with the query cache off 170 → 60 µs; HTTP `/cursor`
  with the cache off 380 → 150 µs, with a cache hit 200 → 48 µs. Through a
  Soli application the same read went from 30k to 49.5k requests/s.
* **Unbounded scans no longer reserve memory for the 5M-row ceiling.** A
  `FOR` without `LIMIT` pre-sized its result for `SOLIDB_MAX_INTERMEDIATE_ROWS`
  (160 MB), faulted in as zeroed huge pages and returned on every query —
  about 30% of the server's CPU on small reads. jemalloc now also runs with
  `thp:never`, and scan readahead is sized by the collection.
* **A lone `FOR` over a small local collection (≤ 256 documents) runs inline**
  instead of on the blocking pool, whose handoff cost more than the scan.
* **Scans decode only the fields a query reads**, when it provably reads the
  loop variable through `var.field` alone.
* Timestamps are no longer parsed and re-formatted per document; row
  contexts use a faster hasher; the HTTP server state is cloned as one `Arc`
  per middleware instead of ~26; query-cache hits are sent without copying
  the cached rows (HTTP and driver, same bytes on the wire).

## [2.0.1](https://github.com/solisoft/solidb/compare/v2.0.0...v2.0.1) (2026-09-28)

### Fixed

* **A separate `--replication-port` no longer breaks the cluster.** Peers send
  both sync streams and cluster control messages (join, heartbeats) to a
  node's replication address, but in dual-port mode only the sync server
  listened there: it rejected every control message with `Invalid protocol
  header` (logged every ~500 ms) and the node never listed its peers. The
  replication port now sniffs the protocol and routes both, as the
  multiplexed port does.
* **A joining node receives the admin account, users, roles and API keys.**
  Replication read and applied documents through the caller-facing
  collection accessor, which refuses the credential tier (`_admins`,
  `_api_keys`, `_roles`, `_user_roles`): the full sync sent none of their
  documents and every replicated write to them was dropped without an error.
  A node that joined without `SOLIDB_ADMIN_PASSWORD` synced all data and then
  answered 401 to the admin login, and a user created later existed on one
  node only. Replication now uses the server-side accessor, as it runs
  between peers that proved the cluster keyfile. `_env` stays node-local.
  The sync transport is not encrypted, so password and key hashes now cross
  it: keep it on a private network or a tunnel, as the docs already say.
* **2.0.0 did not compile on Windows.** The migration's free-disk check used
  `statvfs`; off Unix the check is now skipped.

### Documentation

* The cluster quick-start sets `--keyfile` on every node (required with
  `--peer` since 0.34.0), sets the admin password on the bootstrap node only,
  and checks `/_api/cluster/status`.

## [2.0.0](https://github.com/solisoft/solidb/compare/v1.3.0...v2.0.0) (2026-09-28)

### ⚠ Breaking: storage format

* **All collections now live in one shared column family.** Up to 1.3 each
  collection was its own RocksDB column family, and every create or drop
  rewrote and fsynced the whole OPTIONS file — a cost proportional to the
  instance's total collection count. On a 1,144-collection instance, creating
  10 collections took 1,952 ms (≈0.2 s each, also for every insert that
  auto-creates its collection). 2.0 stores every collection in
  `__keyspaces__` under an 8-byte key prefix (database id, collection id,
  never reused): creating a collection is one catalog write, dropping one is
  a registry delete plus one range delete, dropping a database is one range
  delete. Same instance, same operations: **53 ms** for 10 creates, 56 ms for
  10 auto-creating inserts; the OPTIONS file went from 6.3 MB to 44 KB.
* **Existing data is migrated automatically at the first start**, before the
  server binds its port: each collection is copied, verified (key count and
  digest), switched over, and its old column family freed. Resumable after a
  crash; a collection that fails stays in its own column family, still
  served, and is retried at the next start. `--migrate-only` runs it and
  exits. Measured on the same 7.4 GB instance: 1,148 collections in 128.6 s,
  0 failures.
* **One-way.** A 1.x binary cannot open a migrated data directory. Take a
  checkpoint first (`POST /_api/backup`); see `docs/BACKUP.md` and
  `docs/storage-format.md`.
* Per-collection `disk_usage` is now RocksDB's approximate size of the
  collection's key range (flushed data only; memtable and SST count read 0).
* A collection handle taken before its collection (or database) was dropped
  now returns `CollectionNotFound`, never data of a later same-name
  collection.
* New metrics `solidb_keyspace_creates_total`, `solidb_keyspace_drops_total`,
  `solidb_keyspace_gc_compactions_total`; `solidb_cf_ops_total` now counts only
  drops of migrated 1.x column families.

### Fixed

* **Iterators can no longer run past a collection.** Four scans (`all()`,
  vector-index config listing, index stats, columnar stats) filtered keys
  without stopping and walked to the end of the column family; every
  collection iterator is now bounded to its keyspace.
* **`flush`, shutdown and checkpoints flush collection data.** They flushed
  only the default column family.

### Added

* **Fulltext indexes can fold accents.** Create the index with
  `"fold_accents": true` and it stores and searches words with accents removed
  from Latin letters (the same folding as `UNACCENT`), so
  `FULLTEXT(clients, "name", "helene")` finds "Hélène Dupré". Queries are
  folded to match, in `FULLTEXT`, `SEARCH_INDEX`, `HYBRID_SEARCH` and
  `COMMUNITY_SEARCH`. Opt-in: existing indexes keep their unfolded words; drop
  and recreate one to turn folding on. The option replicates, appears in the
  index listing, and survives `solidb-dump` / `solidb-restore`.

### Fixed

* **`min_length` on a fulltext index is honoured over HTTP.** The create
  endpoint accepted it and built the index with the default of 3 anyway.
* **Dropping a fulltext index reaches the other nodes.** Fulltext drops
  travel as regular-index drops, which look in the regular index metadata,
  found nothing, and counted as already done — the index stayed on every
  peer and on remote shards. Test: `fulltext_drop_replicates`.

## [1.3.0](https://github.com/solisoft/solidb/compare/v1.2.3...v1.3.0) (2026-09-27)

### Added

* **SDBQL: 26 functions for reports, lookups, French/payments data and
  everyday glue.**
  - Dates: `DATE_SERIES(start, end, unit, step?, tz?)` gives every date in a
    range, the rows a report needs for days without data;
    `DATE_END_OF(date, unit, tz?)` is `DATE_TRUNC`'s other end (quarter
    included).
  - Arrays: `KEY_BY` (array → lookup object, so a join is one read instead of a
    subquery per row), `COUNT_BY`, `MODE`, `PAIRWISE`, `TRANSPOSE`, `SHUFFLE`.
    `KEY_BY`/`COUNT_BY` take a lambda or an attribute path.
  - Objects: `DIFF(old, new)` (changed fields by dotted path — `DIFF(OLD, NEW)`
    for audit logs), `MAP_VALUES`, `MAP_KEYS`, `FILTER_KEYS` (lambdas over
    entries), `PARSE_URL`, `QUERY_STRING`.
  - Text: `UNACCENT` (accent-insensitive search, keeps case and non-Latin
    scripts), `SPLIT_PART`, `HUMAN_BYTES`.
  - Validation: `IS_IBAN`, `LUHN`, `IS_SIREN`, `IS_SIRET`.
  - Numbers: `ROUND(n, prec, mode)` with `half_even` (banker's), `half_up`,
    `half_down`, `up`, `down`, `ceil`, `floor`, rounding the decimal digits
    (`ROUND(1.005, 2, "half_up")` is 1.01, where the unchanged modeless
    `ROUND(1.005, 2)` gives 1); `GCD`, `LCM`, `HYPOT`, `CBRT`.

### Fixed

* **`FOR x IN <expression>` parses when the expression starts with a name.**
  After `IN`, an identifier was always taken as a collection or variable, so
  `FOR t IN doc.tags`, `FOR d IN DATE_SERIES(...)`, `FOR x IN rows[0]`,
  `FOR i IN n..10`, `FOR x IN list |> SORTED()` and `FOR x IN m ?? []` all
  failed with *Unexpected token*. A bare name is still a collection or
  variable. Test: `for_accepts_expression_sources_that_start_with_an_identifier`.

## [1.2.3](https://github.com/solisoft/solidb/compare/v1.2.2...v1.2.3) (2026-09-26)

### Fixed

* **A large bind variable no longer multiplies memory by the row count.** Bind
  variables were copied into the row context, which is cloned per row, so a
  `FOR row IN @rows UPSERT …` cost rows × size of every bind variable: a 3 MB
  `@rows` of 20,200 rows reached ~61 GB (17.9 GB resident, 43 GB swapped) and
  the kernel OOM-killed the server. The query timeout does not bound this: the
  copies happen faster than it fires. Bind variables are now read from the
  executor only. Measured on a 4,000-row, 500 KB `@rows` upsert: 15.9 GB peak
  and a 30 s timeout before, 178 MB and 70 ms after. Test:
  `test_bulk_upsert_over_large_bind_array`.

## [1.2.2](https://github.com/solisoft/solidb/compare/v1.2.1...v1.2.2) (2026-09-25)

### Added

* **SDBQL: `TRY`, `DATE_PARSE`, `MIN_BY`/`MAX_BY`, `SET_PATH`/`UNSET_PATH`,
  `NUMBER_FORMAT`.** `TRY(expr, fallback)` catches value errors only, never
  permissions, the timeout or the row limit.

### Fixed

* **Dropping a database no longer freezes every other database.**
  `rust-rocksdb`'s `drop_cf` holds the column-family map's write lock for the
  whole OPTIONS rewrite (0.3–0.7s with a few thousand CFs), and every
  `cf_handle` — every read and write, in every database — waits on it. One
  dropper thread per deleted database, 25ms apart, took that lock back to back:
  a one-document read on an unrelated database took 33.7s while a test suite
  dropped its three worker databases, and drops of 30–80s were routine on a dev
  instance. Background drops now go one at a time, process-wide, each followed
  by a pause as long as itself, so a request waits for one drop at most.
  Measured while 30 databases (796 CFs) were dropped: 1,643 reads, median
  0.5ms, max 228ms. Test: `background_drops_never_overlap`.
* **A range FILTER served by an index no longer drops rows.** Without a
  `LIMIT`, `index_range_scan` stopped at 1000 keys and returned them as the
  whole answer: `FILTER doc.on >= @since` over a persistent index on `on` gave
  1000 of 7,360 points, with no error. The read is now bounded by the
  intermediate row ceiling instead, so an oversized range fails loudly like
  every other scan. A second defect in the same function lost every row equal
  to the bound of `<=`: the reverse seek started below that value's entries.
  Tests: `range_through_index_returns_every_match_past_1000`,
  `range_through_index_past_the_row_ceiling_is_an_error`.
* **SDBQL: `CREATE_VIEW` no longer overwrites a materialized view.** Search
  and materialized views share `_views`, keyed by name; it now fails with a
  conflict instead of dropping the query and refresh schedule.

## [1.2.1](https://github.com/solisoft/solidb/compare/v1.2.0...v1.2.1) (2026-09-24)

Tagged by hand; the SDBQL entries were written from the docs-site changelog.

### Fixed

* **SDBQL functions audit.** Queries that could crash or hang the server
  (`HIGHLIGHT` with an empty term, `ARGON2_VERIFY` cost parameters taken from
  the hash, `DECODE_URI` / interval / `RANDOM_INT` panics, unbounded
  `REPLACE`/`SUBSTITUTE` output); `UNSET`/`KEEP` ignoring array arguments;
  graph analytics skipping row policies; comparisons follow AQL's total type
  order and integer arithmetic stays integer; `arr[i]` with a variable index,
  `REDUCE`'s initial value, swallowed lambda errors.

### Performance

* **SDBQL evaluation.** LIKE/regex compiled once, parse-time function
  dispatch, hashed `IN`, no per-row context or literal clones, constant
  folding, index use for `IN`, prefix `LIKE` and geo distance filters, linear
  window functions, statistics and COLLECT.

### Features

* **SDBQL language and functions.** `REPLACE` statement, `OLD`, mutation and
  FOR `OPTIONS`, inline array expressions, array comparison operators,
  `COLLECT INTO g = expr`, window functions in LET, and about fifty new AQL
  functions. `sdbql-core` (Rust client offline executor) is panic-free and
  aligned with the server. See the docs-site changelog for the full list and
  the behaviour changes.

* **Rust client: `query_as::<T>()` decodes rows straight into the caller's type.**
  `query` hands back `serde_json::Value` rows, so a client with its own value
  model (an interpreter, say) paid for two decodes of every result set: the
  MessagePack into `serde_json::Value`, then that tree into its own values.
  `query_as` deserializes each row from the wire into `T`, with no intermediate
  tree. It is what Soli's ORM now uses for plain reads, where it cut CPU per
  request by 10–12% on top of the v1.2.0 decode fix. `query` is unchanged.

## [1.2.0](https://github.com/solisoft/solidb/compare/v1.1.1...v1.2.0) (2026-09-24)

Tagged by hand; this section was written from the docs-site changelog, not
generated by release-please.

### Security

* **Security, performance and memory audit (57 findings).** Four critical:
  `/_replica` and the shard-direct branches trusted the mere presence of
  `X-Shard-Direct` and a wrong cluster secret fell through to user auth, and
  offline-sync push wrote by name without the write tiers — either let a
  principal with Write reach `_triggers`/`_jobs`/`_user_roles` and run Lua as
  `_system`; resetting a pooled Lua state restored which table `crypto`/`json`
  named but not their fields, so `crypto.verify_password = …` leaked into the
  next tenant; `ROW_POLICY(coll, null)` lifted a policy with only Read. Also:
  the query result cache is keyed per principal, row policies apply on every
  read path, sync pull no longer serves `_admins` hashes, Basic and driver auth
  share the login limiter with Argon2 capped per core, single queries can no
  longer abort or pin the server (`VECTOR_SEARCH` k, `LEVENSHTEIN`, `DATE_ADD`,
  `WINDOW "0s"`), inserting an existing `_key` returns 409, transaction commit
  is validated then atomic, replication batches are sized by bytes, and the
  reapers that were never scheduled now run. See the docs-site changelog for
  the full list and `CLAUDE.md` for the new `SOLIDB_*` bounds.
* **rustls 0.23.45 for RUSTSEC-2026-0285.** Rustls accepted TLS 1.3 handshake
  messages sent at the wrong encryption level when they followed a key-changing
  message in the same record — a plaintext `EncryptedExtensions` packed into the
  `ServerHello` record was accepted, where RFC 8446 §5.1 requires the connection
  be terminated with `unexpected_message`. The transcript stays authenticated,
  so this does not let an attacker alter or complete a handshake; the effect is
  that a peer can send in plaintext what should have been encrypted without
  being rejected. `cargo deny check advisories` is clean again.

### Removed

* **`QUEUE_WORKERS`.** The maintenance loop is a single task now. Claimed jobs
  already executed on `tokio::spawn`, so their concurrency came from the runtime
  rather than the worker count, and every sweep takes the same claiming lock —
  so each worker past the first woke on the same tick only to lose that lock and
  go back to sleep. Setting the variable has no effect; nothing needs changing
  in an existing config.

### Performance

* **Rust client decodes query results once.** The driver response was an
  internally tagged enum, so serde buffered the whole message before choosing
  the variant, and `query` then re-deserialized every row with
  `serde_json::from_value`. A flat wire struct is decoded straight from the
  bytes and the row array is returned as is; the wire encoding is unchanged.

* **Startup no longer walks every collection.** On an instance with ~920
  collections, SoliDB took 22.5–33.0 s to start while RocksDB's own open
  measured 1.81 s; the rest was two full sweeps of every collection.
  `initialize` unconditionally recounted every `doc:` key — a sensible guard
  after a crash, wasted after a graceful stop — and `Collection::new` walked
  `blo:` for every collection, including the ~96% holding no blob at all.
  A clean-shutdown marker in `_meta` now lets a graceful restart trust the
  persisted counts, and the blob chunk count is resolved on first use. The
  crash path is unchanged: no marker means the full recount still runs.

* **Creating a database no longer creates two collections nobody asked for.**
  `_scripts` and `_slow_queries` were created up front for every new database,
  costing two `create_cf` calls — two full OPTIONS rewrites, each proportional
  to the instance's *total* column-family count — whether or not that database
  ever ran a script or a slow query. Measured on a dev instance: 43 `_scripts`
  and 42 `_slow_queries` column families across 46 databases, almost all empty.
  Both are already created on first use, and the race the pre-creation was
  guarding against is handled where it happens — the slow-query logger creates
  the collection and then retries the lookup ten times.

* **Listing collections no longer queues behind an unrelated column-family
  operation.** Collection existence was read straight off RocksDB's
  column-family map, which clones every name in the *whole instance* per call
  — 963 allocations to list one database — and takes a read lock that
  `create_cf`/`drop_cf` hold for the entire duration of their OPTIONS rewrite.
  Listing one database's collections could therefore block for hundreds of
  milliseconds behind a collection being created in another. A `coll:{db}:{name}`
  entry per collection in `_meta` answers the same question with a prefix scan
  and no column-family lock.

  The column-family map stays the underlying truth: a startup pass adopts any
  column family with no entry, so a crash between `create_cf` and the entry
  write — or a downgrade to a binary that never wrote entries — heals itself,
  and every listing path falls back to the map when there is no `_meta` to
  consult. The registry is an index; it is never a way for a collection to
  disappear.

* **Deleting a collection no longer costs an OPTIONS rewrite, and recreating
  it costs nothing.** `delete_collection` called `drop_cf` inline, and a
  same-name recreate then called `create_cf` — two full rewrites and fsyncs of
  a file whose size is proportional to the instance's *total* column-family
  count, to end up exactly where it started. On a dev instance that is the
  dominant cost of ordinary traffic: 11 241 collections were auto-created in
  eighteen days across 321 distinct names, one of them 358 times.

  A deleted collection's data is now erased with a range tombstone — so the
  space is reclaimed at deletion time, not whenever the column family is
  finally dropped — and the empty shell is kept for a grace period
  (`SOLIDB_CF_REUSE_GRACE_SECS`, five minutes by default) so a recreate under
  the same name can claim and reuse it. A single reaper thread drops the ones
  nobody came back for. The collection is invisible the instant the delete
  returns, exactly as before; on shutdown the reaper stops without spending
  rewrites, and the persisted markers are resumed at the next startup.

  New counters on `/metrics`: `solidb_cf_ops_total`,
  `solidb_cf_op_seconds_total`, `solidb_cf_reuses_total` and
  `solidb_collections_autocreated_total`. Setting
  `SOLIDB_AUTO_CREATE_COLLECTIONS=0` refuses auto-creation outright, for
  instances whose schema is managed elsewhere.

* **The WAL no longer stampedes the flusher.** `max_total_wal_size` was pinned
  at 50 MB, which is not a disk cap but a flush trigger: crossing it makes
  RocksDB flush *every* column family holding data in the oldest WAL. Measured
  on a 963-CF instance, 27 904 of 27 910 flushes were `WAL Full`, 97.7% of them
  writing under 4 KB, in 39 bursts averaging ~715 CFs — which is where 3 717
  SST files came from, 87.8% of them under 64 KB. It was not even holding the
  line it promised; the WAL sat at 201.8 MB. The budget is now a profile field
  (2 GB prod, 256 MB `--dev`, `--max-total-wal-size` to override), and the prod
  profile gained the global memtable budget it had been warning about at every
  boot — that trigger flushes one column family, not all of them. Also
  `arena_block_size` down to 64 KB (the 1 MB default is reserved per column
  family) and a size bound on `data/LOG`, which had reached 118 MB.

### Fixed

* **The changefeed missed upserts and engine-side writes.** Two write paths
  bypassed `change_sender`, so a subscriber went quiet while documents appeared
  underneath it. `upsert_batch` returned without broadcasting — that is the path
  replication applies through and the one shard replicas receive on, which made
  the fan-out asymmetric: a remote subscriber saw replicated deletes but never
  the inserts that preceded them. Separately, `StorageEngine::system_collection`
  built its own `Collection`, and `Collection::new` mints a fresh broadcast
  channel, so a handle obtained by column-family name published into a ring no
  subscriber held; it now delegates to the owning database's cache.

* **`_cluster_informations` grew without bound.** The stats gate forgot dropped
  collections in memory but never deleted the documents it had written for them,
  so an instance that creates and drops databases accumulated rows nothing would
  ever remove — measured at 5585 documents against 969 live collections, roughly
  4600 of them orphaned. Stale rows are now deleted as collections vanish, and
  one full reconciliation on startup clears what earlier runs left behind.

* **The embedding sweep ran once per worker.** `check_embeddings` was the only
  periodic sweep without the claiming-lock guard, so every worker enumerated
  every collection in the instance on the same five-second tick.

* **Faster background sweeps on instances with many collections.** The embedding
  and TTL sweeps drove `Database::list_collections` from the database list, and
  that call clones every column-family name in the instance, making each pass
  cost *databases × total collections* string allocations — 46 × 969 on the
  instance this was found on. Both now take a single grouped pass, as the
  cluster stats collector already did.


* **`LET` may follow `LIMIT`.** The parser fixed the clause order at body /
  `SORT` / `LIMIT` / `RETURN`, so a binding written past the limit — which AQL
  accepts — stopped the parse with `Unexpected token: Let. Expected FOR, LET,
  RETURN, INSERT, UPDATE, or REMOVE`. It is now parsed and evaluated on the rows
  that survived the limit, between `LIMIT` and the `RETURN` projection.

  The position is kept, not flattened into the query body: a `LET` before the
  limit is computed for every row the query touches, one after it only for the
  rows returned. Folding them together would have accepted the syntax while
  quietly doing the expensive thing — on a page of fifty rows out of five
  thousand, a correlated subquery would run a hundred times too often.

  Purely additive: the clause was a parse error at that position, so no query
  that parsed before changes behaviour.


## [1.1.1](https://github.com/solisoft/solidb/compare/v1.1.0...v1.1.1) (2026-09-12)

> Written after the fact (2026-09-20). v1.1.1 was tagged by hand rather than
> through release-please, so this file stayed at 1.1.0 while the docs site did
> describe the release. Content taken from
> `doc/app/views/docs/changelog.html.slv`.

### Build

* **Static musl build for glibc-incompatible systems.** CI now builds a fully
  static `solidb-linux-amd64-musl` binary on every release, linked against musl
  libc instead of glibc. `install.sh` tests the downloaded binary and
  automatically falls back to the static build when it fails on a glibc or
  libstdc++ version mismatch, so users on older systems get a working binary
  with no manual intervention.


## [1.1.0](https://github.com/solisoft/solidb/compare/v1.0.2...v1.1.0) (2026-09-03)

### Security

* **A request may fail; it may no longer take the server with it.** Closed the
  paths that killed the process (SQL parser recursion, cyclic Lua tables,
  `RANGE` i64 overflow, `K_PATHS` recursion, WebSocket Lua scripts without a
  hook or memory limit) and the ones that stalled it (Lua pool spin, unbounded
  scatter-gather and `fetch` HTTP, driver payload reads, executors without a
  deadline, the never-scheduled transaction reaper). Every whole-collection
  read on the query path is bounded before the allocation, `COLLECT` streams
  its aggregates, and index builds run on the blocking pool.
* **Three tiers of protected collections, one decision point.**
  `check_write_access(name, WriteActor)` is enforced by the storage write
  getters and covers the document API, SDBQL, the driver, import, truncate,
  blob uploads and the Lua bindings. `_jobs` is writable by name with an Admin
  credential (the Soli framework's job store); `_scripts`, `_services`,
  `_triggers`, `_views`, `_graphs`, `_config` are never written by name.
* **Lua scripts write as their caller, never as the server.** A public
  "insert into `request.body.collection`" script can no longer be steered at
  `_scripts`; refusals surface as 403; `db:query` runs under the caller's
  principal; the REPL carries the identity of the admin who opened it.
* **Admin console login gate** (`ADMIN_UI_PASSWORD` / `ADMIN_UI_ALLOW_NO_AUTH`),
  fail-closed.

### Features

* **Scripts control their HTTP response.** `solidb.status(code)`,
  `solidb.header(name, value)`, `solidb.error(message, code)` (delivered with
  that status), and `response.json / html / redirect / file / cors`.
* **`COLLECT ... WITH COUNT INTO` parses.**

### Bug Fixes

* `solidb scripts test` built `/api/{service}/{db}/...` (the server routes
  `/api/{db}/{service}/...`); `solidb scripts push` did not send the project's
  service.
* Request-level panics in `SLICE`, oversized float literals, blob content types
  and poisoned vector-index locks.

### Documentation

* The scripting section of the docs site rewritten against the code: routes,
  a Services page, Lua 5.4, and only the globals that exist.

### Performance

* **jemalloc now serves RocksDB too, not just Rust.** It was linked with its
  `_rjem_` prefix, so it backed Rust's `GlobalAlloc` and nothing else: every C++
  allocation in RocksDB — block cache, table readers, memtables, iterators,
  compaction buffers, i.e. the bulk of a large instance's memory — went to
  glibc, whose per-thread arena growth is the very thing this dependency was
  added to avoid. Enabling
  `tikv-jemallocator/unprefixed_malloc_on_supported_platforms` routes C and C++
  `malloc` through jemalloc as well, where the existing
  `background_thread` + 2s decay tuning finally applies to it.
  * Measured on the same 613-collection checkpoint, importing 400 000 documents
    across 200 collections under the prod profile, once per variant:

    | | glibc | jemalloc |
    |---|---|---|
    | peak RSS (`VmHWM`) | 1881 MB | 1356 MB |
    | glibc arenas (~64 MB each) | 4 → 20 | 4 → 2 |
    | `[heap]` (brk) | 1094 MB | absent |
    | still held afterwards | 1726 MB, swapped out and never returned | — |
  * This came out of a 613-collection instance being OOM-killed at 21.7 GB RSS
    while holding 6.3 GB of data. The tempting explanation — 613 collections
    times the 64 MB per-collection write buffer is 38.3 GB — is wrong:
    memtables measure 2.2 MB at idle and plateau around 202 MB during that
    import while RSS keeps climbing. The growth tracks bytes written, not
    collections open.
  * The tuning symbol is coupled to the prefix: with this feature it is plain
    `malloc_conf`, and `_rjem_malloc_conf` without. Changing one without the
    other loses the tuning silently, which is what `log_allocator_tuning`
    reports at startup — it prints `background_thread=true` when the conf
    arrived.
  * Not established: whether this alone accounts for the 21.7 GB. One run per
    variant, and 400 000 documents peak at 1.9 GB, not 21.7. The three
    unbounded storage knobs (`--memtable-budget`, `--bounded-index-cache`,
    `--max-open-files`) remain worth setting on large instances.

### Features

* **`/metrics` now attributes memory per component.** A 613-collection instance
  was OOM-killed at 21.7 GB RSS while holding 6.3 GB of data, and there was no
  way to tell which consumer grew — the arithmetic that *looks* like it explains
  that (613 collections times the 64 MB per-collection write buffer) is not
  evidence, because several other consumers are unbounded too. New gauges:
  `solidb_memtable_bytes` and `_total_bytes` (the gap between them is flush
  backlog), `solidb_table_readers_bytes` (index and filter blocks pinned per
  open SST — outside the block cache, and never evicted, whenever
  `--bounded-index-cache` is off and `--max-open-files` is -1, which are the
  prod defaults), `solidb_block_cache_bytes` and `_pinned_bytes`,
  `solidb_sst_files`, `solidb_column_families`,
  `solidb_cached_collection_handles`, and six `solidb_jemalloc_*_bytes` from the
  allocator's own accounting.
  * The jemalloc figures are what separate live data from fragmentation and from
    address space merely kept mapped: the killed process showed 113 GB virtual
    against 21.7 GB resident, and `stats.retained` is the difference between
    that being a leak and it being normal.
  * The block cache is one shared LRU for every column family, so its two
    gauges are read from a single handle — summing them per column family would
    multiply the shared cache by the collection count.
  * Computed on demand at scrape time, never on a timer: it is one FFI property
    read per column family, and this repository has already had to fix a stats
    collector that read ten of them per collection every five seconds.
  * Requires the `stats` feature on `tikv-jemalloc-ctl`, which builds the C
    library with its counters enabled.
  * `solidb_cached_collection_handles` counts the per-database caches, where the
    handles actually live — each carries a `tokio::sync::broadcast` ring, and on
    a 613-collection instance that is a memory figure rather than a statistic.


## [1.0.2](https://github.com/solisoft/solidb/compare/v1.0.1...v1.0.2) (2026-09-01)

### Features

* **`&&` now works as `AND` in SDBQL.** It used to be a syntax error: the lexer
  read `&` without looking ahead, so `a && b` produced two `Ampersand` tokens
  and the parser died on the second with `Unexpected token in expression:
  Ampersand`. `docs/SDBQL_REFERENCE.md` had documented `AND (&&)` all along, so
  the reference was describing something that had never worked. `&&` is a
  strict alias: same boolean result as `AND`, `null && 5` is `false` exactly as
  `null AND 5` is.
  * Single `&` is untouched and still bitwise — `6 & 3` is `2`, and `a &&& b`
    lexes as `&&` followed by a bitwise `&`.
  * Note the deliberate asymmetry with `||`, which is *not* a strict alias for
    `OR`: `OR` returns a boolean, `||` returns the value of whichever side it
    settles on (`null || "x"` is `"x"`, `null OR "x"` is `true`). The two are
    interchangeable inside a `FILTER`, which only reads truthiness, but not in
    a `RETURN` or `LET`. This is now written down in the reference.
  * `!` was already a working alias for `NOT`; verified, unchanged.
  * Applied to both lexers, `src/sdbql/lexer.rs` and `sdbql-core/src/lexer.rs`.

### Fixes

* **A background column-family drop could crash the process at exit.**
  `PendingCfDrops::spawn_dropper` detached its thread with a bare
  `std::thread::spawn` and kept no handle, so a `drop_cf` still inside RocksDB's
  `PersistRocksDBOptions` raced the static destructors that free the global
  option-type registry. The process died with `SIGSEGV` or
  `std::bad_alloc`/`SIGABRT` *after* reporting every operation successful —
  which is why `rbac_admin_endpoints_tests` aborted at exit with all its tests
  green, and the server had the same race on shutdown. The handles are now kept
  and joined from `StorageEngine`'s `Drop`, by whichever clone is the last one
  alive (`StorageEngine` is `Clone` and its `Drop` runs per clone, so a
  `liveness` token identifies the last one rather than blocking a request path).
  Measured on the same binaries, 60 runs each: `db_authorization_tests` 5/60
  failures → 0/60, `rbac_admin_endpoints_tests` → 0/60.

### Performance

* **CI's test job: ~100 minutes → an expected ~25.** The suite was never the
  cost — CI spent **95m 07s compiling and 18.4s running** 2597 tests. Each of
  the ~96 files in `tests/` links its own binary against all of `src/` plus
  RocksDB, and `[profile.release]`'s `lto = "thin"` re-ran ThinLTO over the
  whole dependency graph once per binary. A new `[profile.ci]` inherits release
  — dependencies stay at `opt-level 3`, so the tests still execute in seconds —
  but drops cross-crate LTO and builds the workspace crates at `opt-level 1`.
  `[profile.release]` is untouched: `build-binaries` and `docker` ship it.
* **The CI cargo cache was frozen and over quota.** `actions/cache` refuses to
  save on a primary-key hit, so `target/` stayed at whatever existed when the
  `Cargo.lock` hash was first seen; and caching `target/` whole put the repo at
  17.34 GB against GitHub's 10 GB limit, so the four job caches evicted each
  other in LRU (clippy's was simply gone) and run times swung between 95 and
  136 minutes depending on which one lost. All four jobs now use
  `Swatinem/rust-cache`, which saves on every key change, keys on rustc version
  and `RUSTFLAGS` too, and keeps only dependency artifacts — with `save-if` so
  that only `main` writes.
* **The five benchmarks in `tests/` no longer build by default.** Every test in
  `benchmark_sort`, `benchmark_perf_fixes`, `sdbql_compare_bench`,
  `sdbql_datetime_bench` and `sdbql_string_bench` is `#[test] #[ignore]`, so
  they were paying a full release link each and never running. They are behind a
  `bench-tests` feature now: `cargo test --profile ci --features bench-tests --
  --ignored`. They stay linted, because `cargo clippy --all-targets
  --all-features` still reaches them.

## [1.0.1](https://github.com/solisoft/solidb/compare/v1.0.0...v1.0.1) (2026-09-01)

### Features

* **`solidb-dump --all-databases`** dumps every database the credentials can
  read into one stream. Every record already carried its own `_database`, so
  the combined dump restores to the right place with no `-d`; what was missing
  was a way to ask for all of them without scripting a loop over
  `GET /_api/databases`. That endpoint filters by permission, so this captures
  exactly the databases the principal may read — `_system` included, with its
  credential collections skipped as everywhere else. Conflicts with `-d` and
  `-c`. A database that cannot be listed aborts the dump rather than leaving a
  silently partial file.
* **`solidb-restore --exclude-collection`** skips collections on the way in.
  Repeatable, comma-separated values accepted, and `*` matches any run of
  characters (`--exclude-collection 'events_*'`). The pattern is matched
  against the collection name *in the dump*, so it still selects the right
  records when `-c` is rewriting the target. Every record type is filtered —
  documents, the collection and index declarations, columnar rows and blob
  chunks — so an excluded collection is not created at all; blob framing stays
  intact because the chunk payload is consumed before the record is dropped.
  Excluded records are counted and named in the summary and do not affect the
  exit status, unlike an unroutable record. A pattern that matches nothing
  warns rather than reporting a clean run. Pairs with `--all-databases`:
  `--exclude-collection '_*'` restores the user data out of a whole-instance
  dump without replaying `_system` bookkeeping into a live server.

### Fixes

* **A database with an `_env` collection could not list its collections.**
  `GET /_api/database/{db}/collection` enumerates column families, so `_env`
  appeared in the listing for any database that had ever had an env var set.
  The credential guard added in 1.0.0 then refused to open it, and the `?` in
  the listing handler turned one unlistable collection into a `403` for the
  whole request — for every principal, admin included. Setting a single env
  var (or opening the admin Env page, which creates the collection) was
  enough to make the database's collection list unreachable. Credential
  collections are now skipped in the listing, keyed off the same
  `PROTECTED_COLLECTIONS` list the guard uses so the two cannot drift.
  `_env` is no longer listed at all — it was never readable through this API,
  and the listing publishes a document count and storage stats per entry —
  and the admin-only `/_api/database/{db}/env` endpoints are unaffected.
* **The driver protocol's `list_collections` hid credential collections too.**
  It returned the raw column-family list, so `_env` appeared over the binary
  protocol while the HTTP listing hid it. Names only — every driver read path
  already refused them — but the two listings disagreed, and listing `_env`
  discloses that a database holds provider keys.

## [1.0.0](https://github.com/solisoft/solidb/compare/v0.34.0...v1.0.0) (2026-08-31)

### Security

* **Native HTTPS termination** with `--tls-cert` / `--tls-key`. Previously
  the only way to serve TLS was a reverse proxy in front; the server now
  terminates TLS itself via rustls (no OpenSSL). In dual-port mode the API
  port serves HTTPS while replication stays as configured. On the
  multiplexed port the listener *sniffs* for a TLS ClientHello and only
  handshakes when one is offered, so HTTPS clients get the tunnel (HTTP and
  the native driver protocol both work inside it) while plaintext peers keep
  connecting — the shipped SDKs' driver protocol and the sync/cluster
  transports do not speak TLS yet, and handshaking unconditionally would cut
  every driver client and every inter-node connection off that port. Set
  `SOLIDB_TLS_REQUIRE=1` to refuse plaintext there anyway (safe only on a
  single node with no native-protocol clients). Both flags are required
  together — one without the other refuses to start rather than silently
  listening in plaintext.
* **Per-client API rate limiting.** Only `/auth/login` was throttled; every
  other endpoint could be hammered without bound. The whole router now has a
  per-client-IP sliding-window limiter (default 600 requests / 60s,
  ~10 req/s sustained — generous enough that normal traffic never trips it)
  answering `429 Too Many Requests` with `Retry-After` before any handler
  work runs. Internal cluster traffic (a valid `X-Cluster-Secret`) and CORS
  preflights are exempt — shard forwarding sends one request per document,
  well above any budget meant for external callers. Client identity follows
  the login limiter's rule: socket peer, unless
  `SOLIDB_TRUST_PROXY_HEADERS=1`; a caller that cannot be identified at all
  is not throttled rather than sharing one bucket with everyone else.
  Configure with `SOLIDB_API_RATE_LIMIT` (0 disables) and
  `SOLIDB_API_RATE_WINDOW_SECS`.
* **Driver queries now have a timeout.** HTTP query execution was capped at
  30s but the binary protocol ran `executor.execute` unbounded on a runtime
  thread — a long query over the driver port could pin it forever. Driver
  `Query` and `Explain` now run on the blocking pool under the same 30s cap,
  gated on the same "is this long-running?" predicate the HTTP handler uses
  so point reads keep running inline. A blocking task cannot be cancelled,
  so a mutation that overruns the timeout still commits: its cached
  collections are dropped both at the timeout and again when the write
  actually lands.
* **Tokens in `?token=` are restricted to WebSocket endpoints.** A JWT in
  the query string leaks into access logs, proxy logs and browser history,
  but browser WebSocket clients cannot send an `Authorization` header, so
  the parameter is still accepted for exactly `/_api/ws/changefeed`,
  `/_api/cluster/status/ws` and `/_api/monitoring/ws`, and refused
  everywhere else (`401`, logged) — including `/_api/livequery/token`, the
  REST endpoint that issues those tokens.
* **Panic-surface cleanup in SDBQL.** The lexer's string/template readers
  took the opening quote from `current_char.unwrap()` — unreachable today,
  but an invariant rather than a check — and now receive the quote char
  explicitly (both copies: `solidb` and `sdbql-core`). `DATE_TRUNC`'s year/
  month/week arms return `ExecutionError` instead of panicking when chrono
  arithmetic hits date bounds.

### Hardening

* **cargo-fuzz targets** for the adversarial-input surfaces:
  `sdbql_parse` (full lexer+parser pipeline), `sdbql_lex` (lexer alone),
  `driver_command_decode` (MessagePack command decoding off the TCP port),
  and `restore_jsonl_line` (the JSONL document parsing `solidb-restore`
  performs). See `fuzz/`; run with `cargo +nightly fuzz run <target>`.

* **Replication TCP fails closed without a keyfile.** The HTTP cluster bus
  already required a secret (0.34.0); the multiplexed sync socket still
  skipped HMAC when no keyfile existed. Unauthenticated replication is now
  refused unless `SOLIDB_ALLOW_UNAUTHENTICATED_SYNC=true` is set for local
  tests. `SOLIDB_REQUIRE_KEYFILE=true` still wins.
* **HTTP listeners default to loopback.** Bind address is `127.0.0.1` unless
  `--host` or `SOLIDB_HOST` says otherwise. Use `0.0.0.0` only when something
  in front of the process terminates TLS.
* **Installing Lua is Admin.** Creating or changing `_scripts` / `_services`
  required only Write, so a collection editor could publish unauthenticated
  `/api/{db}/{service}/…` handlers. Mutating those collections now needs
  Admin. New services default to `require_auth: true`. `solidb.env` secrets
  are injected only for authenticated admin scripts.
* **Cluster control-plane HTTP is Admin.** `remove-node`, `rebalance`,
  sync-log prune/stats, cluster info/status, blob rebalance, and the cluster
  status WebSocket accepted any authenticated principal (including `viewer`).
  They now require Admin.
* **Livequery JWTs are path-restricted on `?token=` as well as Bearer.** The
  query-string branch used to accept a livequery token on any authenticated
  route.
* **JWT roles for real `_admins` users are reloaded on each request**, so a
  revoke does not wait for the 24h token TTL.
* **API keys must declare at least one role.** Empty `roles` no longer
  default to `admin`. The admin UI rejects a blank role list the same way.
* **`/metrics` requires authentication** unless `SOLIDB_METRICS_PUBLIC=1`.
  Present `SOLIDB_METRICS_TOKEN` (`X-Metrics-Token` or `Bearer`) or an admin
  JWT.
* **Physical backups are jailed** under `SOLIDB_BACKUP_ROOT` (or
  `{data_dir}/backups`). `..` and paths outside that root are refused.
* **Webhook URLs are SSRF-checked** (loopback, RFC1918, link-local, metadata
  hosts). Permissive TLS for `*.test` / `*.local` requires
  `SOLIDB_ALLOW_INSECURE_WEBHOOK_TLS=1`.
* **`SOLIDB_DB_AUTHZ_MODE=warn` is ignored** unless
  `SOLIDB_DB_AUTHZ_ALLOW_WARN=1`.
* **`SOLIDB_LUA_FAST_MODE` is ignored** unless
  `SOLIDB_LUA_FAST_MODE_UNSAFE=1` (cross-request Lua state leak).
* Passwords must be at least 12 characters. Lua `crypto.jwt_decode` compares
  signatures in constant time. `crypto.random_bytes` / `random_string` cap at
  64 KiB.
* The admin app no longer falls back to `admin`/`admin`. `enable_trust_proxy`
  is off unless you turn it on.

### Features

* **SDBQL gains set operations, recursive CTEs, `RETURN DISTINCT`, `COLLECT
  … KEEP`, the `NONE` quantifier, and standalone `OFFSET`.** Query blocks can
  be combined with `UNION [ALL]`, `INTERSECT`, and `EXCEPT` (`FOR … RETURN …
  UNION ALL FOR … RETURN …`; either side may be parenthesized; duplicates are
  removed except for `UNION ALL`). Chains follow SQL precedence — `INTERSECT`
  binds tighter than `UNION`/`EXCEPT`, which chain left to right — and rows
  are compared by value, the same equality `UNION()`/`INTERSECTION()` use.
  `WITH RECURSIVE name AS (<anchor> UNION ALL <step>)` iterates the step until
  it stops producing rows — inside the step the CTE name is bound to the rows
  of the *previous* iteration (hierarchies, org charts, transitive closures),
  with safety caps at 1,000 iterations / 1M rows. `RETURN DISTINCT expr`
  deduplicates result rows (first occurrence wins). `COLLECT … INTO g KEEP v1,
  v2` restricts which in-scope variables are stored in the group arrays (an
  unknown name is an error). `NONE(x IN arr SATISFIES cond)` — and the
  function form `NONE(arr, x -> cond)` — is true when no element satisfies.
  `OFFSET n` works alone or as `LIMIT n OFFSET m`. A CTE declared before a set
  operation binds in every operand, and operands, CTE bodies and subqueries
  are all executed as full query blocks — their own `WITH`, pre-`FOR` `LET`s,
  `SORT`/`LIMIT` and nested set operations all apply. Permission checks, query
  caching, cache invalidation, the long-running-query gate and
  `has_mutations()` all see through set-operation operands and CTE bodies.
* **Query-driven auto-indexes (opt-in).** Collections with `autoIndex: true`
  (or unset + `SOLIDB_AUTO_INDEX=1`) create a persistent `_auto_{field}`
  index the first time a `FOR` + `FILTER` equality/range miss would have used
  one. Requires Write or Admin on every query route, and a query with no
  principal at all (internal view refreshes, queue jobs, stream tasks) never
  creates one. Cap 16. Explicit `autoIndex: false` overrides the env var.
  Nested field names keep dots. Null comparisons, `_key`/`_id`/`_rev`,
  sharded collections, SORT, filters a composite index already covers,
  collections above `SOLIDB_AUTO_INDEX_MAX_DOCS` (default 1,000,000, `0`
  disables) and fields no document carries are not auto-indexed.
  `EXPLAIN` reports `auto_index_candidate` without creating.

* **Driver queries carry the session principal.** The binary protocol built
  its query executor without one, so `CURRENT_USER`, `CURRENT_ROLES` and row
  policies were inert over the driver while they applied over HTTP. A row
  policy now filters driver reads too.

* **`--no-lua` / `SOLIDB_NO_LUA=1` skips the Lua VM pool.** Custom scripts,
  `/api/{db}/{service}/…`, and the REPL return 501; a trigger whose action is
  a Lua script fails its job immediately, without retries. Script documents
  can still be stored. Use this on nodes that never run Lua to drop the idle
  RSS of the pre-warmed VMs (at least four states).

* **SDBQL string functions are AQL-shaped and Unicode-correct.** Offsets and
  `LENGTH` on strings are Unicode scalar counts (`BYTE_LENGTH` is UTF-8
  bytes). `FIND_FIRST` / `FIND_LAST` take an optional start/end. `SUBSTRING`
  accepts a negative start. `CONTAINS` can return a character index.
  `LIKE(text, pattern, caseInsensitive?)` is a function as well as an
  operator. Added `REGEX_MATCHES`, `REGEX_SPLIT`, `REPEAT`, `LPAD`/`RPAD`,
  `JOIN`, `MASK`, `WORD_COUNT`, `TRUNCATE_TEXT`, `RANDOM_TOKEN`. `ENCODE_URI`
  percent-encodes UTF-8. Null string arguments propagate as null. Regexes
  go through `safe_regex` and a compile cache. `REPEAT` / pad results are
  capped at 1 MiB.
* **SDBQL array, math, and object functions that the reference already
  listed now exist.** `TAKE`, `DROP`, `CHUNK`, `ZIP`, `CONTAINS` on arrays;
  `MOD`, `CLAMP`, variadic `MIN`/`MAX`; `GET(obj, "a.b", default)`,
  `DEEP_MERGE`, `ENTRIES`, `FROM_ENTRIES`, `JSON_POINTER`. `NTH` accepts a
  negative index. `VAR_SAMP` / `STDDEV_SAMP` divide by `n-1`. `RANGE`
  refuses more than 1M elements. `SHIFT([])` no longer panics.
* **SDBQL gains time-series, sketches, semantic operators, and query HOFs.**
  `MAP`/`FILTER`/`FLAT_MAP`/`GROUP_BY`/`SORT_BY`/`WINDOW_BY` take lambdas
  without requiring `|>`. `<=>` is vector cosine distance or a three-way
  compare; binary `~` is trigram semantic match. Added `DELTA`, `RATE`,
  `FILL`, `RESAMPLE`, `ASOF JOIN … ASOF left, right [BACKWARD|FORWARD|NEAREST]
  TOLERANCE`, `APPROX_COUNT_DISTINCT`, `APPROX_PERCENTILE`, `APPROX_TOP_K`,
  `SKETCH_MERGE`, `MATCH_SEQ`, `SEMANTIC`, `REDACT`. Graph `FOR v, e, p`
  binds a path object; `PRUNE expr` stops expansion; `SHORTEST_PATH … OPTIONS
  { weight: "cost" }` is parsed. `FOR coll SYSTEM_TIME AS OF ts` and
  `SNAPSHOT_DIFF` read versioned history. `CURRENT_USER`/`CAN`/`ROW_POLICY`
  use the request principal. `EMBED`/`EXTRACT` call the configured LLM;
  `CITE`/`GROUNDED` have a lexical fallback.
* **SDBQL graph, search, GeoJSON, and identity helpers.** Weighted
  `SHORTEST_PATH OPTIONS { weight }` uses Dijkstra. Added
  `ALL_SHORTEST_PATHS`, `K_SHORTEST_PATHS`, `K_PATHS`, `GRAPH name` as the
  edge collection, and one-pattern `MATCH (a:coll {_key: k})-[:edge*1..n]->(b)`.
  `SEARCH` is a scored filter; `TOKENS`/`PHRASE`/`BOOST`/`SEARCH_SCORE` are
  in-memory analyzers (not Arango Views). GeoJSON constructors and
  `GEO_CONTAINS`/`GEO_INTERSECTS`/`GEO_IN_RANGE`/`GEO_AREA`.
  `PARSE_IDENTIFIER`/`PARSE_COLLECTION`/`PARSE_KEY`, `UNSET_RECURSIVE`/
  `KEEP_RECURSIVE`, `ZIP_OBJECT`, `DATE_ROUND`, `APPLY`/`CALL`, `MINHASH*`.
  `insert_batch`/`upsert_batch` and transactional write batches record
  version history. `VALID_TIME AS OF` /
  `FROM … TO` filters `valid_from`/`valid_to` fields.
* **Named graphs, search views, document ACL, and index-backed search.**
  `CREATE_GRAPH` / `DROP_GRAPH` / `GRAPH_INFO` store `{vertices, edges}`
  in `_graphs`; `GRAPH name` resolves the first edge collection from that
  catalog (bare edge-collection names still work). `CREATE_VIEW` /
  `DROP_VIEW` register a `type: "search"` alias in `_views` so
  `FOR d IN view` scans the backing collection. `SEARCH_INDEX(coll, field,
  query [, limit])` walks a fulltext index. `CAN("read", doc)` honours
  `owner` / `_owner` and `_acl.{action}` (user, role, or `*`) after the
  collection-level grant. `ZIP(keys, values)` returns an object when the
  first array is all strings. `K_SHORTEST_PATHS` uses Yen’s algorithm.

### Performance

* **SDBQL set and slice helpers no longer walk the array twice.** `UNIQUE`,
  `UNION`, `INTERSECTION`, `MINUS`, and `COUNT_DISTINCT` hash values (seahash,
  collision-checked) instead of `serde_json::to_string` or `Vec::contains`.
  `APPEND` / `UNSHIFT` / `FLATTEN` reserve; `SHIFT` copies the tail instead of
  `remove(0)`. `SORTED` uses `sort_unstable_by`. `KEEP` / `UNSET` copy only
  surviving keys. ASCII `SUBSTRING` slices bytes.

* **SDBQL date functions share one parser and no longer live in two modules.**
  `YYYY-MM-DD` and second-resolution epochs parse. `DATE_ADD` uses calendar
  months (31 Jan + 1 month → 28/29 Feb). Added `DATE_COMPARE`, `DATE_LEAPYEAR`,
  `DATE_MILLISECOND`, `DATE_ISOWEEKYEAR`. `DATE_DIFF` unit is optional.
  `DATE_TRUNC` accepts `week`. `HUMAN_TIME` says `in N minutes` for the future.
  Null date arguments propagate.

* **SDBQL function dispatch is prefix-routed.** `UPPER` no longer walks the
  `DATE_*` / `SQRT` match arms. Phonetic math shadows of `ABS`/`ROUND`/`SQRT`
  are gone. Added AQL-shaped `BIT_AND`/`BIT_OR`/`BIT_XOR`/`BIT_NEGATE`/
  `BIT_SHIFT_*`, `OUTERSECTION`, `IS_DATE`, `IS_KEY`, `GEO_EQUALS`. `COUNT`
  on an object is the key count. `TO_NUMBER(null)` is null. Crypto helpers
  no longer clone the input string.

### Fixes

* **A failed index backfill no longer leaves a half-built index behind.**
  `create_index` persisted the index metadata before writing the entries, so
  an interrupted build (disk full, shutdown) left an index that `get_index`
  reported as ready and that later lookups silently under-returned from. The
  metadata is now rolled back on failure. The backfill also streams the
  column family instead of collecting every decoded document first, and
  `IndexStats.indexed_documents` now counts the documents actually indexed
  rather than the documents scanned.
* **`LENGTH("users")` is no longer a collection count.** If the string
  happened to be a collection name, `LENGTH` returned the document count
  instead of the character length. Use `COLLECTION_COUNT("users")` or
  `LENGTH((FOR d IN users RETURN 1))`.
* Lua string functions no longer live in two modules with different
  semantics (phonetic vs builtins). One evaluator, one set of rules.

### Removed

* **The client-facing job and cron queue is gone.** Application background jobs
  now live in the Soli framework, which claims and runs them in its own process
  on whichever database it is configured for. SolidB no longer needs to schedule
  application work, so the queue it exposed for that purpose is removed:

  * **HTTP** (10 endpoints): `GET/PUT /_api/database/{db}/queues…`,
    `GET /…/queues/{name}/jobs`, `POST /…/queues/{name}/enqueue`,
    `DELETE /…/queues/jobs/{id}`, `POST /…/queues/jobs/{id}/run-now`, and all
    four `/_api/database/{db}/cron` routes.
  * **Driver protocol** (8 commands): `list_queues`, `list_jobs`, `enqueue_job`,
    `cancel_job`, `list_cron_jobs`, `create_cron_job`, `update_cron_job`,
    `delete_cron_job`.
  * **Lua**: the `db:enqueue(queue, script, params, options)` global.
  * **Rust API**: `queue::{CronJob, QueueConfig}`, `QueueWorker::check_cron_jobs`.
  * **Clients**: the jobs and cron sub-clients in the JS, Ruby, PHP, Python, Go,
    and Elixir SDKs, plus the queue command variants in the Rust client.
  * **UI**: the admin Queues and Cron pages, and the CLI TUI Jobs tab. Tab `5`
    is now Cluster.
  * Per-queue pause and concurrency settings (`_queue_config`), which were only
    reachable through the removed endpoint.

  **Triggers keep working.** A trigger still fires by inserting a row into
  `_jobs`, and the worker still claims that row and runs its Lua script or posts
  its signed webhook. That dispatcher, the HMAC signing, and the `Job` /
  `JobStatus` types all remain. Embedding generation and materialized-view
  refresh are untouched.

  **Action required.** Any caller of the endpoints, driver commands, SDK
  sub-clients, or `db:enqueue` above must move to Soli's job engine. Let SolidB's
  queue drain before you upgrade: a `pending` row that no trigger created will
  never run. Stored `_cron_jobs` and `_queue_config` collections become orphan
  data — no code reads them, and **a cron schedule you configured stops
  firing, with no error**. Drop those collections when you are ready.

## [0.34.0](https://github.com/solisoft/solidb/compare/v0.33.0...v0.34.0) (2026-08-05)

Mostly a clustering release. Multi-machine replication could not work at all, and each fault hid the next, so every fix below was found by deploying two real nodes rather than by a test.

**Two changes can stop a node that used to start:** the replication bus now requires a shared secret, and an unroutable `--advertise` address is refused when peers are configured. That is what makes this a minor release rather than a patch — read those two entries before upgrading a running cluster.

### Security

* **Credential collections are no longer readable at `Read`.** `_env` is where SoliDB tells you to put provider API keys, but it was an ordinary collection: any principal with `Read` on the database could dump every key through `GET /_api/database/{db}/env`, the document API, SDBQL (`FOR d IN _env`), or the driver protocol. The same held for `_admins` (argon2 password hashes) and `_api_keys`. These three are now refused by every path that takes a caller-supplied collection name, and the `/env` endpoints require `Admin` on the database — which is what the documentation already promised. Server-side readers (the LLM client, authentication, the Lua `solidb.env` binding) are unaffected. Because credentials are no longer reachable through the query API, `solidb-dump` skips them and says so; capture them with a physical backup (`POST /_api/backup`).
* **The cluster bus fails closed instead of open.** `seal_cluster_message` and `open_cluster_message` signed and verified *when a secret was configured*; with none, both arms fell through and sent unsigned / accepted unverified. So a cluster started without a keyfile had no authentication on its replication bus and looked identical to one that did. The asymmetry was the dangerous part: a node *with* a secret rejects unsigned messages, a node *without* one accepts both, so one misconfigured member silently downgraded what it would take from anyone. A shared secret is now required. **Action required:** a cluster without a keyfile will not start.

### Features

* **`--advertise` sets the address peers should use to reach a node.** Defaults to `--host`. The address a node *listens* on and the address it *advertises* are different questions and only one of them can be guessed; before this flag existed the advertised one was hardcoded to loopback (see the fix below). A hostname is accepted without resolving: resolving here would let a DNS answer decide whether a node may start, and that answer can differ from the one a peer gets.
* **`Command::Query` gains a `cache` flag.** Defaults to true so older clients keep the cached path; set it false to force a real execution, the same way HTTP `/cursor` takes `"cache": false`.
* **`solidb-client` gains `send_command_on(idx, …)` and `authenticate_pool()`.** Needed to authenticate every socket of a pool rather than one (see the fix below), and useful directly when a command must land on a chosen connection.

### Fixes

* **A cluster can replicate across machines.** The advertised replication address was hardcoded to `127.0.0.1`, with no flag and no override, so every node told every peer to reach it at an address each peer reads as itself: a multi-machine cluster could not replicate, structurally, while logging nothing unusual. New `--advertise` flag, defaulting to `--host`. **Action required:** with peers configured, an unroutable value (loopback, `0.0.0.0`, `::`, `localhost`) is now refused at startup and the error names both ways to fix it — a cluster that silently cannot replicate is worse than one that will not start. Loopback is refused only when at least one peer is elsewhere, so two nodes on one host still work. A hostname is accepted without resolving: resolving here would let a DNS answer decide whether a node may start, and that answer can differ from the one a peer gets.
* **A fresh cluster gets an admin account.** `is_joining_cluster` was only "peers is not empty", so in a cluster whose members list each other, every node skipped creating `_admins` — the first one included. Nothing created an admin, nothing errored, and the cluster answered `401` to everything with four INFO lines to explain it. The database cannot distinguish "I am joining an existing cluster" from "we are all starting at once" from a peer list, so the skip is now a WARN naming both ways out: start the first node with no `--peer`, or set `SOLIDB_ADMIN_PASSWORD`.
* **A joining node can ask for the data that predates it.** `_admins` never reached a node that joined, so the peer answered `401` forever and an application could only ever point at the seed. Three faults stacked: the sync worker's command sender was discarded at construction (`let (_tx, rx) = …`), so no `SyncCommand` could ever be sent and `RequestFullSync` was unreachable although defined, handled and implemented; the full-sync framing wrote `[length][bincode]` while its only reader expected `[compressed][length][bincode]`, shifting everything by a byte; and the document batch was `bincode`-encoded from `Vec<serde_json::Value>`, which serialises but can never deserialise, because reading a self-describing type means asking the format what comes next and bincode stores no type information to answer with. Full sync had therefore never once completed. The sender is kept, a joining node asks the seed it joined through for a full sync, and a failure to ask is logged as an error stating exactly what the node will and will not have.
* **A joined member knows the cluster it joined.** `--advertise 10.0.0.1:6746` became `10.0.0.1:6746:6746`, because the port was appended unconditionally to a value that already carried one — and the flag is written both ways in practice, since its help says "the address peers should use" while its default is `--host`, a bare host. That address does not resolve, and the one place it mattered — the seed answering a `JoinRequest` with the peer list — discarded its error. So a joining node was a member from the seed's point of view and knew nobody from its own: `solidb_cluster_healthy_nodes` read 2 on the seed and 1 on the member, with nothing logged on either side. `with_port` now attaches a port only when there is not one, bare IPv6 gets brackets first (appending to `::1` gives `::1:6746`, which parses as a different address entirely and fails only at connect time), and the send logs its failure, naming what the operator is left with.
* **Sync frame decoding is symmetric.** `encode` returned a frame and `decode` took a body, so every caller had to strip a header whose length only lived inside `encode`. Thirteen tests still sliced the old 4-byte header and failed with the same "expected variant index 0 <= i < 27" error the header change was made to fix — which read as a regression in the thing just repaired. Missed because only `--lib` was run. There is now `decode_frame` and `HEADER_LEN`, all fourteen call sites go through them, a short frame and a frame that lies about its length are refused by name rather than by a discriminant error, and a test fails if the constant and the writer ever disagree again.
* **The native driver authenticates its whole pool.** Authentication is per-socket state — the server records it against the connection, not against a client identity or token — but `auth()` sent its handshake through the round-robin `send_command`, so exactly one connection of the pool was authenticated and the rest stayed bare; the next command landed on a bare one and failed with `Authentication required`. Every `pool_size > 1` client was therefore unusable, including the Rust crate's own `benchmark` binary, which is why the TCP transport read as broken rather than merely unmeasured. Adds `send_command_on(idx, …)` and `authenticate_pool()`. With it fixed the benchmark completes for the first time: TCP does 21,606 sequential inserts/s against HTTP's 9,967 (2.2x) and 40,378 reads against 10,646 (3.8x).
* **Document writes over the driver invalidate the query cache.** Document insert/update/delete/bulk over the native protocol left the shared query-result cache serving stale rows to both the driver and the HTTP `/cursor` path. Each mutation now invalidates the collection, matching the HTTP handlers.

### Performance

* **The driver's query handler caches like `/cursor` does.** It called `parse` directly where the HTTP `/cursor` handler uses the prepared-statement cache, and it had no result cache at all, so it executed every query for real while HTTP replayed a memoized result. That measured as the driver being 16% *slower* on a 50-row projection, with server CPU per request nearly doubling (127 -> 216us) — which reads as "the binary protocol is bad at queries" and was really "one handler caches and the other does not". It now uses `parse_if_needed`, memoizes read-only results per (database, query, bind vars), and invalidates the collections a mutating query touches, on the same terms as the HTTP handler. Same cell after: 50,106 req/s against HTTP's 35,726, on 49-50us of server CPU against 106-123us — 1.40x the throughput on under half the CPU, because MessagePack costs less to produce than the HTTP JSON response and there is no HTTP framing to build.

## [0.33.0](https://github.com/solisoft/solidb/compare/v0.32.2...v0.33.0) (2026-07-27)

### Features

* **Columnar collections are a first-class SDBQL data source.** A columnar collection was reachable from SDBQL through exactly one shape, `FOR x IN c COLLECT AGGREGATE … RETURN …`. Adding a `FILTER`, `SORT`, `LIMIT` or join made the same collection report *CollectionNotFound*, because columnar rows are not stored under the document prefix the scanner walks. `FOR` now resolves columnar collections directly, so filters, sorts, limits, joins and subqueries work, and columnar data can be combined with documents, edges and vector search in one query. Filter and projection pushdown are not implemented yet, so a selective filter over a large collection still reads less through the `/columnar/…/query` endpoint.
* **Physical backup.** `POST /_api/backup` (admin) takes a RocksDB checkpoint of the whole instance: near-instant, hard-linked, point-in-time consistent across collections. Restore by pointing a server at the directory. `solidb-dump` remains the per-database and cross-version path. Because a checkpoint hard-links SSTs on the same filesystem, copy it elsewhere — it is not protection against losing that volume.

### Fixes

* **Columnar aggregates returned wrong results rather than errors.** Four bugs: the `RETURN` clause was ignored (`RETURN {sum: total}` came back as `{"total": …}`, and a scalar `RETURN` came back as an object); grouped queries dropped every aggregate after the first, so `AGGREGATE lo = MIN(…), hi = MAX(…)` lost `hi`; group and aggregate columns were reported under internal storage names instead of the `COLLECT` variables; and string group keys were double-encoded, so `a` came back as `"\"a\""`. The last of these was fixed in the storage layer, so the `/columnar` REST endpoint benefits too.
* **Index definitions replicate.** An index created on one node existed only on that node: there was no `CreateIndex` operation in the sync protocol, so peers ran unindexed scans and never enforced a unique index they did not have. Worst, the TTL sweep skips a collection with no TTL index, so documents expired on the node where the index was created and lived forever on every other node. Index creation is also shard-aware now — previously an index on a sharded collection was built on the logical collection, which holds no documents.
* **Offline sync writes are persisted.** `/_api/sync/push` validated the session, appended to the replication log and returned `{"accepted": N}` without ever writing to storage, so pushed documents never existed. `/_api/sync/conflicts` and `/_api/sync/resolve` now return `501` instead of an empty list and `{"success": true}`; real conflict detection needs per-document version vectors, which storage does not yet carry.
* **Blob under-replication repair.** Blob chunks replicate inline at upload and are absent from both recovery paths, so a chunk missed while a peer was down stayed missing. The rebalance worker now scans for under-replicated chunks and re-pushes them.
* **Safer `solidb-dump` / `solidb-restore`.** Columnar indexes go through `columnar_index` records rather than schema `indexed` flags, document dumps are enveloped to avoid field collisions, index-list failures surface, and a partial dump or restore exits non-zero. Adds `--scheme`, `--overwrite` (import `mode=upsert`), path encoding and auth validation.
* **Dropping a database requires typing its name.** The admin confirm modal takes a name confirmation, and the endpoint rejects the delete unless it matches.

### Performance

* **Small responses are no longer gzip-ed.** Compression had a 32-byte floor, so every client sending `Accept-Encoding` paid a fixed per-response CPU cost on replies too small to benefit: a ~300B cursor response spent ~216µs compressing (65% of the request envelope) and a 65B health response *grew* to 88B. The 1-doc query path measured 42.7k req/s with compression against 103k req/s without. The floor is now 4 KB, overridable with `SOLIDB_GZIP_MIN_BYTES` if you are bandwidth-bound rather than CPU-bound.

### Build

* **Supply-chain checks in CI.** `cargo-deny` (advisories, bans, licenses, sources), clippy widened to `--all-targets --all-features`, and a declared MSRV verified by a job that builds it. Two advisories were fixed by version bumps rather than ignored.
* **Releases are gated on the docs site matching `Cargo.toml`.** `scripts/check_docs_sync.sh` runs as the `docs-sync` CI job and at the top of `scripts/release.sh`, so a stale version pill or a missing changelog section stops the release before a tag or a crates.io publish exists.

## [0.32.2](https://github.com/solisoft/solidb/compare/v0.32.1...v0.32.2) (2026-07-25)

### Fixes

* **Blob collections are restorable from a whole-database dump.** `solidb-dump` streamed the server's single-collection `/export` output verbatim, and those records name neither the database nor the collection, so `solidb-restore` aborted on the first one with *"No collection specified in doc or args"*. The dump now injects the routing metadata, copying binary payloads through byte for byte.
* **Collections larger than 10,000 documents are no longer silently truncated.** The dump asked for `batchSize` 1,000,000 and read only the first response, but the server clamps it to 10,000. It now follows the cursor, and warns when the number of documents dumped differs from the reported count.
* **Empty collections survive a round trip.** A collection with no documents and no indexes wrote nothing at all and disappeared from the dump. Every collection now leads with a declaration record carrying its type, so edge, blob and timeseries collections come back as themselves rather than plain document collections.
* **Columnar collections are dumped and restored.** They live behind their own API and were skipped entirely, while their backing `_columnar_*` column family was exported as a phantom empty document collection.
* Restore skips an unroutable record instead of aborting the whole run, creates the database once per run rather than once per collection, and treats "already exists" index clashes as success.

## [0.32.1](https://github.com/solisoft/solidb/compare/v0.32.0...v0.32.1) (2026-07-24)

### Fixes

* **`solidb-restore` now honours `--database` / `--collection`.** Both flags are documented as overrides, but the target was resolved as "name embedded in the dump, falling back to the flag". Since every dump emits `_database` and `_collection`, the fallback was unreachable and both flags were silently ignored — `solidb-restore -d staging --input prod.dump` restored into `prod`. The CLI flag now wins and the dump's name is the fallback, across document, blob-chunk and index records. **Operators who relied on the old behaviour to restore a dump back into its original database can simply omit `-d`.**

## [0.32.0](https://github.com/solisoft/solidb/compare/v0.31.0...v0.32.0) (2026-07-19)

### Features

* **Windows x86_64 builds**: releases now include `solidb-windows-amd64.zip` (`solidb.exe`, `solidb-dump.exe`, `solidb-restore.exe`) alongside the Linux and macOS tarballs. Two caveats for operators:
  * `--daemon` is Unix-only and exits with an error. Run SoliDB in a console, or wrap it with a service manager such as NSSM or `sc.exe`.
  * The generated `.admin_password` file is written with default ACLs rather than the owner-only permissions used on Unix. Restrict the data directory yourself on a shared machine.
  * FUSE (`solidb-fuse`) remains Unix-only, and `solidb update` still does not support Windows.

### Changes

* **TLS moves from OpenSSL to rustls.** OpenSSL is no longer in the dependency graph at all. The Docker image no longer installs `libssl3`, and building from source no longer needs `libssl-dev` (or Perl/NASM on Windows). Certificate validation now uses the platform trust store via rustls rather than OpenSSL; `ca-certificates` is still required in the container image.

### Performance

* Vector-index persistence is throttled to at most once per 5s behind a dirty flag, with a shutdown flush, instead of re-serializing the whole index (all vectors + HNSW graph) after every write batch. Bulk loads into embedding-bearing collections are no longer O(batches × index size).
* Document updates that leave every vector index's embedding unchanged skip the delete+reinsert entirely, so an incremental sync that only rewrites metadata pays no HNSW churn.

## [0.31.0] (2026-07-14)

- Added opt-in document history and time-travel reads, scheduled materialized views and persistent stream window results.
- Added a semantic query cache, filtered vector search, automatic embeddings, reranking, retrieval pipelines and graph analytics.

## [0.26.4](https://github.com/solisoft/solidb/compare/v0.26.3...v0.26.4) (2026-06-11)

### Security

* **Per-database authorization on the data plane**: every `/_api/database/{db}/...` route (documents, queries, collections, indexes, blobs, scripts, queues, triggers, ...) now enforces the caller's role permissions and API-key database scope. Previously only authentication was checked — any valid token could read/write any database. Notes for operators:
  * Set `SOLIDB_DB_AUTHZ_MODE=warn` for a dry-run release: denials are logged on the `audit` target but allowed. Default is `enforce`.
  * Pre-RBAC users and API keys hold the `admin` role (existing migration) and are unaffected. JWTs minted without roles are now denied on data routes.
  * `truncate`, `DROP collection` and the db-scoped Lua REPL now require `Admin` (the built-in `editor` role loses them).
  * Database-scoped API keys can no longer perform global operations (create/delete database, role and key management) even when they carry the `admin` role, and `GET /_api/databases` only lists databases the caller can read.
  * Mutating SDBQL/SQL submitted through read endpoints (`/cursor`, `/sql`, transactional `/query`) is upgraded to a Write permission check after parsing.
  * WebSocket changefeed subscriptions and live queries check Read permission on the target database; livequery tokens inherit the requester's identity/roles.
  * The binary driver protocol resolves roles at auth time and checks every command against its `database` field (connections are no longer trusted to stay on the database they authenticated against).
* **Cluster control messages are HMAC-signed**: when a keyfile is configured, membership/heartbeat/rebalance messages on the multiplexed port are wrapped in a signed envelope (timestamp + nonce + HMAC-SHA256) and unsigned or stale messages are rejected. The read is also size-capped (1 MB) and time-bounded. **All nodes in a cluster must upgrade together.**
* **Keyfile required for clusters**: a node configured with `--peers` now refuses to start without a keyfile instead of silently running an unauthenticated cluster.
* **Replication slowloris protection**: sync protocol reads are time-bounded (partial headers/payloads can no longer hold connections open forever).
* **Lua resource limits**: scripts run under a 64 MB memory cap (`SOLIDB_LUA_MEMORY_LIMIT_MB`) and a 30 s execution deadline (`SOLIDB_LUA_TIMEOUT_SECS`).

### Fixes

* **Truncate now replicates from every path**: the binary driver and materialized-view refresh previously truncated locally without writing to the replication log, leaving replicas with stale data. Driver document/collection/database mutations and driver queries now also feed the replication log (they previously never replicated at all).
* Stream processors clear their buffered window when the source collection is truncated instead of aggregating over deleted data.
* Materialized-view refresh reports the number of removed documents in mutation stats.

### Performance

* JOINs scan the joined collection once instead of once per left-side row.
* Graph traversals without a `_from`/`_to` index build an in-memory adjacency map (one scan) instead of rescanning the edge collection for every visited vertex; `ANY`-direction traversals use the indexes when both exist.
* Shortest-path queries scan the edge collection once per search instead of once per visited vertex.
* Per-username role lookups are cached (30 s TTL, invalidated on grant/revoke) instead of scanning `_user_roles` on every request; driver API-key auth uses the shared O(1) key cache instead of scanning `_api_keys`.
* Cursor store is capped at 10 000 concurrent cursors (oldest evicted); shard healing backs off exponentially (up to 5 min) when peers are unreachable; the sync worker warns loudly when an unacknowledged peer blocks log pruning.

## [0.21.2](https://github.com/solisoft/solidb/compare/v0.21.1...v0.21.2) (2026-03-24)

### Improvements

* **SORT performance & correctness**: Stable sort preserves original order of equal elements; Index optimization for SORT without LIMIT; Pre-evaluation of sort expressions with proper error handling; Lexicographic array comparison element-by-element

## [0.9.0](https://github.com/solisoft/solidb/compare/v0.8.0...v0.9.0) (2026-02-08)


### Features

* add default service parameter to script creation in tests ([ed6de25](https://github.com/solisoft/solidb/commit/ed6de254b73b9701360d1ce9745132086b29a749))

## [0.8.0](https://github.com/solisoft/solidb/compare/v0.7.0...v0.8.0) (2026-02-08)


### Features

* ACID on node ([865d293](https://github.com/solisoft/solidb/commit/865d293de170c05289e92cf7e4aa89c8164ad86c))
* add authorization error handling to DbError enum; enhance authentication logic in server components and update expression attributes for improved consistency ([32f4246](https://github.com/solisoft/solidb/commit/32f42464175b4c7654ab2d79973b6a4270b056eb))
* add Belote game routes and remove Sdbql timing wrapper ([102670c](https://github.com/solisoft/solidb/commit/102670cdbc03f3c49785dc05b2cbe811fd542127))
* add columnar index management features including creation, deletion, and listing routes; enhance server handlers and UI components for improved user interaction ([41836b9](https://github.com/solisoft/solidb/commit/41836b9a990be9d8e0daab23fbf702ef2b6cdc90))
* add comprehensive unit tests for error handling, cluster configuration, health monitoring, node management, and storage operations; enhance documentation for new features and improve test coverage across various modules ([439b91d](https://github.com/solisoft/solidb/commit/439b91d757822f4aab00d9748cbbbc9e53f7b28d))
* add curve25519 key agreement function and ISO 8601 timestamp formatting ([90bcb21](https://github.com/solisoft/solidb/commit/90bcb219a701a469c0bcf95854401c6a06545a20))
* add debug panel to talks components for enhanced local stream diagnostics; implement helper functions for PWA mode and video reference status checks ([c08b6ea](https://github.com/solisoft/solidb/commit/c08b6ea80d2a430439c8870f11feff23176651db))
* add debug_data action to CalendarController for user event insights and update routes to include debug endpoint ([05018b6](https://github.com/solisoft/solidb/commit/05018b6a92cd6f68fad05eaefa0b72fe218c6966))
* add delete schema functionality to collections controller; update routes and enhance modal UI with documentation link ([e34b6ee](https://github.com/solisoft/solidb/commit/e34b6eed49a2cd0c27dcf0908595f608c85e86a5))
* add detailed documentation for Array Spread Operator, including usage examples and notes on behavior with missing fields ([6852c4b](https://github.com/solisoft/solidb/commit/6852c4b8fa7ac2bd5ce59d99da15301be2c8c2b0))
* add Docker cluster setup instructions to documentation, including commands for generating shared keyfile and starting a 3-node cluster ([8362a17](https://github.com/solisoft/solidb/commit/8362a17335cdc8c989a2f3d40a0061004e6f0a43))
* add environment variable management routes and handlers; enhance dashboard and sidebar UI components for improved user access to environment variables ([fadde74](https://github.com/solisoft/solidb/commit/fadde747b4b39f96f2a405a4b4a3762b36767deb))
* add function call handling for LEFT and RIGHT tokens in parser ([3cfd0fa](https://github.com/solisoft/solidb/commit/3cfd0fa14332a9c39ff6d0c2a2bcd1e9937b8d15))
* add functionality to manage channel members in talks component; implement add and remove member features with corresponding API routes; enhance UI for member management in talks-header and talks-sidebar components ([392d928](https://github.com/solisoft/solidb/commit/392d928190792c5ff734698cd4f859a131329fb2))
* add fuzzy string matching and similarity functions to enhance expression evaluation, introducing FuzzyEqual operator and new SIMILARITY and FUZZY_MATCH functions for improved text comparison capabilities ([163c50c](https://github.com/solisoft/solidb/commit/163c50c07899c6c31f262f69dc585364b735bdef))
* add Gemini provider support and update documentation ([77fbf91](https://github.com/solisoft/solidb/commit/77fbf91473e43dec77d88d9bbb4f17286dec4f27))
* add generic content generation endpoint and enhance LLMClient ([17c04b3](https://github.com/solisoft/solidb/commit/17c04b3000f5e1aa624908073f948585c7aa9f55))
* add HNSW support for vector search, including ef_search parameter for improved recall and performance, and update documentation to reflect new functionality ([cbab1db](https://github.com/solisoft/solidb/commit/cbab1dbacd89501d1a7447b2d0d35b675f1f5c30))
* add HUMAN_TIME and HIGHLIGHT functions to query executor ([00e1722](https://github.com/solisoft/solidb/commit/00e1722d009987b1214d5acc06c63dd851a96ba5))
* add JOIN operations support to SDBQL ([eca4a23](https://github.com/solisoft/solidb/commit/eca4a2361fe9127b1e398eebb566172d9a6f2b4e))
* add JSON functions documentation to scripting-utils ([440b6d2](https://github.com/solisoft/solidb/commit/440b6d286caca870bfea88eea642b6d9820c003e))
* add JSON schema validation support in collections; enhance error handling for schema validation and compilation; update API routes for schema management in collections ([3300b92](https://github.com/solisoft/solidb/commit/3300b9299c3a95263625f3efb70fa6e4bbfd7e1e))
* add missing migration ([0325075](https://github.com/solisoft/solidb/commit/03250757b3a1916a34c3cf9d050333df00cf24b7))
* add mutation statistics to query execution responses; enhance dashboard and scripts manager components for improved user feedback and interaction ([29c7755](https://github.com/solisoft/solidb/commit/29c7755eebb0f5ed4a7fea8a25f7bb0b75ecf513))
* add nanoid and ulid packages, enhance documentation with new functions ([30fba35](https://github.com/solisoft/solidb/commit/30fba351339662c17bf5c88b83b0c87b53e7efaf))
* add NotIn operator and enhance query parsing ([02feeac](https://github.com/solisoft/solidb/commit/02feeac4265bd0e80432bc2118c6ae7db4f60165))
* add null coalescing operator (??) to enhance expression evaluation, including parsing, execution, and comprehensive test coverage for various scenarios ([2a37af7](https://github.com/solisoft/solidb/commit/2a37af7509b630931f35db734a868d281de70dae))
* add OperationNotSupported error variant; refactor collection index creation to accept vector; enhance connection pool to flush stream before authentication; update tests to include ScriptStats in router creation ([4acf8da](https://github.com/solisoft/solidb/commit/4acf8daa4f77f7f8db41f5e4607e0048699e020c))
* add quoting functionality in talks components, allowing users to reply to messages with context, and implement sound activation popup for enhanced user experience during conversations ([906e89a](https://github.com/solisoft/solidb/commit/906e89a49c2cafe752a529a055cbfb42e476edaf))
* add Rust Internals section to documentation ([7e1b17b](https://github.com/solisoft/solidb/commit/7e1b17ba53b40fb2055df4a09f9c6bd4f22095a9))
* add Satisfies token and quantifier expression parsing ([efb5e41](https://github.com/solisoft/solidb/commit/efb5e4170c869a7f545f175e31a2d647cec90596))
* add security audit workflow to CI pipeline ([7ba8be2](https://github.com/solisoft/solidb/commit/7ba8be25895a9823030edda466560711855c4c81))
* add session authentication middleware and require it for CRUD routes to enhance security ([d970bc9](https://github.com/solisoft/solidb/commit/d970bc957899c3421963810bfb233b693fa4050c))
* add slides functionality to docs controller and corresponding route; enhance security check in show method and improve code structure ([5df4fff](https://github.com/solisoft/solidb/commit/5df4fffbb63cbca718472dc3750aa6e747c24b88))
* add solidb scripts section to documentation ([191fc91](https://github.com/solisoft/solidb/commit/191fc911a14ef7e5f1cc5ba60dd14e9bb902ebb3))
* add SQL compatibility section to API documentation, detailing SQL query execution, translation to SDBQL, and supported SQL features ([89aefb1](https://github.com/solisoft/solidb/commit/89aefb1211fede4a826c4a39558e9494b5047f48))
* add support for Materialized Views in SDBQL ([6a1dabc](https://github.com/solisoft/solidb/commit/6a1dabcccdbc02e82acd9d9926fa20ee6e36ed93))
* add support for URL-encoded query parameters in authentication middleware; integrate serde_urlencoded for improved token handling and validation ([9bc1013](https://github.com/solisoft/solidb/commit/9bc101386514c27d74bb481ff78eb3cd9a3000ad))
* add transaction document operations and enhance routing in server, improving database interaction capabilities ([98e463f](https://github.com/solisoft/solidb/commit/98e463f9b34882ea120e3b1f1b022d204f1503ac))
* add UUIDs methods ([052414a](https://github.com/solisoft/solidb/commit/052414af368988014fea438d612118d39be77884))
* add vector quantization support for memory-efficient storage, including new API endpoints for quantization and dequantization, and update documentation to reflect changes in vector index statistics ([23909c5](https://github.com/solisoft/solidb/commit/23909c5b796f405d8aaf51df5666b996ada9a813))
* add year view event fetching and Belote game routes ([299da26](https://github.com/solisoft/solidb/commit/299da267020fc2ae5e9b36f0a861269497a76139))
* allow channel creation ([1a4fb6d](https://github.com/solisoft/solidb/commit/1a4fb6d2d5951c0500c71e097e0286aa7a2e4a03))
* allow screen sharing for audio calls ([617fa65](https://github.com/solisoft/solidb/commit/617fa65c319ecd6dab14cb0e18eb5b09c7442bbe))
* array functions ([6c9de72](https://github.com/solisoft/solidb/commit/6c9de72a490ef3c781c3cfb2c8a42ab892d60d38))
* async index build ([8dcd1a6](https://github.com/solisoft/solidb/commit/8dcd1a68100990fd7cc76556d00f9d194307bb3d))
* async index build ([b6d4d23](https://github.com/solisoft/solidb/commit/b6d4d2305b973efed26bd339e17b631461f19ad1))
* audio + video + screensharing ([a5ffc54](https://github.com/solisoft/solidb/commit/a5ffc5418de138aeaedc9e3608c4ea33a1d58f91))
* authentification ([91c49ea](https://github.com/solisoft/solidb/commit/91c49ea239cd498a3d5f9905329be44571d4300d))
* basic graph features ([bdfc790](https://github.com/solisoft/solidb/commit/bdfc79059dd5d20c0d53ce13efb6e449a7a7f963))
* better documentation + daemon mode ([935b5dd](https://github.com/solisoft/solidb/commit/935b5dde43263b2d3d2501232fb214eee0a8c9e9))
* blob storage ([e0103ae](https://github.com/solisoft/solidb/commit/e0103ae4d7d0e3781ddfed481765876e2dcb97d4))
* check sharding / replicas ([624a915](https://github.com/solisoft/solidb/commit/624a915cf926098327aaead7e4b628c49fb57f53))
* daemonize solidb-fuse ([4c08c42](https://github.com/solisoft/solidb/commit/4c08c42b43a4c4bf1409c81a19c0e0fbae99ba0a))
* debug solidb driver ([edead6f](https://github.com/solisoft/solidb/commit/edead6fee3029a597f11b89ccbeaa7fc817a706d))
* debug solidb driver ([6d1b804](https://github.com/solisoft/solidb/commit/6d1b80492c153580533c0eaec861da3eb1013a98))
* debug solidb driver ([d9b5521](https://github.com/solisoft/solidb/commit/d9b55212a9176f1705f35f3605431bdce2c1e671))
* debug solidb driver ([bbf4c52](https://github.com/solisoft/solidb/commit/bbf4c521d66aecc2fde305092a1d80d904cbcd71))
* debug solidb driver ([9267210](https://github.com/solisoft/solidb/commit/92672108a68610637c740ccab534739bb5f2664d))
* debug solidb driver ([8cacfc8](https://github.com/solisoft/solidb/commit/8cacfc8d53217c161cb5af594d29f76605348d37))
* debug solidb driver ([6fb9216](https://github.com/solisoft/solidb/commit/6fb92169fe7bf23dce9cfd45be8477b675acc08d))
* debug solidb driver ([39feffb](https://github.com/solisoft/solidb/commit/39feffbdf8642032fceaebb65aaf5b1c8fabd5fb))
* debug solidb driver ([ca465ed](https://github.com/solisoft/solidb/commit/ca465ed6549a77efa976379e87eba8b30b1891ca))
* debug time spent ([3ee7c1a](https://github.com/solisoft/solidb/commit/3ee7c1a8d40a2f5cbe0a8a5ad6a552591f8d868d))
* draft fuse ([66712cb](https://github.com/solisoft/solidb/commit/66712cbcdc5ec450549cb9b0009c048e5cd259d2))
* enhance API key management with roles and scoped databases; update handlers and UI components for improved user experience and functionality ([d6fb853](https://github.com/solisoft/solidb/commit/d6fb8538518a3e32e32a85dec8cf08ed5051a9ab))
* enhance batch insert functionality with atomic operations and validation ([30c3dc1](https://github.com/solisoft/solidb/commit/30c3dc1dce819e85bacc52a8d2ef8ef3342b4b3c))
* enhance benchmark scripts to include read operations for all clients, updating output formatting to display insert and read performance separately ([7ad4a35](https://github.com/solisoft/solidb/commit/7ad4a35c2565156086a54df6f50de73c3510d206))
* enhance benchmark setup by adding installation steps for Go, Python, Node.js, Ruby, and PHP dependencies, improving client readiness for testing ([2fad96c](https://github.com/solisoft/solidb/commit/2fad96cbc73de7a5fa5251cba4d4b093ed57251d))
* enhance billing dashboard with monthly revenue statistics ([690b362](https://github.com/solisoft/solidb/commit/690b362179780180b83d8d90eeb05331043201c0))
* enhance CLI capabilities and optimize Lua scripting engine ([33263d2](https://github.com/solisoft/solidb/commit/33263d290b1f17941afc17da451ca581e430f14a))
* enhance client libraries and documentation for multiple languages ([d43bd92](https://github.com/solisoft/solidb/commit/d43bd92a9a6a78cd6bc5d0f73b7d72a5df7f4608))
* enhance cursor store functionality and update API response handling ([338e746](https://github.com/solisoft/solidb/commit/338e7469fbe8c489d41c2e412c47a409ce996724))
* enhance documentation with advanced syntax and functions ([2ef421c](https://github.com/solisoft/solidb/commit/2ef421cdc6d6a8ff9ec6736a6f9efd56322378ca))
* enhance documentation with Columnar Index and related features ([f92a869](https://github.com/solisoft/solidb/commit/f92a8690ca097e57475ec61c3673043265401ec3))
* enhance documentation with Docker deployment instructions and API reference updates, including new sections for Docker usage and detailed API categories in the sidebar ([66c5eaa](https://github.com/solisoft/solidb/commit/66c5eaa40e74c3eb92b27a2691b04ee4129ca876))
* enhance error handling and response formatting in DbError ([f9ae94d](https://github.com/solisoft/solidb/commit/f9ae94d94c2ea8974dce312f27838c1e4daa1692))
* enhance graph data fetching and UI for multiple vertex collections ([12780c1](https://github.com/solisoft/solidb/commit/12780c170f3c218787fa8ecd3036957e4d37aaa4))
* enhance local stream attachment logic in talks components; implement retry mechanism for video element readiness and improve logging for debugging ([9764465](https://github.com/solisoft/solidb/commit/9764465aa31528c07a63fe1ce7a9947a481b1ff5))
* enhance login flow by adding redirect support and refactoring authentication checks across controllers ([696a363](https://github.com/solisoft/solidb/commit/696a363c0ba76cfb627bf2ddc6cd5da5a4f631a7))
* enhance Mailbox and Calendar features by adding sidebar calendar invites, improving user experience with updated UI elements and new query methods ([c20c918](https://github.com/solisoft/solidb/commit/c20c9181bc5cb2f996d6ae5c3ba871e52ae74132))
* enhance mobile responsiveness and UI components in talks application; refactor sidebar, header, and message handling for improved user experience; update API integration for WebSocket connections ([3c333b3](https://github.com/solisoft/solidb/commit/3c333b3b4b8841c849091d851366a66fb30cd11e))
* enhance PWA support by updating service worker for improved caching and offline functionality; modify manifest for better app integration and icon support; update favicon and meta tags in index.html.etlua ([c5b3d71](https://github.com/solisoft/solidb/commit/c5b3d7143959ada2812f9524e1b58fc625ecd8c8))
* enhance query execution by adding range expression handling in FOR clauses; improve index usage checks for collection-based queries ([bff29d0](https://github.com/solisoft/solidb/commit/bff29d04687693e34e2622a551a94a4264bbb48d))
* enhance SDBQL with logical OR operator and autocomplete functionality ([101a122](https://github.com/solisoft/solidb/commit/101a122b0e743d7bcbfe65b984cdffd20cab4c21))
* enhance service worker communication and version management; update service worker to version 19 and implement version messaging for improved client synchronization ([8448af8](https://github.com/solisoft/solidb/commit/8448af8a5187b1b8a2817cb72d8b39e3824403b1))
* enhance session management and UI interactions ([bed3810](https://github.com/solisoft/solidb/commit/bed3810717ef7305cd38f4599ec9443d1f43fd75))
* enhance solidb-client with HTTP transport support and version bump to 0.7.0 ([7dca436](https://github.com/solisoft/solidb/commit/7dca436d04fe5326844edf254b030f7c31787323))
* enhance SQL parser and translator to support qualified column names and aggregate aliases with LET variables; improve HAVING clause handling and update documentation for clarity ([9e07a10](https://github.com/solisoft/solidb/commit/9e07a10dc3b0aaca1d1ee0f184220a7fb613c2b2))
* enhance stream documentation with windowing details and comparison diagram ([1a66165](https://github.com/solisoft/solidb/commit/1a66165a7250de28d0aa331b67b6395764e9bcf5))
* enhance user experience by adding avatar color generation and initials extraction for senders in talks components, improving visual representation and personalization in conversations ([4a64ab5](https://github.com/solisoft/solidb/commit/4a64ab56f23f5278f4992223e67e21241d3d426d))
* enhance user experience by improving the getInitials function for sender names and refactoring participant avatar color generation in talks components ([0c89084](https://github.com/solisoft/solidb/commit/0c8908405050baa9cae5656653d860a5c1d1bc3f))
* enhance vector index management by adding upsert and delete handling, including batch persistence and rebuilding of indexes ([4c0540d](https://github.com/solisoft/solidb/commit/4c0540d428b20320597728951249f536766de0cc))
* enhance WebSocket connection in system monitor and talks components by implementing token retrieval and improving call handling features ([193fd53](https://github.com/solisoft/solidb/commit/193fd539c2f9738a99c074049dbdc5a625d8a3f3))
* enhance z-index management in talks components for improved overlay visibility; update CSS classes for better responsiveness and consistency across mobile and desktop views ([1237fc6](https://github.com/solisoft/solidb/commit/1237fc65d3fd4fd76dc94bc4821b87ddd30467a6))
* expand benchmark suite to include Ruby, PHP, and Elixir tests, enhancing performance evaluation across multiple languages ([6f8517e](https://github.com/solisoft/solidb/commit/6f8517e778bca0c2d2ad0eae9e7fcda0b91ca3cc))
* expose crypto & time functions to lua ([d7fb473](https://github.com/solisoft/solidb/commit/d7fb473bba4b4759a5210e75e9a358f35648d0bb))
* fix compilation warnings ([fd92654](https://github.com/solisoft/solidb/commit/fd92654fff1f4d4a0df608b7cb7cfea74fa4b851))
* fix query button ([700483c](https://github.com/solisoft/solidb/commit/700483c4bbaf948282fb6cbd669249108b03c885))
* fix scheme wss:: ([8098860](https://github.com/solisoft/solidb/commit/80988608d5154e3ded3892bfb4aef884996d72ce))
* github actions ([0f95637](https://github.com/solisoft/solidb/commit/0f956377eb70142430f2892582de04952cff1036))
* global livefeed ([8afe5a2](https://github.com/solisoft/solidb/commit/8afe5a21f7e538428ca139793f468f9803e09536))
* if a daemon is running when launching a new server it kill the old first ([32fd9bc](https://github.com/solisoft/solidb/commit/32fd9bce1ae0c70b3b7062ab834d9595bfd92860))
* implement agent update functionality with new API endpoint; enhance agent structure with default values and improve error handling in agent management ([b3492d7](https://github.com/solisoft/solidb/commit/b3492d79ad55b0de4c9b190c47c21bbb0e7ebe6e))
* implement Blob Rebalance Worker for cluster mode ([4aeb41e](https://github.com/solisoft/solidb/commit/4aeb41ec0f8fbc080d70921a6ae9a0b85b607c68))
* implement block management features in PagesController and Page model ([8f3628d](https://github.com/solisoft/solidb/commit/8f3628d58c09037f248de08827b638ab15c8733a))
* implement Bloom filter index support in columnar storage; enhance collection and query handling for probabilistic membership testing, update UI components for index management ([f39c424](https://github.com/solisoft/solidb/commit/f39c42497cbbfe5e22961e08e0786767c7a0a70d))
* implement bulk operations for SDBQL ([fa9f86e](https://github.com/solisoft/solidb/commit/fa9f86e0ac98a9fc18f1cb6708603ece8a5b4b51))
* implement collaborator management for repositories, including adding, removing, and searching collaborators, along with admin user management routes ([19fde3a](https://github.com/solisoft/solidb/commit/19fde3a94d2513ee66c90cf3bbab286abff39d29))
* implement document pruning and enhance cuckoo filter methods ([36481cf](https://github.com/solisoft/solidb/commit/36481cfdfff075d4c6b45604f016db49f8833a34))
* implement drag-and-drop file upload functionality in talks components, enhancing user experience by allowing users to easily add files to conversations ([ba732b0](https://github.com/solisoft/solidb/commit/ba732b054afd64975ddb80e3e49e85ecb2411e82))
* implement hybrid search functionality combining vector similarity and fulltext search, including new API endpoint and documentation updates ([cfce308](https://github.com/solisoft/solidb/commit/cfce30822e91464191d5ed0a8d8407bffa5365ac))
* implement interactive Lua REPL with session management; add REPL endpoint, session persistence, and UI components for enhanced user experience ([a52df3e](https://github.com/solisoft/solidb/commit/a52df3e9d0dce682a5e47d6bef97318a3a799dae))
* implement LiveQuery token management in talks components; enhance WebSocket connection logic to utilize cached tokens and improve error handling for token fetching ([cf0a855](https://github.com/solisoft/solidb/commit/cf0a855c8a4708c5f5a1df2c33c41cb0e6cac10c))
* implement lua solidb.fetch method ([aea69a1](https://github.com/solisoft/solidb/commit/aea69a1b4d85fe0d0ef6c93f31d3a1772c982c2b))
* implement lua solidb.fetch method ([d4e1523](https://github.com/solisoft/solidb/commit/d4e1523b46f3192a7b433a2b8d6a521bf22444b8))
* implement natural language feedback and history tracking ([0607961](https://github.com/solisoft/solidb/commit/060796194a42dbf616038ed2358725f6c763b010))
* implement new caching mechanism to improve data retrieval performance; update related tests and documentation for clarity and coverage ([1cd0dea](https://github.com/solisoft/solidb/commit/1cd0dea1610580ff39e6f58b3c8fb8862d3bfed3))
* implement offline-first synchronization for Rust client ([01fd3ee](https://github.com/solisoft/solidb/commit/01fd3eea5e8ab904ac3bfdc3a832eed355031ef8))
* implement optional field access and window functions, enhancing expression evaluation with new CASE expressions and comprehensive support for SQL-style operations ([69accee](https://github.com/solisoft/solidb/commit/69acceede6e509cc6d4bb79da5490d69305adf19))
* implement pagination support for query results; enhance performance and user experience in data retrieval and display ([5ccd046](https://github.com/solisoft/solidb/commit/5ccd046c7e33ab7ef9ac2489314f89c2dfc42c69))
* implement pinning functionality for remote peers in talks-calls component, allowing users to pin up to two peers for better visibility during calls ([8e0b8e7](https://github.com/solisoft/solidb/commit/8e0b8e7761e6d1d2ba3b5c3cbedd80e6de887c92))
* implement pipeline operator and null coalescing functionality, enhancing expression evaluation with support for lambda expressions and improved parsing, along with comprehensive test coverage ([4913493](https://github.com/solisoft/solidb/commit/4913493be8760c0df7642efa8a88c74525a32df3))
* implement role and user management API handlers; enhance authorization service with permission checks and update routes for user role assignments ([06dcbab](https://github.com/solisoft/solidb/commit/06dcbab2f1d562e0f65cd79344f950983cea6c0a))
* implement schema validation caching in Collection ([7f1285c](https://github.com/solisoft/solidb/commit/7f1285cde6ec26aa245405355f41a4897202eb5c))
* implement serialization for DbError and enhance DriverHandler functionality ([c3a4a02](https://github.com/solisoft/solidb/commit/c3a4a0248b974b1354b42391fcb7a5fe66f6e10f))
* implement single-line comment support in lexer, enhancing SDBQL syntax with new comment handling and comprehensive test cases for various comment scenarios ([977504f](https://github.com/solisoft/solidb/commit/977504f2c699d6fa6801ebb450fdd168af1d95c3))
* implement slow query logging and natural language query support ([cfe8d9f](https://github.com/solisoft/solidb/commit/cfe8d9f6f381c42e521d799ebd556d5086ca9ba3))
* implement sorting for remote peers in talks components; enhance performance by caching sorted peers and updating expression attributes for consistency ([2a559cc](https://github.com/solisoft/solidb/commit/2a559ccf8e3b72b8a716e9e2596ba8657ab77f9c))
* implement threaded messaging functionality in talks components, allowing users to open, reply to, and manage message threads, enhancing conversation organization and user experience ([ab5f96c](https://github.com/solisoft/solidb/commit/ab5f96cb26f3b9b7fdf01c2362b26bffae48c094))
* implement TIME_BUCKET function for timestamp bucketing and add prune_collection API for managing time-series collections; enhance UI components for time-series collection support ([597133c](https://github.com/solisoft/solidb/commit/597133c4693c10c6208084cc040dfa061511221c))
* implement triggers functionality and associated routes ([110a4b0](https://github.com/solisoft/solidb/commit/110a4b083f08553fd45baedbe3562db02f487e3c))
* implement TTL expiry index and enhance atomic document/index operations ([31ddfd8](https://github.com/solisoft/solidb/commit/31ddfd8cdcbf322f349bc0a78509afd1985cb7f9))
* implement UPSERT functionality in query language; add support for bitwise operators and enhance parser and lexer for new syntax; update documentation and examples for clarity ([7975df8](https://github.com/solisoft/solidb/commit/7975df82ef3208c44a8b6bfa4a15f151ba40c50e))
* implement vector index functionality, including creation, listing, deletion, and searching of vector indexes, along with support for various distance metrics and vector normalization functions ([128c26f](https://github.com/solisoft/solidb/commit/128c26ff770f82ba4ac297a5049c9d94ecdc8d89))
* implement window close hangup and improve participant management in talks components, ensuring proper cleanup of peer connections and enhancing user experience during calls ([9683ee7](https://github.com/solisoft/solidb/commit/9683ee7219cab2d73ea8667fa08a22f1535915ec))
* improve bulk import on single node ([900c04f](https://github.com/solisoft/solidb/commit/900c04fbbb649f8ee97367c3994a10e627c713a5))
* improve cluster stats ([cfb9c34](https://github.com/solisoft/solidb/commit/cfb9c343c332fc57ca216031627fdd7012ff739e))
* improve endpoints for transatcions ([55f55fd](https://github.com/solisoft/solidb/commit/55f55fdec08052c738f8a08aaf2f6b26702aa413))
* improve import/export feature ([ffe427a](https://github.com/solisoft/solidb/commit/ffe427aa8dff9d030a85aec23c171e8a24518d8f))
* improve import/export feature ([7da543c](https://github.com/solisoft/solidb/commit/7da543c2c0292a52bd873a8dfad287b54bd34c3d))
* improve index performances ([db7699f](https://github.com/solisoft/solidb/commit/db7699f55627d64a9194963dc38369caf217cecc))
* improve security issues ([61140fe](https://github.com/solisoft/solidb/commit/61140fe816f6387d6910873101519b385a8739ce))
* improve security issues ([69ff125](https://github.com/solisoft/solidb/commit/69ff12566af2b3d1e87958ff2a642c264195be92))
* improve streams documentation ([715b291](https://github.com/solisoft/solidb/commit/715b291ac2643478abab29da0b81e93e5b66d769))
* improve talks login ([d246adc](https://github.com/solisoft/solidb/commit/d246adcf0f3d01fe66bda7092c5a1f1ba3625844))
* improve talks login page ([26b858f](https://github.com/solisoft/solidb/commit/26b858f1ecfca1e2187882d9a04454800ade5acb))
* improve talks login page ([ee7c6d3](https://github.com/solisoft/solidb/commit/ee7c6d3547e4b9913a583cd9b006b432466ccaab))
* improve talks login page ([d446c1c](https://github.com/solisoft/solidb/commit/d446c1c7d41a28bbf72cbe6f4f4b4852ba13849c))
* improve tooling page ([eb11ec6](https://github.com/solisoft/solidb/commit/eb11ec623383ca7f6b0d7c148e871b8262d17fcd))
* improve tooling page ([c85ab0e](https://github.com/solisoft/solidb/commit/c85ab0ebf7d3cc690e1f2f2de3cc80c6a6bb0f96))
* improve tooling page ([a8c238c](https://github.com/solisoft/solidb/commit/a8c238c2f4b33a1a1f983c3cb61cfa96cbff89b3))
* improve UI ([9b38660](https://github.com/solisoft/solidb/commit/9b3866059e2a2cacbec58a6c3abd91918cbfac8f))
* integrate channel management for WebSocket support ([b73d4e1](https://github.com/solisoft/solidb/commit/b73d4e1657d3948db7bc1c39ecd7d61b16f010d3))
* integrate MessagePack support for improved performance and add native driver protocol for enhanced data handling ([2420e06](https://github.com/solisoft/solidb/commit/2420e065e3026d3a45f2e439e1c0bc3726e7cdd1))
* integrate Prometheus metrics support, adding a new metrics endpoint and updating documentation to include available metrics and configuration examples ([24457bc](https://github.com/solisoft/solidb/commit/24457bc624ed5c6f16f36b03d6d65e81d6d9a081))
* integrate sdbql-core for local query execution in Rust client ([3774480](https://github.com/solisoft/solidb/commit/3774480183dd9d792c8617e60e6b1a5c24f8313b))
* integrate stream management into scripting engine and enhance documentation ([053ee99](https://github.com/solisoft/solidb/commit/053ee9945fa67b12001de4ca7d30781bafedd2b9))
* introduce AI features including contribution management routes, AI client integration in multiple languages, and enhancements to the dashboard for improved user interaction with AI capabilities ([67d5a4e](https://github.com/solisoft/solidb/commit/67d5a4e1cbb91596445b3f543793609cc0a8d251))
* introduce ArraySpreadAccess for enhanced array handling, allowing extraction of fields from all elements and supporting nested access in queries ([f7f60f9](https://github.com/solisoft/solidb/commit/f7f60f918a22ffd9188ed1e14b2319fcb54c0f31))
* introduce columnar storage support with new routes and UI components; enhance collection management and documentation for improved user experience ([ada38f3](https://github.com/solisoft/solidb/commit/ada38f3de8132bfb48ae5c8b4b3eb7e00d7b212f))
* introduce phonetic algorithms for enhanced name matching ([0e99675](https://github.com/solisoft/solidb/commit/0e99675181c820841f3b1227a86b95b40875ebd7))
* introduce service management and enhance script handling ([706b8ac](https://github.com/solisoft/solidb/commit/706b8ac685b31e5b3232e2f44464c9073034da7d))
* introduce stream processing capabilities with CREATE STREAM and WINDOW clauses, enhancing query syntax and execution in SDBQL ([705b282](https://github.com/solisoft/solidb/commit/705b2825bd09a8a19f0c62b1ed51f085b5e4e665))
* introduce template strings for cleaner string interpolation, enhancing expression evaluation with new syntax for dynamic content generation ([b24d76e](https://github.com/solisoft/solidb/commit/b24d76eab26a7c6e4335f17b49c155b3031215c8))
* keyfile auth for cluster ([22868d5](https://github.com/solisoft/solidb/commit/22868d57f607412d9679d705e273dd7007e8e354))
* keyfile auth for cluster ([9651ac1](https://github.com/solisoft/solidb/commit/9651ac1fc6ee8302ad6c675604b7f047bc98f334))
* lazy initialize AudioContext in talks components to optimize performance; update expression attributes for improved consistency across components ([83d5ec8](https://github.com/solisoft/solidb/commit/83d5ec81b8ef26e6dcca160ff59fa33acfa4e2b4))
* licence ([5995422](https://github.com/solisoft/solidb/commit/5995422fd77434ccec0cc5b484f23ad66275e5fb))
* live feed view update ([0002463](https://github.com/solisoft/solidb/commit/0002463eeff8e224bb7ea27fced233cde1ad8d44))
* live query ([f1ebcea](https://github.com/solisoft/solidb/commit/f1ebceaf7ef527c5cb5208213404abee762e104f))
* live query: enhance WebSocket connection by implementing token retrieval via authenticatedFetch ([b8ddffd](https://github.com/solisoft/solidb/commit/b8ddffdd99b936308de00dd56e53739124d9d30a))
* lua scripting ([f44d76d](https://github.com/solisoft/solidb/commit/f44d76d98d949434b80e181ea0c28c8629b8b189))
* lua scripts supports transactions ([0f82a3f](https://github.com/solisoft/solidb/commit/0f82a3fb1fc5c2546a449419c98c25dd5bc5ead9))
* master&lt;-&gt;master cluster mode ([dfb7a5c](https://github.com/solisoft/solidb/commit/dfb7a5c0315ca3482a36bee2c468cfedc988ea89))
* ms precision for jobs ([5f7099d](https://github.com/solisoft/solidb/commit/5f7099ddd670c6b8090b314ae57e534ed24f6606))
* multi-database ([1d062bc](https://github.com/solisoft/solidb/commit/1d062bc275a62e2ddc1c50590843fdd02e1e6649))
* multi-upload ([cd60b53](https://github.com/solisoft/solidb/commit/cd60b537204054d60dc268852704a3421bc870fb))
* new AQL methods ([ec64455](https://github.com/solisoft/solidb/commit/ec64455a7a8500df2a6d4a8bd75414ad1bdcb3df))
* new coumound indexes + doc ([d6e86fa](https://github.com/solisoft/solidb/commit/d6e86fa54c9691df4d19f12efa81ebe49a24748c))
* new coumound indexes + doc ([5aece57](https://github.com/solisoft/solidb/commit/5aece57227f90de48fb53cb55975b12d0812f942))
* optimize bulk import ([5049e12](https://github.com/solisoft/solidb/commit/5049e12c966192dc8ea3d1821ef5ba2bbb32ad99))
* queues & jobs ([a58024e](https://github.com/solisoft/solidb/commit/a58024eef07ca4b9c211ea643ec85611ff51086c))
* refactor benchmark suite to use async operations with SoliDBClient, enhancing performance and database interaction ([da1ffa8](https://github.com/solisoft/solidb/commit/da1ffa82c47fded23e02711747c58b7a1dc33719))
* refactor CRUD data editing forms to unify field and relation handling, enhancing structure management and user experience ([ed792ed](https://github.com/solisoft/solidb/commit/ed792ed33ed2887e06550af71d465b7c2e0cf98e))
* refactor MailboxController to improve message handling and user experience, including enhanced folder management and message operations ([62eea34](https://github.com/solisoft/solidb/commit/62eea3494f1c4526f05714f7f9d8e442c6f46951))
* refactor talks components to utilize getLocalStream method for local stream management; update expression attributes for improved consistency and functionality across components ([c7ddd48](https://github.com/solisoft/solidb/commit/c7ddd4898ff052ed324c12a3d8a0bcebf50f7f5d))
* refactoring cluster replication & sharding ([1f5e41a](https://github.com/solisoft/solidb/commit/1f5e41aac956d0fc245158f849b61e15d9f2d9f4))
* remove col:all() ([0b22e03](https://github.com/solisoft/solidb/commit/0b22e0326b67fb04ad5498809459e792249984e2))
* remove debug messages ([cc8aaa2](https://github.com/solisoft/solidb/commit/cc8aaa23cb4ed5c310b09627b0bd4040617a931e))
* remove debug panel and helper functions from talks components; update expression attributes for improved consistency and functionality across components ([24a6d39](https://github.com/solisoft/solidb/commit/24a6d394b3d5724a5f7a5894f4945c60c089cc58))
* remove debug time spent ([ea5b0ed](https://github.com/solisoft/solidb/commit/ea5b0ed752ab9aa3097b4d19799c804521cdf58d))
* remove deprecated components from the app, including cluster dashboard, cluster table, and various modals, to streamline the codebase and improve maintainability ([137cd72](https://github.com/solisoft/solidb/commit/137cd728c46ea868da66d740dc0c4813cf5a6846))
* remove deprecated files and components from the project; streamline codebase for improved maintainability and performance ([4199d84](https://github.com/solisoft/solidb/commit/4199d849dd0bec997e2ec630bb26314162da62c9))
* remove useless icons in editor toolbar ([e784159](https://github.com/solisoft/solidb/commit/e7841593f8e157566e1d93bd0cee886f2b5326fc))
* REPL, VSCODE plugin, improvement for query editor ([55348e7](https://github.com/solisoft/solidb/commit/55348e7cf5c1e0a4164beb2378fc2b28b6660982))
* request notification permission for DMs and mentions in talks components; enhance user experience by delaying permission request to avoid overwhelming users ([93e657c](https://github.com/solisoft/solidb/commit/93e657ca3085f08df51b73ecad6f28400890befd))
* scripting: add logging functionality for Lua scripts with a dedicated logs view in the UI ([a6eea75](https://github.com/solisoft/solidb/commit/a6eea75a718b3b94fe8ceeadf5c132bcaeee4835))
* scripting: implement runtime statistics tracking for scripts and WebSocket connections ([b511ce4](https://github.com/solisoft/solidb/commit/b511ce41fe009fcdeac3c930fca906539e3aa490))
* sdbql: add modulus and exponentiation binary operators with error handling for non-numeric values ([984b505](https://github.com/solisoft/solidb/commit/984b5051b4a1d27c2f62e6297f1f3133e6328c39))
* sdbql: add new binary operators (LIKE, REGEX) and hashing functions (MD5, SHA256) with enhanced query capabilities ([19957d5](https://github.com/solisoft/solidb/commit/19957d5e0e6516b82f898fa37508bc677923ee20))
* sharding + replicas ([8d11232](https://github.com/solisoft/solidb/commit/8d1123248b5905e5e83e6dde23777db8a27e0848))
* solidb client for luaonbeans ([a9f4db4](https://github.com/solisoft/solidb/commit/a9f4db464558a58442546b7413df6de9873c3e54))
* solidb-fuse doc ([9feedcb](https://github.com/solisoft/solidb/commit/9feedcbba7955667370c90d9c466c062329a3269))
* sort optimizations ([57a6b50](https://github.com/solisoft/solidb/commit/57a6b50fd3e45bd9e0b4a0c8c278a496540c2e4f))
* string.regex* new methods ([763ad6b](https://github.com/solisoft/solidb/commit/763ad6b6e75b65ab9a28f0b4b2eefec436a406b9))
* talks : update status ([94cf51f](https://github.com/solisoft/solidb/commit/94cf51f921907c147ceeadcb9d564d21ecffef6d))
* talks basics ([b7a3c56](https://github.com/solisoft/solidb/commit/b7a3c56a8857a44b5d21c54994d0376d3e935aa5))
* talks: add favourites + keep WS opened ([ed908d2](https://github.com/solisoft/solidb/commit/ed908d2abc4aceadc183a51ff6291fdccd0daa6c))
* talks: enhance environment variable retrieval for DB_HOST with fallback support ([188acf4](https://github.com/solisoft/solidb/commit/188acf48b66d56df87b6c7efaa2bfff4f5c786ed))
* talks: fix db_host ([4d43330](https://github.com/solisoft/solidb/commit/4d4333014fab852a5f94505379d22b6f401281b9))
* talks: implement search functionality with fulltext indexing ([7295d97](https://github.com/solisoft/solidb/commit/7295d97e446b45edadda1e36e56caf9e8999f925))
* talks: improve UI ([05098d9](https://github.com/solisoft/solidb/commit/05098d9c42ce7ca6d97e7388bb0414fd15e73d57))
* talks: make frontend code more modular ([7eb0260](https://github.com/solisoft/solidb/commit/7eb02607119dd48eafa17540f8f4afc69f1fcfa9))
* talks: make frontend code more modular ([1453728](https://github.com/solisoft/solidb/commit/1453728d81ab03f41d8d5696dfafb554f89bcf54))
* talks: make frontend code more modular ([a460aae](https://github.com/solisoft/solidb/commit/a460aae13c396c64a15ffbd6eec81582c333623f))
* talks: private rooms ([a2ccf5f](https://github.com/solisoft/solidb/commit/a2ccf5fd7bea04998724581dfddad12547d142aa))
* talks: update service worker ([ffe1b91](https://github.com/solisoft/solidb/commit/ffe1b911f2e1eb2174214843394e1d4cbbd0eade))
* ternary + typename methods ([5634f60](https://github.com/solisoft/solidb/commit/5634f60f304da3f908bf5d63f82eb92b1310e8b1))
* update benchmark script to increase worker count to 16 for improved parallel testing, add Rust and JS benchmarks, and adjust output formatting for clarity ([f474050](https://github.com/solisoft/solidb/commit/f47405030086661efdde1b9aa717c4a62a5f28b4))
* update benchmark scripts to use environment variables for configuration, add parallel benchmarking for Python and Go, and enhance error handling across all client implementations ([d50f578](https://github.com/solisoft/solidb/commit/d50f5781c489d51099d06f825e168a05d2607d95))
* update dependencies and enhance CLI with TUI support ([8a4602b](https://github.com/solisoft/solidb/commit/8a4602bee8f5ccda37f8c03d02483746b49b88e4))
* update dependencies and improve CI configuration ([678404a](https://github.com/solisoft/solidb/commit/678404a738934d90baf707cf1f7f799c242320c3))
* update dependencies and improve index handling with batch operations ([83b8842](https://github.com/solisoft/solidb/commit/83b88420f8b9812f1dc58764b6864f76db79806c))
* update documentation with new API reference for common endpoints and JWT/API key authentication details, and add Kubernetes deployment instructions for single-node and cluster setups ([3f81b9f](https://github.com/solisoft/solidb/commit/3f81b9fb2818a69e0393e84f86a574b04fd4c5b2))
* update number of shards per collection ([d579941](https://github.com/solisoft/solidb/commit/d57994183bd22cc2751a5586e3091d6a87255f76))
* update SDBQL documentation and add Gemini option to dashboard ([ba7537d](https://github.com/solisoft/solidb/commit/ba7537debabe4a23b2c4c7f4bd2f7764bd805742))
* update service worker to version 13; simplify fetch event handling and improve caching strategy for static assets ([84d464e](https://github.com/solisoft/solidb/commit/84d464e63b38dd20433e0adf2ebe8f6ccee2c309))
* update service worker to version 9 for improved caching strategy; ensure responses are cloned before caching to prevent potential issues ([8b370bc](https://github.com/solisoft/solidb/commit/8b370bcd265a5bac3df81f18c72064b5cd3619b8))
* update solidb and solidb-client versions, add API key authentication ([4aa9184](https://github.com/solisoft/solidb/commit/4aa91849e359a2087e2b0fe100edf3c42a9519bf))
* update talks components to include local stream support and enhance expression attributes for improved functionality; increment service worker version for better caching strategy ([df826b1](https://github.com/solisoft/solidb/commit/df826b1066ddba47e7da24b20b75933dbbc9e68c))
* use websockets to refresh cluster status ([4ab6f81](https://github.com/solisoft/solidb/commit/4ab6f815d422b4596ab381602664b76be7d05be7))
* websocket support for live changefeeds ([99f8ca0](https://github.com/solisoft/solidb/commit/99f8ca0e7823c4a85fb7ad14aea9bd14ffa98285))


### Bug Fixes

* adjust positioning in talks-calls component for better UI alignment; update architecture documentation with new metrics and built-in functions reference; enhance CSS properties for consistency ([47888f1](https://github.com/solisoft/solidb/commit/47888f166cb081cc0c650bdaf154acbebba1fced))
* admin UI duplicated buttons ([f2f9382](https://github.com/solisoft/solidb/commit/f2f9382d1c823c77a3a5b9abe7e1ab1974076873))
* cargo fmt ([08a1ca6](https://github.com/solisoft/solidb/commit/08a1ca6067df2572b2be0524ec11bb369196376a))
* cli tools needs auth ([68f0e9e](https://github.com/solisoft/solidb/commit/68f0e9e40150a927198b9ca4b4eb5e813d9851eb))
* cli tools needs auth - test ([f607290](https://github.com/solisoft/solidb/commit/f607290a450a0b8afb5ff3c5a899d3ec47733d80))
* cluster sync ([53c46d4](https://github.com/solisoft/solidb/commit/53c46d4007ceda541c01caf7d5d22e3e5ee98fe5))
* clustering check integrity ([42fd7a7](https://github.com/solisoft/solidb/commit/42fd7a7615257f57b441c1729011b116b7501db9))
* clustering check integrity &gt; DEBUG ([7c99195](https://github.com/solisoft/solidb/commit/7c9919588411b8fe8a1a5dafff790eb14bb3cd21))
* clustering check integrity &gt; DEBUG ([07da359](https://github.com/solisoft/solidb/commit/07da359e96a820262792e7709ecce58e4c1276c6))
* clustering check integrity &gt; DEBUG ([904675d](https://github.com/solisoft/solidb/commit/904675dff6da594875baf88ea1509db6addc3941))
* clustering issue ([2b78d4d](https://github.com/solisoft/solidb/commit/2b78d4d6ffbdee47353156fa0c00baf1040f9d95))
* clustering sync &gt; DEBUG ([66f4af4](https://github.com/solisoft/solidb/commit/66f4af448fb5b2c523a7b15fb547951940c6919a))
* clustering sync &gt; DEBUG ([2e117d5](https://github.com/solisoft/solidb/commit/2e117d5a48f26469972f4105254ba5bd3390cfb9))
* clustering sync &gt; DEBUG ([4b41b11](https://github.com/solisoft/solidb/commit/4b41b117aa0ef613b91301ffd3dcfcd1f3531c41))
* conflict ([513783d](https://github.com/solisoft/solidb/commit/513783d4232fb0681205d8e396fd6ff7bfdda337))
* display ms spent on jobs ([6af6921](https://github.com/solisoft/solidb/commit/6af692188f0ee749efa7cc1dc9e723afcf150c96))
* failing specs ([8a7efa9](https://github.com/solisoft/solidb/commit/8a7efa9e34ec0498007321c85a39ea03a498bcdb))
* fix cpu usage ([a479d0f](https://github.com/solisoft/solidb/commit/a479d0f5255e300ddf327bce31609aa967c0030c))
* fix cpu usage + indexes missing bearer ([4600753](https://github.com/solisoft/solidb/commit/4600753fb30cb57ad1ec11de12dd5f4cede30956))
* fuse is optional ([4362ea3](https://github.com/solisoft/solidb/commit/4362ea3c05e15ea1b9673ecab88dc5eccb4a1e01))
* fuse more verbose ([02a957b](https://github.com/solisoft/solidb/commit/02a957b2c64c926e586ac7a37cdd4655756ca1a6))
* fuse more verbose ([0d017c5](https://github.com/solisoft/solidb/commit/0d017c5a7a29972631f14f3ca1c88586c1a09d54))
* github actions (failing for now) ([8864e29](https://github.com/solisoft/solidb/commit/8864e29d86e4cb0ca3e58a4d126b6db51b2c7e52))
* improve sharding performances ([bb50871](https://github.com/solisoft/solidb/commit/bb5087191fdbe9f2145bd2d6d8717a2df36d1789))
* layouts.css ([50d929a](https://github.com/solisoft/solidb/commit/50d929a96e4579e95b50b36f5ded5a45a8fc4a02))
* readme install section ([b010db7](https://github.com/solisoft/solidb/commit/b010db7d1dabc62bffa58c90303fedfc1714f911))
* remove orphaned .db lines causing syntax error ([a31ff2e](https://github.com/solisoft/solidb/commit/a31ff2ebb0056a7cf7402e3162e6abdb6d4f2afb))
* restore csv file ([00b9d3b](https://github.com/solisoft/solidb/commit/00b9d3b3f84e0f615ed069559d22e95ef68a72ac))
* rmove custom jwt support ([f1df794](https://github.com/solisoft/solidb/commit/f1df794eea5a258eae1b81c6bc49058db3f1da23))
* sharding &gt; better compute node managnement ([a8567d7](https://github.com/solisoft/solidb/commit/a8567d72e89cbf2bab46f176c8af92dcf3ca577c))
* sharding issue debug ([81fd9f4](https://github.com/solisoft/solidb/commit/81fd9f449a8d4897227650e065cb399c4835a32b))
* sharding issue debug ([8370689](https://github.com/solisoft/solidb/commit/837068937933498ae8467ecef08a8887b608874b))
* sharding issue debug ([1196812](https://github.com/solisoft/solidb/commit/1196812b4200ad7b6e9383b09e4f9bd3226fdd90))
* sharding issue debug ([5534041](https://github.com/solisoft/solidb/commit/55340414f8125f1b5c370fd0266a2e8eab6ff538))
* sharding issue debug ([0fb1f12](https://github.com/solisoft/solidb/commit/0fb1f127e1829a8693c82dc4ef1ffaef2e6ce7d3))
* sharding issue debug ([26cb749](https://github.com/solisoft/solidb/commit/26cb74928452b7263b0af5c3b927582ef1c1e0b5))
* sharding issue debug ([ca93f87](https://github.com/solisoft/solidb/commit/ca93f8731bb88cf478056dc64582d033f64c5cb1))
* sorting improvement ([39edfa4](https://github.com/solisoft/solidb/commit/39edfa400dbc96c4275a3666105938f79a9f370e))
* sorting improvement ([da947f4](https://github.com/solisoft/solidb/commit/da947f453579acea3fc17198fc4bfe3c625b932e))
* sorting improvement - step 3 ([9928c63](https://github.com/solisoft/solidb/commit/9928c63db9d925008d3989a5b6ccca5f352dad5b))
* streamline slow queries table rendering and time classification ([5cc8fa9](https://github.com/solisoft/solidb/commit/5cc8fa9f1b512a3c14f678aad6328d91fa23e18e))
* talks: group calls (beta) + emoji reactions fixes ([65de1de](https://github.com/solisoft/solidb/commit/65de1dec25c13e9e314510a6d71c28b2192d4e76))
* toml file ([8dba11a](https://github.com/solisoft/solidb/commit/8dba11a389ef69127834da9bf60a1e6f9026b10c))
* unmount folder properly ([ca0b77c](https://github.com/solisoft/solidb/commit/ca0b77c2561bb4beda75f426baf97dea7457e847))
* update benchmark client configurations to use port 9998 and change authentication credentials for improved security and consistency across clients ([09cf4a3](https://github.com/solisoft/solidb/commit/09cf4a36d282f08f039a9f0cbe9aced6e78d906d))
* update benchmark results for all clients in clients.etlua to reflect new performance metrics, ensuring accuracy in sequential, read, and parallel operations ([9765063](https://github.com/solisoft/solidb/commit/9765063de3629c503f5ccdd49f33babaf00fe80a))
* update billing queries to handle missing owner_key ([2570aac](https://github.com/solisoft/solidb/commit/2570aac7ca8690fc6c64e190fd8de64d5f5fc05d))
* update CORS ([5bcfb45](https://github.com/solisoft/solidb/commit/5bcfb45c77e1818a4cad3e9adf0b95bc7ddc6f9f))
* update header styling in documentation layout for improved visibility and aesthetics ([bfd904e](https://github.com/solisoft/solidb/commit/bfd904effa32799e6e98946635afe9ef65784ef8))
* update prune command handling in DriverHandler ([4884a26](https://github.com/solisoft/solidb/commit/4884a2683fe8a98b19b9819d4608e23dad1ee57d))
* work on clustering issus ... wip ([f9b60f4](https://github.com/solisoft/solidb/commit/f9b60f4c879bddc9ecf9b839c0d2b13e19969cca))
