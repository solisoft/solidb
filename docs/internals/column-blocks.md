# Column Blocks (Time Series) & Byte-Level Filter Pruning

A `timeseries` collection may declare a time field and the fields its
aggregations read (`PUT …/collection/{name}/blocks`, `storage/blocks.rs`,
stored under `_stats:column_blocks`). Its documents stay the source. Beside
them, for a range of keys `[lo, hi)`, a *block* (`blk:<lo>`) holds those
fields as arrays: rows ordered by the string fields then by time (one series
is a run, found by bisection), a dictionary per string field, the rows' order
by time, and exact subtotals per 512 rows of it. A
`FOR p IN c FILTER … COLLECT … AGGREGATE …` that stays within the blocks —
FILTERs comparing the time with numbers and other fields with strings, keys
that are fields or `TIME_BUCKET(time, "<fixed interval>")`, aggregates of
fields — is folded from them (`sdbql/executor/execution/block_scan.rs`) into
the same `CollectFold` as documents, and whatever no block covers is read as
documents. Measured on 8.64M points (`benchmarks/compare/ts.sh`): a series'
hour 925 → 42,700 requests/s, ten minutes of every series 9.7 → 38,200.

## Invariants & Rules

- **Only a collection that refuses updates.** A block is wrong only if the
  set of keys in its range changed; `set_column_blocks` refuses anything but
  `timeseries`. A new way to rewrite a time series document in place would
  break every block.
- **Every document write announces its keys**, after the write, through
  `Collection::publish_change(s)` (which take the key, or a `Wrote` span)
  or `emit_change`; truncate announces `Wrote::All`. The block holding a
  key goes (`BlockSet::wrote`). A write path that reaches neither leaves
  stale blocks, as it leaves stale cached queries.
- **A seal registers its range before it takes its snapshot.** A write
  announced before the registration is in the snapshot; one announced after
  finds the pending range and the block is not kept. Keep that order.
- **An append announces nothing, and takes no lock**, when its first key
  is a UUIDv7 generated at or after the set's `frontier` (an instant in
  milliseconds). That is sound only because a seal raises the frontier to
  now *before* its snapshot and ends its block before the first key
  generated from now on, and only while every key in sight is a generated
  one: the first other key a seal meets turns the frontier off for good
  (`u64::MAX`), and that seal gives up. A change to how keys are generated
  or ordered has to be made in `blocks::key_ms` too.
- **A block read from disk is not trusted** until the keys of its range
  have been counted and hashed again (`BlockSet::verified`, once per
  process): the announcement follows the write, so a crash between the two
  leaves a block that no longer matches.
- **Values are the documents'.** A numeric column is all integers, all
  floats, or both with a flag per value (`Column::Mixed`: JSON metrics hold
  `12` beside `12.5`); a range where one document does not fit (a missing
  field, a time that is not an integer) gets a block without columns and is
  read as documents. `SUM` over a slice goes through `ExactSum::add_slice`, which
  adds the float sum only when no addition lost anything, and what a block
  keeps of a column or of 512 rows is the exact state of their sum
  (`Total`, a settled `ExactSum`, merged without loss): results must stay
  those of the ordinary path, which tests check
  (`tests/column_blocks_tests.rs` runs each query both ways). The one
  difference that can show is which of `5` and `5.0` a `MIN` / `MAX`
  returns when both are the extreme.
- The fold steps aside at the same guards as `scan_collect` (row policy,
  a transaction that wrote the collection, columnar, sharded) and calls
  `note_range_read`.
- Sealing runs on one thread per database instance (`solidb-seal`,
  `blocks::Sealer`): a write that leaves 1,536 documents or more outside
  the blocks — new points, or a range whose block it threw away — queues
  its collection, and does not wait. The thread seals 1,024 documents at a
  time, the newest 512 left out, and merges adjacent small blocks up to
  65,536 rows. When whole blocks wait (a bulk load writes faster than one
  thread seals) a pass reads up to several blocks' documents under one
  registration and one snapshot and builds the blocks on as many threads
  (`seal_range`, `at_once`: half the CPUs for the thread, all of them, at
  most 8, for `POST …/blocks/seal`); the blocks follow one another, and
  the first one a write fell in is dropped with those after it. `StorageEngine`'s `Drop` stops and joins it
  (`blocks::stop_sealer`) before the database closes, as it joins the
  column-family droppers: a thread still holding a collection at exit is
  what crashed `rbac_admin_endpoints_tests`. After a restart nothing is
  queued until a write: `POST …/blocks/seal` seals what is left.
- **The newest row of a series** (`FILTER p.series == x SORT p.time DESC
  LIMIT 1`, the small sorted read of the driver) is answered from the
  blocks by `block_scan::newest_from_blocks` when they hold every
  document (`tail_is_empty`, no gap, every block checked and in memory),
  the series is the blocks' one string column and the row is the only one
  at its instant: ties are ordered by key, which a block does not hold,
  so a tie, like any FILTER the row fails, is the index's to answer. It
  must return what the index walk returns
  (`the_newest_point_of_a_series_comes_from_the_blocks`), calls
  `note_range_read`, and sits behind the guards of `sorted_read_target`.
- **A row query reads only the ranges that may hold its rows**
  (`block_scan::block_pruned_docs`, from the FOR scan in `clauses.rs`):
  a block whose times or series say that none of its rows can pass the
  leading FILTERs is passed over, and the documents of every other range
  are read as the ordinary scan reads them, for the FILTER clauses to run
  on. A block does not hold its rows' keys, so it can spare a read and
  never answer for a row: the bounds read from the FILTERs
  (`row_bounds`) may keep too much and must never keep too little. A
  conjunct it does not read is simply left to the FILTER; a new one it
  reads has to be exact for every document a block with columns can hold
  (a time that is not an integer makes its block opaque, which is read).
  It steps aside at the guards of the ordinary scan and calls
  `note_range_read`; `column_blocks_tests` runs each query both ways and
  checks with `BLOCKS_PASSED_OVER` that blocks were spared.
- **An unindexed scan checks its leading FILTERs on the stored bytes**,
  on any collection (the same `block_pruned_docs`, which returns a
  `PrunedScan`): the longest run of leading FILTERs that compiles to
  `TypedFilters` (`compile_unsorted`) is checked on each document, and one
  it rejects is not decoded. The FILTER clauses still run on what is
  returned, so the check may keep too much (a document it cannot read is
  kept) and must never keep too little: `TypedFilters` has to stay what the
  evaluator answers for the same expression. A FILTER behind one that does
  not compile is never checked there: the one before it may fail the query
  on a row this would have dropped. It does nothing under a scan limit
  (which counts rows before the FILTERs), and steps aside at the same
  guards. `tests/filter_on_bytes_tests.rs` runs each query with the typed
  reads on and off (`with_typed_collect`).
- Blocks are local to a node: not replicated, not in a full sync, not
  dumped. The definition is not replicated either; declare it on each node.

## Configuration

| Variable | Default | Effect |
|---|---|---|
| `SOLIDB_COLUMN_BLOCKS_MB` | 1024 | What the columns kept in memory may take, for the whole process. Past it a block's columns are read from disk at each use. |
