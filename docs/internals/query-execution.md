# Query Execution, Fast Paths & Graph Traversals

## Query Language (SDBQL)

ArangoDB-inspired syntax supporting:
- FOR/FILTER/SORT/LIMIT/RETURN clauses
- JOIN/LEFT JOIN operations
- UPSERT/INSERT/UPDATE/REMOVE operations
- 60+ built-in functions
- Graph traversal and aggregations
- Indexes: hash, persistent, geo, fulltext

Example:
```sdbql
FOR doc IN users
  FILTER doc.age > 25
  SORT doc.age DESC
  LIMIT 10
  RETURN {name: doc.name, age: doc.age}
```

## Scan projection by path (3.6.2)

A scan whose query reads its loop variable only through field accesses
decodes only those fields (`projection::scan_projection`). Since 3.6.2 it
also follows them into objects: `d.listing.sort_identifier` decodes
`sort_identifier` of `listing`, not all of `listing` (`projection::scan_paths`,
`raw_rows::PathTree`). Measured by `benchmarks/scan_fields.py`, 40,000
documents of about 1 KB: three fields 117 → 71 ms, a row of twelve 292 →
178 ms.

- The paths are a second projection, recorded next to the first under the
  `ForClause` address + 2 and read only where documents are decoded
  (`scan_decode_projection_for`: the block scan, the plain scan). Columnar
  reads, the hash probe and the sorted index walks keep the top-level names:
  they read columns by name. The steps of a path are joined by
  `raw_rows::PATH_SEP` (U+001F); a query naming a field that holds it is not
  projected by path.
- A projected object holds only the members read, and the members missing
  from the stored object are missing from it; a value that is not an object
  (null, a string, an array) is decoded whole. Any read of the object
  itself (`d.listing`, `LENGTH(d.listing)`, `d.listing[@k]`) reads it whole.
  A step holding a dot ends the path before it, the parent read whole, since
  `get_field_ref` reads `a["x.y"]` as the key or as the path.
- A LET that names a path (`LET f = d.listing`, `LET f = d.listing ?? {}`)
  is an alias: `f.kind` reads `listing.kind`. `??` keeps its left side
  unless it is null, and a projected object is null exactly when the stored
  one is. The LET still runs: an alias never read is evaluated on a document
  that lacks what it names, which nothing can see. A LET that rebinds the
  name ends the alias.
- `tests/sdbql/nested_projection_tests.rs` runs each shape as written and
  with the document read whole (`LET d = w`), over documents whose objects
  are missing, null, strings, arrays or empty.

What is left of the twelve-field row is the evaluator's: about 130 ns per
field of a returned object (the value copied, the key allocated, the map
insert), and a LET that reads the document costs 0.3 to 0.6 µs a row
whether its clauses run row by row or clause by clause (measured: running
them as each document is read changed nothing).

## Raw rows: driver reads that never decode (2.0.5)

`FOR v IN c [FILTER v.f == x] [LIMIT …] RETURN v | v.f | {k: v.f, …}` over a
plain local collection (the FILTER only when a single-field index on `f`
serves it), sent over the driver with the query cache off, is answered by
copying the stored MessagePack bytes into the response
(`sdbql/executor/execution/raw_scan.rs` plans it, `storage/raw_rows.rs` writes
the rows, `Response::RawRows` carries them). The output must stay
byte-identical to decoding and re-encoding, which tests check — so a change to
the stored document format (`serializer.rs`: `StoredDocRef` is read by hand)
or to what `Document::to_value` returns (system fields, timestamp form) has to
be made in `raw_rows` too. Anything the planner does not recognise, and any
guard it cannot clear (row policy, search view, columnar, sharded, row
ceiling), falls back to the ordinary executor.

Since 2.8.0 two more shapes take that path:
- **An index-ordered read** (`FILTER … SORT v.f LIMIT n RETURN v | v.f | {…}`, the `index_sort` walk). Each candidate is checked against the FILTER on its stored bytes when the FILTER compiles to the typed predicates of `typed_scan.rs` (`TypedFilters`: fields compared with constants or bind variables, AND / OR / NOT, IN), else on a decode of only the fields it reads (`raw_rows::project`), then copied.
- **An index equality naming at most 64 documents.** It is answered on the connection's async worker instead of the blocking pool (`driver/handlers/query.rs`, `execute_raw_msgpack_small`); the index is read first to decide.

A whole document (`RETURN v`) is copied as runs of its stored map entries,
the system fields written where they sort (`raw_rows::write_whole_in_runs`),
when its keys are UTF-8, strictly increasing and behind their shortest string
header — what every writer stores; any other document is written entry by
entry. The per-row LETs of an index-ordered read (`index_sort.rs`,
`sorted_rows_out`) fetch a `LET v = DOCUMENT(id)` that the rest of the row
reads only as `v.field` with just those fields decoded
(`Collection::get_value_projected`), except where a row policy needs the whole
document.

## Raw writes: driver writes that never decode (2.9.0)

The write-side twin. A driver `insert`, `bulk_insert` or `update` with
`merge: true` is stored straight from the client's MessagePack:
`storage/raw_write.rs` transcodes each document into its stored form
(`canonical_document`) and decodes only the fields an index reads
(`indexed_view`), `storage/collection/raw_insert.rs` writes it, and the reply
is written from the stored bytes (`raw_rows`). The stored bytes, index entries,
replies, events and errors must stay identical to the decoded path's, which
tests check (`raw_write`, the fuzzed `codec` tests, `driver/handlers/document.rs`)
— so the transcoder must take exactly what the driver's direct decoder
(`codec.rs`, `frame::value`) takes and write what `write_msgpack` writes for
the decoded value. A change to either, to the stored format, to
`Document::with_key`/`update` (keys, revisions, timestamps, system fields) or
to what `insert`/`merge_update` check has to be made there too. Collections
whose writes need a decoded document — neither a plain `document` nor a
`timeseries` collection, a schema, versioning, a vector index — an active
replication log, and any document it refuses go the decoded way
(`Collection::raw_write_ready`, `document::prepare_raw`). A `timeseries`
collection takes the raw path for inserts only: its update is sent the
decoded way, which refuses it (`Collection::refuses_updates`). A document
that arrives without a key gets a UUIDv7 made in `raw_insert::document_key`,
and the write does not look for a stored document under it; a new way to
give a document a key that a client could have chosen must not report it as
made here.

## The parse cache & index counts

`/cursor` and the driver look a query's text up in `sdbql/prepared.rs` before
parsing it: one `Arc<Query>` per exact text (not a hash of it), shared by
every request whatever its bind variables, at most 1,000 texts and 4 MiB of
text, the least recently used quarter evicted past either, texts over 16 KiB
never stored. That is only right while parsing stays a pure function of the
text and nothing mutates a parsed tree: bind variables stay `@name` nodes
resolved by the executor, and anything that rewrites a tree (constant
folding) works on a clone.

A plan that depends on a bind variable's value is the exception that
proves it: `SORT e @dir` (the direction is a value) and a condition with a
row-free side (`@show OR …`, `LENGTH(@ids) == 0 OR …`). For those, and only
those (`const_fold.rs` `plan_depends_on_binds`), `bound_plan_copy` clones the
shared tree and folds it with this run's binds (`fold_for_plan`: directions
resolved, `AND`/`OR` with a decided side simplified in FILTER, SEARCH,
QUALIFY, JOIN ON and PRUNE only, since outside a condition `false OR e` is
`TO_BOOL(e)`, not `e`). It runs at the top of `execute_with_stats`,
`raw_msgpack` and `execute_small_sorted`, before any fast path looks at the
tree; EXPLAIN calls `fold_for_plan` on its own clone. Any new entry point
that plans a tree must do the same, or a bound direction stays ascending. Hand the shared `Arc` to a blocking
task rather than cloning the tree. `/metrics` reports it as
`solidb_query_parse_cache_{hits,misses}_total` and
`solidb_query_parse_cache_entries`.

Counts are read from an index the same way, on every transport:
`FOR v IN c FILTER v.f == x COLLECT WITH COUNT INTO n RETURN …` and
`LENGTH(FOR v IN c FILTER v.f == x RETURN 1)` (the Soli ORM's `count` with a
`where`) count the entries of the single-field index on `f` and read no
document (`sdbql/executor/execution/index_count.rs`). Both the raw path and
the count rely on an index holding exactly one entry per document under the
value's `encode_key` form; anything that changes that (array expansion,
sparse entries) must change them too.

## Rows and subqueries that skip the pipeline, or leave the query's thread

Four paths measured by `benchmarks/document_workload.py` and held to the
paths they replace by `tests/document_workload_tests.rs`:

- **A subquery over an array in memory** (`execution/array_subquery.rs`):
  `(FOR x IN <variable | expression> [FILTER …]* RETURN …)` binds each
  element in one copy of the parent's bindings. The elements of an array of
  documents are put behind `Arc`s once per array and thread
  (`ExecCaches::array_elements`). It must stay what the pipeline answers,
  errors included: several FILTERs are run clause by clause (which FILTER
  records a mistake of the query first depends on it), and a name that is
  also a collection is left to the pipeline, whose index and columnar reads
  look at the name before the row (`names_a_collection`). A clause added to
  the shape (LET, SORT…) has to keep the pipeline's order of evaluation.
- **A LET or a RETURN on the scan threads** (`execution/par_rows.rs`): for
  256 rows or more, when the expression holds a subquery or `DOCUMENT()`,
  writes nothing and calls only what a memoised subquery may call
  (`subquery_memo::is_nondeterministic`), outside a transaction. Sound only
  while everything the evaluator shares is behind a lock or atomic and keyed
  by what it describes; a new `ExecCaches` field that keeps "the last one"
  of something per query must hold under several threads. A FILTER mistake
  recorded during such a run is forgotten and the clause run again on one
  thread, which decides which mistake the query fails with.
- **A COLLECT behind a range on a single-field index**
  (`scan_collect.rs`, `try_range_collect`): `>` and `>=` only, folded from
  the stored bytes in the index's order, the range cut into slices of key
  space (`Collection::key_range_slices`) that threads take one by one, rows
  numbered by slice (`CollectFold::number_from`). It is never handed to a
  scan of the collection, however wide the range: a scan reads in key order
  and the first row of a group shows (`UNIQUE`, a key that is `1` here and
  `1.0` there). `<` / `<=` are read downwards by the ordinary path and are
  left to it for the same reason.
- **A filtered REMOVE** (`execution/scan_remove.rs`):
  `FOR x IN c [FILTER …]* REMOVE x | x._key IN c` with nothing after it
  checks the FILTERs on the stored bytes (`TypedFilters::compile_unsorted`)
  and keeps keys only, then calls the same `delete_batch_strict`. It steps
  aside at the guards of `scan_collect_source`, for a row policy, a
  transaction, OPTIONS, `OLD`, and a sharded target.

### SORT + LIMIT through a compound index, streamed

`execution/index_top_k.rs`, tried right after `try_index_sort_limit`: `FOR v
IN c [OPTIONS { indexHint }] FILTER … [LET …]* SORT … LIMIT …` whose FILTER a
compound index serves but whose SORT is not that index's order (several sort
fields, or a field the index does not end on). The documents of the index
ranges are decoded one by one (`for_each_indexed_doc_bytes`), checked against
every FILTER, and kept only while among the first `offset + count`: at most
twice that many rows are held, cut back with `select_nth_unstable` and the
worst kept row used to drop later ones early. The ordinary index read
materialised every match first (`run_composite` up to the row ceiling), which
is how a job queue's claim query (`state IN […] AND run_at <= now SORT
priority DESC, run_at ASC LIMIT 4` over `[state, run_at, priority]`) took
gigabytes per poll once failed jobs piled up, and got the server OOM-killed
(Dec 2026). Invariants: the ranges are the ordinary read's, in its order
(`composite_read_ranges` for the planner's first choice,
`hinted_composite_read` for the first hinted index, as `lookup_with_hint`),
and the read position breaks ties, so the rows match the ordinary path's
exactly; the SORT may read only the loop variable (the LETs are bound on the
kept rows only). Covered by `tests/sdbql/sdbql_index_top_k_tests.rs` (a row
ceiling below the match count proves nothing is materialised) and by the
differential harness.

### Index-ordered reads of nested fields and of `_key` (3.6.3+)

`index_sort.rs` `sort_path` joins a `FieldAccess` chain into the index's
dotted field name (`d.facts.code` → `facts.code`); a segment that itself
holds a dot is refused, since `facts.code` would then name two paths. The
raw msgpack path (`raw_sorted`) still takes only top-level fields.

`_key` has no index entry: `Collection::primary_index()` is a pseudo-index
named `primary key` that `plan_sorted_read` offers when the SORT is on
`_key`, no user index starts with `_key`, and the bounds are strings.
`index_sorted_range_by` hands it to `primary_sorted_range_by`, a bounded walk
of `doc:` keys (stored in byte order, which is SDBQL's string order) from the
bound, forward or reverse, stopping at the LIMIT. A non-string bound (a
number sorts before every key) keeps the scan.

### An index read past a quarter of the collection scans

`scan_beats_reads` (`index_opt.rs`): before an index read without a LIMIT,
the planner's first choice (ranked by `rank_with_estimates`, which counts
index keys without fetching a document) is counted up to `max(count / 4,
1024)` entries; past that, `lookup_index_for_filter_limited` reads nothing
and the scan runs. Fetching the matches one by one by primary key loses to
reading the collection in order from about a quarter of it (200,000 rows of
~0.5 KB: index ahead 4× at 5 %, even at 20–30 %, 1.4–2.2× behind at 50 %;
`state IN @s` matching 40 % of 300,000 jobs, 547 ms against 56 ms
scanned). It is the rule a trigram read already followed
(`index_trigram_candidates`). Invariants: `plan_index_read` (EXPLAIN) applies
the same rule, so EXPLAIN and the run agree (`full_scan`); the folded COLLECT
reads (`composite_read_ranges(.., whole = true)`, `single_range_read`)
decline with it, so they read rows in the same order as the ordinary path;
`index_top_k` passes `whole = false` and keeps the index whatever its size,
for memory; a LIMIT pushed into the read, and any `indexHint`
(`lookup_with_hint`), keep the index. Covered by
`tests/sdbql/sdbql_index_share_tests.rs`. Tests that need the index read
itself on a broad range hint it (`range_through_index_returns_every_match_past_1000`).

`Collection::delete_batch_checked` reads its documents with `multi_get`, and
from 64 documents decodes only `IndexMetaSnapshot::read_fields` of each when
the collection keeps no versions and has no change subscriber: a new thing
a delete must read of a document (as blobs, vectors and versions are handled
after the batch) has to be in that list or turn the slim read off. A delete
of several documents announces them with `publish_changes` (one
invalidation, the coarse generation), one document with `emit_change`.

## Graph traversals

A traversal (`FOR v[, e[, p]] IN min..max OUTBOUND … edges`) and the path
searches expand a vertex through `EdgeExpander`
(`sdbql/executor/execution/graph.rs`).

- **Edge indexes.** An edge collection carries four: on `_from`, on `_to`,
  and on `[_from, _to]` and `[_to, _from]` (`Database::create_edge_indexes`;
  `EdgeExpander::new` creates the missing ones of an older collection at
  its first traversal). The two-field ones answer "where do this vertex's
  edges lead" from their entries (`Collection::index_pairs`,
  `EdgeExpander::far_ends` / `far_steps`): no edge document is read unless
  the query reads the edge. That relies on the entry key of a two-field
  index, `idx:<name>:<hex(first)>_<hex(second)>:<key>` (`idx_entry_key`),
  and on a string being encoded `04 <utf-8> 00` (`codec::encode_key`): a
  change to either has to be made in `index_pairs` too.
- **Level by level.** A breadth-first traversal with no path variable and
  no `PRUNE` (each vertex once, or once per path) collects the edges of a
  whole level, then reads its vertices, and the edges it returns, in one
  batch each (`read_kept`), decoding only the fields the query reads
  (`projection::traversal_projection` / `traversal_edge_projection`). The
  older frame-by-frame loop below it serves depth-first walks, `PRUNE` and
  paths. Both must return the same rows in the same order.
- **Kept between queries.** `storage/kept.rs` keeps, per collection, the far
  ends of each expanded vertex's edges, the documents read with each
  projection, and whole neighbourhoods with their documents. What keeps it
  right: a single document write (`Collection::emit_change`) forgets that
  document and, for an edge, the neighbourhoods of both its ends
  (`kept::changed`); anything else that calls
  `Collection::invalidate_cached_queries` (a batch, a truncate, an index
  created or dropped) moves the collection's *coarse* generation
  (`KsState::coarse_generation`), which empties its maps. A reader notes a
  map's epoch before it reads storage and its entry is kept only if no
  write forgot anything meanwhile (`Kept::put`). A read served from a map
  calls `note_range_read`. A write that reaches neither function would
  leave a traversal reading what was there before, as it would leave the
  query cache; a new write path that announces documents one by one must
  pass an event with the edge's ends (`data` / `old_data`), or `changed`
  falls back to the coarse generation.
- **One shortest path** without a weight is searched from both ends
  (`EdgeExpander::shortest_unweighted`); the weighted and the several-paths
  searches go through `paths.rs` and the `Neighbours` trait.

| Variable | Default | Effect |
|---|---|---|
| `SOLIDB_GRAPH_CACHE_MB` | 256 | What one map of kept neighbourhoods or documents may hold; a full map stops taking entries. `0` turns the maps off. |

## Independent cursor pages

The cache generation changes on writes across in-process test databases. The cache-hit pagination test runs against a separate server process so parallel tests cannot invalidate its first request. It checks the second page of both cursors as well as the cache-hit flag.

### SDBQL 3.8 measurement protocol

Run `python3 benchmarks/sdbql_38.py /path/to/before /path/to/after` with
two local server binaries built with the same profile and features. The script
starts each on loopback with fresh storage and a random administrator password.
It alternates which binary runs first across four pairs. Each case warms up once,
then records nine server-side `executionTimeMs` samples with the result cache
disabled. The report takes the median of the four per-run medians and checks
the entire result on every execution. Network and client JSON processing are
outside the timer. These measurements describe a single client with warm data.

The fixture has 30,000 documents and 50 groups. The typed scan uses linear
comparison on lists shorter than 16 and a hash table with equality checks
otherwise. The indexed cases run after creating a persistent index on x.
Boolean POSITION and CONTAINS_ARRAY are eligible for IN planning when the
first argument is a known array and the needle is a variable or field.
POSITION with an index result retains its original evaluation.

The scalar cases rank 50,000 numbers or 5,000 objects with a 512-byte
payload. TOP_K borrows its input where possible and clones the selected
values. PERCENTILES partitions around the required order statistics for up
to eight ranks on 256 or more numbers. Interpolation also selects each
upper neighbor. Larger rank lists use one sort.

Local run against the pre-change 3.7 development binary, both builds using
the optimized `ci` profile with Lua enabled. Times are milliseconds. Small
deltas varied between runs. The script checked equal results in all 12 cases.

| Case | Before | 3.8 development | Speedup |
|---|---:|---:|---:|
| `IN 8` | 3.224 | 3.312 | 0.97x |
| `IN 64` | 13.841 | 3.262 | 4.24x |
| `IN 512` | 97.609 | 3.315 | 29.44x |
| `IN 2048` | 376.466 | 3.615 | 104.15x |
| `group top 10` | 17.778 | 16.207 | 1.10x |
| `group ranks` | 3.377 | 2.664 | 1.27x |
| `indexed e.x IN @keys` | 2.860 | 2.758 | 1.04x |
| `indexed CONTAINS_ARRAY(@keys,e.x)` | 153.891 | 2.981 | 51.62x |
| `indexed POSITION(@keys,e.x)` | 152.839 | 2.987 | 51.17x |
| `array ranks` | 1.330 | 0.596 | 2.23x |
| `top 10 numbers` | 1.801 | 0.458 | 3.93x |
| `top 10 objects` | 5.436 | 0.157 | 34.67x |

### Lambda and integer slice measurements

Pass `--lambdas` before the two binaries in the command above to measure
the next five cases. Each lambda invocation caches its own projection or
binary operation with a literal, bind value or captured variable. Complex
expressions still use the evaluator. There is no reuse of captured values
between arrays or queries. On 50,000 numbers (10,000 objects for SUM_BY)
the following times compare commit 80e1683c with the next development build.

| Case | Before (ms) | After (ms) | Speedup |
|---|---:|---:|---:|
| MAP arithmetic | 2.422 | 1.646 | 1.47x |
| FILTER threshold | 3.867 | 1.923 | 2.01x |
| FILTER_MAP | 4.860 | 2.437 | 1.99x |
| MAP with a bind | 3.260 | 1.631 | 2.00x |
| SUM_BY field | 3.174 | 2.898 | 1.10x |

For the integer kernel alone, compile the types crate at optimization level
3 so LLVM can vectorize the sum and range check. The regular CI profile uses
level 1 for this crate. On the local x86-64 build the optimized loop contains
packed integer addition and bitwise OR instructions.

```sh
cargo rustc --profile ci -p solidb-types --lib -- -C opt-level=3 --emit asm
rustc --edition 2021 -O benchmarks/exact_sum.rs -L dependency=target/ci/deps --extern solidb_types=target/ci/libsolidb_types.rlib -o target/ci/bench-exact-sum
target/ci/bench-exact-sum
```

Per 100,000 values, the median of 15 alternating samples went from 0.291 to
0.011 ms near zero and 0.292 to 0.012 ms near 1.8 trillion. Near 2^54 the
fallback took 0.306 ms versus 0.291 ms for individual additions. This times
only accumulation. Reading blocks and planning a query are outside the timer.

Use `python3 benchmarks/sdbql_38.py --lists target/ci/solidb` for three
single-binary comparisons on synthetic data. The script checks the full
results and reports medians of seven interleaved executions after warmup.
It compares array membership with a separately maintained collection of
links, three ways to count and return the first 50 sorted keys from 81,000
documents, and ROW_NUMBER with ARG_MAX for 100,000 rows in 5,000 groups.
The last case has distinct order keys within each group. It measures the
selection step alone, without eligibility joins or application scoring.

### Checking optimized reads against storage

An identity subquery can be flattened into an indexed scan. A reference
query of the form `FOR d IN (FOR z IN c RETURN z) FILTER …` can therefore
exercise the same index as the query being checked. For an independent
reference, read the documents with `scan_values(None)`, bind the resulting
array to `@snapshot` and run the reference loop over that array.

The generated-query and random-write suites run in the regular test
harnesses. To repeat a longer local check, run

```sh
SOLIDB_DIFF_SEEDS=16 SOLIDB_DIFF_QUERIES=500 cargo test --profile ci --test sdbql generated_queries
SOLIDB_WORKLOAD_SEEDS=20 SOLIDB_WORKLOAD_STEPS=1500 cargo test --profile ci --test storage index_workload
```

Set `SOLIDB_DIFF_SEED` or `SOLIDB_WORKLOAD_SEED` to replay a single seed
with the same number of queries or steps. The write suite compares stored
counts, multikey matches and ordered pages during writes and after reopening.
Page totals also have separate checks for row policies and staged changes
under the three transactional isolation levels with read-your-writes tests.

### From secondary keys to documents

Capture a SoliStore snapshot once per indexed read, then pass that view
to `iterator_ks_bounded_at` or `for_each_ks` and to every `multi_get_at`
or `get_many_at` that resolves the keys. The keyspace handle prefixes
physical keys and records reads for transaction validation. The same
view spans the ranges of a compound IN and batches of up to 512 documents
on the ordered page path. Posting counts used to choose a starting list
are estimates. Even an estimated empty list must be read in the chosen view.

The storage tests interleave updates, a deletion and an insertion between
the index read and document retrieval. An atomic swap runs concurrently
with ascending, descending and multikey reads. The row-budget test limits
the executor to eight intermediate rows with 1,100 source documents so a
regression to materializing the whole input fails independently of timing.
