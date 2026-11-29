# Columnar Collections

A columnar collection (`storage/columnar.rs`) stores a row in exactly one
place (`storage/columnar_blocks.rs`): the *tail* (`col_row:{uuid}`, one key
per row, MessagePack) or a sealed *block* (`col_blk:{uuid of its first
row}`), up to 65,536 rows in row-id order with one array per column of the
schema — integers, floats, strings as a sorted dictionary and codes,
booleans, each with a null mask, or JSON text for a column whose values are
of several kinds. An insert of 4,096 rows or more is sealed at once; smaller
inserts wait in the tail and are sealed when it reaches that size. Through
2.10.4 every cell was a key (`col:{column}:{uuid}`) read with a point read;
a collection in that format (`ColumnarCollectionMeta::format` below 2) is
converted when it is loaded (`migrate`).

`FOR r IN c [FILTER …] COLLECT … AGGREGATE …` over one is folded from the
arrays (`sdbql/executor/execution/columnar_scan.rs`) when the FILTERs
compare columns with constants or with each other (`==` `!=` `<` `<=` `>`
`>=`, `IN` / `NOT IN` a list, joined by `AND` / `OR` / `NOT`) or are any
other condition computed from the columns, the keys are columns,
`TIME_BUCKET(column, "<fixed interval>")` or expressions of the columns,
and the aggregates are `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`,
`COUNT_DISTINCT`, the variance family, `MEDIAN`, `PERCENTILE`,
`APPROX_COUNT_DISTINCT` or `BIT_*` of a column or of an expression of the columns: on several threads, into a
table of groups handed to the same `CollectFold` as rows, with the exact
state of each sum. A single integer key of small range is grouped in plain
arrays indexed by the key (`Flat`): a sum and, beside it, the total of what
its additions rounded away, which together are the exact sum for as long as
adding those errors rounds nothing (`ok`); when it does, the rows are read
again with exact accumulators. A `SORT … LIMIT` on an aggregate keeps only
the groups that can be returned. Measured on ten million rows against
ClickHouse (`benchmarks/compare/col.sh`): ahead on the eight rows, 7% to 2.4
times; 2.10.4 answered each question in 2.4 s on one million.

## Invariants & Rules

### Locking, Replication & Full Sync

- **Every write holds the collection's shared write lock** and updates the
  decoded blocks kept for all handles (`BLOCK_STORES`, by database and
  collection) after its batch is written, never before. The entry holds a
  `Weak` on the database so that its address cannot be reused by another.
- **Create, insert, delete, truncate, drop and a column's index go through
  `sync::columnar`**,
  on every transport: it does the work and appends what a peer applies
  (the `apply_*` functions, which the replication worker calls and which
  must stay idempotent: a joining node replays logs from their start).
  Only the HTTP insert used to be logged, so a peer never had the
  collection (cards #882, #883). A delete by filter is logged as the ids
  it deleted, never as the filter: a peer holding other rows would answer
  it differently.
- **A full sync sends a columnar collection whole** (`SyncMessage::
  FullSyncColumnar`, after the `FullSyncCollection` of its backing
  `_columnar_<name>`): definition, rows under their ids in byte-bounded
  batches (MessagePack, as the tail: JSON text loses floats), then
  indexes, each applied by `sync::columnar::apply_full_sync_part`, which
  takes any part twice. The serving node says so first
  (`FullSyncColumnarIncluded`), and only then do its origins raise the
  *columnar* floor (`SyncState::raise_columnar_floor`), below which
  `worker::columnar_in_full_sync` operations are not replayed. An older
  serving node sends neither, and the logs are replayed as before. A new
  columnar operation belongs in `columnar_in_full_sync`.
- **One name, one collection.** `Database::create_collection` refuses a
  name a columnar collection holds, `sync::columnar::create` one a
  document collection holds, and `CREATE MATERIALIZED VIEW` (which
  creates through the engine) checks for itself: a query reads the
  columnar collection under a shared name, and the other is out of
  reach. A replicated creation is not refused (`foreign_keys::unchecked`).
  A new way to create a collection has to make the same check.
- **A columnar write announces itself once** (`sync::columnar::announce`):
  one change event per insert, delete, prune or truncate, with the count
  and the range of ids, on the change channel of the collection that
  backs it, which is where a changefeed or a live query on the columnar
  name subscribes (`websocket.rs`, `changes_of`). Not per row, not with
  the rows, and not for rows a peer applies. A new columnar write that
  goes through `sync::columnar` has to announce itself.
- **A columnar write is never part of a transaction**: SDBQL refuses an
  `INSERT INTO` inside one, and the HTTP insert, deletes and truncate
  refuse the `X-Transaction-ID` header (`outside_a_transaction`). A new
  columnar write endpoint has to refuse it too.
- **SDBQL writes one way**: `INSERT … INTO` a columnar name is taken by
  `QueryExecutor::insert_into_columnar` before the document path (and the
  streaming insert steps aside for it); `get_collection_for_write` refuses
  a columnar name, which is what answers UPDATE, UPSERT and REMOVE.
- **A client's rows are checked against the schema** (`conform`, in
  `insert_rows`): type, nullability, unknown columns; an integer in a
  `float64` column becomes a float, so the column stays one array. The
  paths that take a row under a given id (`insert_row_with_id`,
  `insert_rows_with_ids`: replication, full sync) do not check: the origin
  accepted the row, and a replica that refused it would diverge.
- **A value read back is the value inserted** (but for that float). The
  array's kind is chosen from the values, and the tail is MessagePack
  because JSON text does not always give a float back (`93.33333333333333`
  came back `…31`). Rows written through 2.10.4 are JSON and are still read.
- **Rows come back in the order of their ids**, as before: filters and the
  secondary indexes work on positions in that order. A replicated row may
  carry an older id; `RowSet` then orders blocks and tail together.
- A large insert builds its columns before taking the write lock and gets
  its row ids under it: ids of one insert must follow those of the one
  before, or every query would have to order blocks and tail together.

### Secondary Indexes & Background Builds

- **An index answers only for the rows it holds.** It is written once, by
  a build, and names rows by position in id order; inserts do not add to
  it. Its entries are built in memory and written in one batch with the
  schema: written a row at a time, each row rewrote the list of its
  value, which was quadratic (11.7 s for 80,000 rows, card #916). A list
  of positions is stored packed (`encode_positions`: a marker byte, then
  LEB128 distances); `decode_positions` still reads the JSON array of
  2.12.0 and earlier, and is the one place that reads a list.
  `ColumnarCollectionMeta::index_rows` says how many rows it holds, and
  `index_base` how many rows left the front since it was written: a
  stored position is the row's position now plus that base
  (`filter_positions` subtracts it, for every kind of index). Every write
  that moves a position must say so in the batch that writes the rows: a
  delete of exactly the first rows (`delete_found` checks, `prune_before`
  when the rows are in id order) raises the base (`shift_indexes`); any
  other — a delete in the middle, a row with an older id (replication) —
  lowers the count (`cap_indexes`); a truncate zeroes both. A new write
  path that forgets it brings card #901 back (rows missing from filtered
  results). Each of them also calls `note_moved`, which is what makes a
  build that read the rows before it start again. A column with no entry
  in `index_rows` was indexed by 2.10.4 or earlier: its index is not
  used.
- **An index that falls behind is rebuilt by the insert that leaves it
  so** (`refresh_stale_indexes`, called by `sync::columnar::insert`):
  fewer than half of the rows held and `INDEX_REFRESH_MIN` or more
  outside. Local, like `?rebuild=true`: not logged, and not triggered by
  rows a peer applies.
- **An index is built outside the write lock** (`build_index`): the lock
  is held to take the rows as they stand and again to write, and the
  write goes ahead only if no position moved in between (`Kept::moved`);
  the third attempt holds the lock throughout. Rows appended meanwhile
  are simply after those the index holds. A background build
  (`start_index_build`, `POST …/index?wait=false`) is written in the
  metadata (`index_builds`) before its thread starts and removed by the
  batch that stores the index, so `ColumnarCollection::load` starts again
  one that a restart interrupted (`resume_index_builds`: no read for a
  collection with none pending). The build gives up when its mark is gone
  (`drop_index` removes it) and when the database closes:
  `StorageEngine`'s `Drop` stops and joins the threads
  (`stop_index_builds`), as it joins the sealer. The index is logged for
  the peers when the build is accepted, not when it ends: a resumed build
  has no log at hand. `?rebuild=true` is local and not logged.

### Schema Evolution, Compaction & Retention

- **A block names its columns**, so the schema can change
  (`add_column`, `drop_column`, `rename_column`, all through
  `change_schema`). An add writes the schema only: a block sealed before
  has no array of that name, and every reader takes a missing array as a
  null column (`ColBlock::column` is an `Option`; keep it read that way).
  That is why an added column is nullable. A drop and a rename write every
  block and tail row again without the column, or under its new name, in
  the batch that stores the schema, and empty the decoded blocks kept in
  memory: values left behind would be found by a column added later under
  the same name. A column with an index is left alone until the index is
  dropped (an index is stored under the column's name). Replicated as
  `ColumnarAddColumn` / `ColumnarDropColumn` / `ColumnarRenameColumn`,
  each applied once (`apply_column_change`).
- **Compacting merges runs of neighbouring blocks** that fit in one
  (`ColumnarCollection::compact`, `POST …/compact`): the rows of a run are
  sorted by id and sealed again as one block, each run under the write
  lock, which is released between two. Rows and their order stay, so
  positions do not move and the indexes are left alone: a change that
  made compaction reorder or drop rows would have to lower their counts
  (`cap_indexes`). Local to a node, not logged, and only on demand.
- **A retention removes the oldest rows, by blocks**
  (`ColumnarCollectionMeta::retention_secs`, `prune_before`): a row's age
  is the instant in its id, rows are in id order, so the old ones are the
  first blocks. A block wholly older than the cutoff goes as one key; the
  one the cutoff falls in is sealed again from the rows it keeps. The TTL
  worker calls it for every `_columnar_` collection (`ttl::TtlWorker`),
  and `POST …/prune` on demand. It raises the indexes' base
  (`shift_indexes`), so they go on answering. The setting is replicated
  (`ColumnarSetRetention`, and the definition a full sync sends); what a
  node removes is not logged, since each node removes by the same rule.
  A new way to give a row an id that is not the instant it was inserted
  changes what a retention removes.

### Block Storage Format, Memory Budget & Lazy Decoding

- **The decoded blocks are kept in memory up to a budget**, ids of the
  rows included (0.9 GB for ten million rows of six columns).
  `SOLIDB_COLUMNAR_BLOCKS_MB` (default: a quarter of the memory the
  process may use, at least 1 GiB) bounds what every collection keeps
  together (`columnar::keep_within_budget`): past it the collections read
  longest ago give their blocks back (`Kept::blocks` goes back to `None`,
  as after a start) and read and decode them at their next use. A
  collection that alone is past the budget keeps nothing between two
  queries, and its `COLLECT … AGGREGATE` is folded a few blocks at a time
  (`columnar_scan::columnar_collect_in_windows`, when
  `ColumnarCollection::larger_than_kept`): as many blocks as threads are
  read, decoded, folded into tables that are merged, and dropped, so the
  query holds a few blocks and its groups. It must give the groups of the
  other way (`columnar_memory_tests` runs both). Any other read of such a
  collection (rows returned, the HTTP query) still loads every block for
  its duration. Every place that
  sets the store goes on treating `None` as "read the disk"; `keep_blocks`
  drops a block of the same key before adding one.
  The ids of a block are its rows' UUIDs as 16 bytes each when every one
  is a UUID in its usual text (`columnar_blocks::Ids`), texts otherwise.
  Compare ids through `IdRef`, which orders them as their texts.
- **A block is stored in parts and decoded as it is read**
  (`columnar_blocks.rs`, `FORMAT_PARTS`): a head — the ids of its first
  and last row, the names, where each part is, and for each column its
  bounds and whether it holds nulls — then the ids and each column as a
  part of its own, LZ4-compressed when the collection is. A block read
  from disk decodes its ids and a column the first time they are asked
  for (`ColBlock::uuids()`, `column()`), and gives that part's stored
  bytes back: it takes what is left to decode plus what was decoded.
  `ColBlock::stats` answers from the head with nothing decoded, which is
  how a filter passes a block over or takes it whole
  (`block_rules_out`, `block_taken_whole`), and `ends()` is what orders
  the blocks. Blocks written through 2.11 are one bincode value
  (`FORMAT_WHOLE`): still read, decoded whole, rewritten in parts when a
  write seals them again. A block written in parts is not read by 2.11.
  Rules: what the head says of a column must be what the column says
  decoded (`Column::stats` is what `encode` writes); bounds count the
  placeholder of a null, so they are only ever wider; anything that
  changes `names` changes the columns and their heads with them
  (`rename_column`, `remove_column`). A read ends by counting what it
  decoded against the budget (`RowSet`'s drop, `budget_after_read`): a
  new way to hold blocks across a query should go through `row_set()`.
  A count goes block by block and gathers no positions
  (`count_filtered`, `by_block`).

### Filtering, Pushdown, Aggregations & Window Functions

- **The HTTP aggregate and the driver's go through one pass**
  (`group_by_rows`, `aggregate_rows`, `each_row`): the rows a filter
  keeps, by `filter_positions` as `/query`, each read in its block's
  arrays. A group is still the text of its keys joined by `|`, and a key
  that reads as a number comes back as a float: results must stay those
  of 2.12.0, which read each row by id (two minutes for 3.65 million).
- **A `FOR` over a columnar collection builds what the query needs**
  (`sdbql/executor/execution/columnar_rows.rs`): the columns of the scan's
  projection, and the rows its leading FILTERs keep, through
  `ColumnarCollection::scan_filtered`. The FILTER clauses still run on
  those rows, so a pushed filter may keep too much but must never keep too
  little: a comparison is pushed only when the collection answers it
  exactly as SDBQL does. Today: an equality with a constant of the
  column's own kind (the collection compares an equality as JSON values,
  to which `3` and `3.0` differ), and a range of an integer column against
  an integer or of a float column against a number a float holds. To
  SDBQL null is below every number and the collection's ranges keep
  numbers only, so a `<` / `<=` is pushed with the null rows beside it
  (`or_null`) unless another conjunct bounds the column from below — it
  lost those rows before (card #893). A new comparison pushed down has to
  hold to that, and `tests/columnar_rows_tests.rs` runs each query on a
  document collection with the same rows. A scan limit stops the read and
  pushes no filter (the limit counts rows before the FILTERs). A filter
  whose constant names an outer row is not pushed. EXPLAIN follows the
  same code (`columnar_note`, `columnar_scan`).
- **A count is read from the arrays only when the collection answers the
  whole FILTER** (`columnar_count`, called from `index_count.rs` for
  `COLLECT WITH COUNT INTO` and `LENGTH(FOR … RETURN 1)`): no row is
  built and no FILTER runs afterwards, so there a pushed comparison must
  keep exactly the rows SDBQL keeps, not merely never too few. One
  conjunct that is not pushed sends the query down the ordinary path. A
  comparison pushed down that may keep too many rows would be wrong for
  counts only: keep `pushed_term` exact, or make it say which it is.
- **A filter is answered from the arrays, block by block**
  (`columnar.rs`: `filter_positions`, `scan_leaf`, `scan_block`), for
  SDBQL and the HTTP / driver query alike. `scan_block`'s typed arms
  (integers, floats, a string equality, null) must keep exactly the rows
  `leaf_keeps` keeps value by value, which is what the tail, a column
  stored as JSON and rows out of id order go through. A block of integers
  or of floats is passed over, or taken whole, from its smallest and
  largest value (`Column::int_range` / `float_range`, which count the
  placeholder of a null: bounds only ever wider, and a block with nulls
  is never taken whole); an `AND`
  goes block by block so that one side ruling a block out spares the
  others (`block_rules_out`). An index answers an equality or an `IN`
  (`index_for`), for the rows it holds; a range against a number is never
  an index's. The `minmax` kind that existed for ranges was removed:
  `ColumnarCollection::load` drops one a collection still holds
  (`retire_minmax`, on the raw JSON: the kind no longer deserializes) and
  `sync::columnar::index_kind` takes one from an older peer as no index.
  `drop_index` deletes the entries of every kind of index for the column;
  a new kind with its own key prefix has to be added there, to truncate
  and to drop. Positions come back ascending from every branch: `in_both`
  relies on it.
- **A `timestamp` column is compared by instant** (`columnar.rs`:
  `Instants`, `scan_instants`, `instant`), not as the values written: the
  column takes a string or an integer, so one instant has many writings.
  A range used to keep no row (ranges compare numbers only) and an
  equality only the writing inserted. `filter_positions` takes that way
  for every leaf on such a column, before any index: `index_for` gives
  none, since an index holds the values as written. A date is read as
  the SDBQL date functions read one (`parse_date_str`,
  `number_to_epoch_ms`: seconds below 10^10, else milliseconds), so a
  block's integer bounds decide only when both are in the same unit
  (`instant_ends`, which `by_block` uses in place of `block_rules_out`).
  SDBQL pushes nothing down for a `timestamp` column
  (`columnar_rows.rs`), and must not until its comparison is this one.
- **The first rows of each partition** (`columnar_top.rs`):
  `FOR r IN c LET n = ROW_NUMBER() OVER (PARTITION BY <columns> ORDER BY
  <columns>) FILTER n <= k` keeps, per block and per partition, the `k`
  rows that come first (compared in the arrays, ties by row), then
  compares those across blocks as the evaluator does (`compare_values`,
  `values_equal`) and returns them in the order of the rows with their
  numbers. It must stay what `window.rs` answers over every row — a
  stable sort, the earlier row first among equals, null below every
  value — which `columnar_rows_tests` checks against the ordinary path.
  It steps aside for a row policy, rows out of id order, a column of
  several kinds and a collection larger than what is kept.
- **A row policy on a columnar collection** is kept on the collection
  that backs it (`Database::columnar_row_policy`; `ROW_POLICY` takes
  either name) and `row_policy_gate` reads it there. Every SDBQL read
  steps aside for it: `columnar_for_rows` builds whole rows and filters
  them with the policy before the scan's limit, and the fold, the count
  and the older ungrouped aggregate (`try_columnar_collect`,
  `columnar_count`, `aggregation.rs`) leave the query to the rows
  (`row_policy_applies`). The HTTP and driver `query` and `aggregate`
  cannot apply one and refuse a caller it binds
  (`Database::columnar_policy_lets`). A new read of a columnar
  collection has to do one or the other.
- A block the arrays cannot answer for (a column of several kinds, a
  constant of another kind than the column, a column the block was sealed
  without) and the tail are read as objects and folded the ordinary way:
  `tests/columnar_blocks_tests.rs` runs each query both ways, and checks
  with `BLOCKS_FOLDED_AS_ROWS` that the arrays did answer, so a shape that
  silently falls back fails there.
- **An expression of the columns is a computed column**
  (`columnar_scan.rs`, `Derived`): a key, an aggregate's argument or a
  condition made of the row's columns, constants and pure functions
  (`const_fold::is_pure_function`; anything else keeps the query on the
  rows) is computed once per block and kept for the query (`Cells`,
  shared by the threads). Arithmetic on numeric columns is computed in
  the arrays (`Sum`), and must stay `helpers::arithmetic` value for value
  and kind for kind — `arithmetic_in_the_arrays_is_the_evaluators` holds
  it to that: a change to SDBQL's arithmetic (null as 0, integers that
  overflow into floats, a division by zero as null) has to be made in
  both. Everything else goes through the evaluator, so it is right by
  construction; an expression of one string column is evaluated once per
  string of the block, which is only sound because the functions are
  pure. Integers and floats together make a column only under an
  aggregate (`ColData::Mixed`, never stored); as a key or a condition
  they send the block to the rows. `COUNT_DISTINCT` keeps each group's
  values (`Acc::distinct`, null among them) and hands them to the fold
  as `Slice::Each`; a query that has one goes a row at a time and is
  never cut to its top groups by that aggregate.
- **An aggregate that keeps something of its own goes a row at a time**
  (`AggregateAccumulator::takes_its_own`: distinct values, the squares
  of the variance family, the numbers of a median or a percentile, a
  sketch): `fold_by_row` fills it in `Acc`, `push_groups` hands it to
  the fold as its own kind of `Slice`, and it is never cut to its top
  groups. A new kind that the arrays answer has to be in that function,
  in `fold_by_row`, in `Acc::merge` and in `push_groups`.
  `STDDEV` / `VARIANCE` are computed from the exact sum of the values
  and the exact sum of their squares (`math::Moments`), on every path:
  that is what makes them the same number in the arrays' order as in
  the rows', and mergeable. A running formula (Welford) would bring the
  order back. `APPROX_COUNT_DISTINCT` hashes a column's value as
  `hash_value` hashes the JSON value (`hash_f64`, `hash_str`): a change
  to one is a change to both. A distinct count of a column of integers
  or of floats keeps the values in a vector sorted now and then
  (`Uniques`) and hands the fold their count (`Slice::Counted`) only
  when no row is folded beside the groups (`alone`: no tail, no block
  left to the rows) and the values cannot be equal across kinds (not
  integers in one block and floats in another, no `Mixed` column);
  otherwise the values, which the fold tells apart with `values_equal`.
  Medians and percentiles of one argument keep its numbers once
  (`CollectFold::shared_numbers`, which the columnar plan reads too):
  the others are given nothing and read the first's in `finish`. What
  follows an aggregate's argument
  (`PERCENTILE(x, 95)`, `AggregateExpr::options`) is a literal or a bind
  variable, read once by `CollectFold::finish`.
- **Nulls in the fold follow SDBQL** (`columnar_scan.rs`): to a
  comparison a null is below every value and equal to none (`select`:
  it passes `!=`, `<`, `<=`); a null key is a group of its own
  (`Atom::Null`); an aggregate passes a null over, which the group says
  with `Acc::missing` and the fold reads as `Slice::TotalOf` /
  `OtherOf` (how many of the rows hold a value). Rows with a null among
  their keys or arguments go one at a time (`fold_with_nulls`); the
  arrays indexed by position (`Flat`, `Share::Ranged`) hold no null, so
  the caller takes that way only when no block's head says a key or an
  argument holds one. The groups of one numeric key are found in
  `Table::numbers` on both ways, so a key is one group in a table: the
  top-k pruning counts on it.
- The hint that lets the fold keep only the groups a `SORT … LIMIT` can
  return (`ExecCaches::collect_top`) carries the address of its query's
  body: a COLLECT of another body must not take it. It keeps every group
  tied with the last one, so the SORT that follows decides as it always did.

### Tags, Branches & Sharded Columnar Collections

- **A tag names blocks, and a block a tag names is copied before it goes**
  (`storage/columnar/tags.rs`, card #981): `col_tag:{tag}` lists the block
  keys and the epoch (`ColumnarCollectionMeta::block_epoch`, moved by each
  tag taken); the tail is sealed into `col_kept:tail:{tag}`. Every path
  that replaces or removes a block calls `retire` first, which copies a
  pinned block under `col_kept:{block}:{epoch}` once per epoch: today
  `delete_found`, `merge_one_run`, `change_schema`, `prune_before`,
  `truncate` and `restore_tag`. A new way to rewrite or delete a block has
  to call it, or tags read what the write left. A tag reads, per block,
  the first copy at or after its epoch, else the block as stored. SDBQL
  opens a collection at its tag through `QueryExecutor::open_columnar`
  (the tags come from `query_cache::columnar_tags`, one per collection per
  query): a new SDBQL read of a columnar collection opens it there. A
  handle at a tag (`at`) has no tail and no index and is never written.
  Tags are local: a restore is refused while the node replicates.
  A **branch** (`meta.parent`, `tags::Branch`) reads its parent's tag
  blocks in place, minus those it marked `col_detached:{block}`: `retire`
  marks a block of the tag the branch replaces or removes, so the same
  rule covers it. Its blocks are its own plus the shared ones
  (`blocks()`, `shared_blocks`). The parent lists it (`col_branch:`),
  which keeps the parent and that tag from being dropped
  (`sync::columnar::drop`, `drop_tag`). A branch's writes are not logged
  (`sync::columnar::writing_for`): a new logged columnar write uses it. A
  branch has no branch, no tag, and its columns are not renamed or dropped
  (those rewrite blocks it does not hold).
- **A sharded columnar collection holds no rows** (`sharding/columnar.rs`,
  card #899): its meta says how it is split (`ColumnarShards`, replicated
  in the create's `Definition` and a full sync); its rows are in
  `{name}_s{shard}` on the nodes of each assignment. Inserts go through
  `sharding::columnar::insert` (rows checked and given their ids by the
  coordinator, every copy written with the same ids, not logged), reads
  through `QueryExecutor::open_columnar`, which gathers the shards into a
  read-only handle (`gathered`, the tag view). A write that does not route
  to the shards must be refused (`sync::columnar::refuse_if_sharded`): on
  the empty collection it would silently write nothing that is read. Shard
  requests carry `X-Shard-Direct` and are never logged; a shard's rows
  sent over HTTP are checked against its schema on arrival.
  A `COLLECT` whose aggregates send their state
  (`AggregateAccumulator::sent_by_shards`: COUNT, SUM, AVG, MIN, MAX) and
  that reads nothing outside its loop is computed on each shard
  (`fold_shards`; a remote shard through `POST …/fold`, which runs
  `QueryExecutor::shard_fold_state`) and merged as partitions are
  (`CollectFold::absorb`). The top-k hint of a `SORT … LIMIT` is never
  used on a shard: a group's total is every shard's. A loop renamed to a
  shard renames `source_variable` too, or `plan` refuses it. A new
  aggregate kind sent by shards needs its `AccState`.
