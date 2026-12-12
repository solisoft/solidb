# Integrity review

Run `scripts/check_integrity_matrix.sh` from a checkout with Cargo dependencies cached.
It names the local CI targets explicitly. Run `scripts/check_cluster_compose.sh` with
Docker Compose and Python to inspect the effective process arguments without starting services.
Use disposable data directories, distinct ports and disposable credentials for live checks.

| Component | Independent check | Test location |
| --- | --- | --- |
| Storage, WAL, transactions | Compare acknowledged writes with reopened state, compare transaction visibility across clients | storage, transactions, counter_full_durability_tests, faults/ci.sh |
| Sharding, replication, indexing | Race explicit keys, reorder DDL, change schemas after creation, count primary acknowledgements | cluster, tools/{integrity,shard_validation}_tests.rs |
| SQL and SDBQL | Compare nullable predicates and aggregates to a reference, exercise mutations and planner changes | solidb-sql, sdbql, sdbql_auto_index_tests |
| Columnar, Arrow, time series | Compare block and document results, vary partitions and pruning | arrow, columnar*, column_blocks_tests, stream_window_tests, timeseries_prune_tests |
| Search, vectors, job queue | Compare global neighbours with per-shard results, race embedding updates with user writes | search, vector_text_search_tests, cluster, server library |
| Backup and recovery | Read restored keys and metadata, interrupt export, reject incomplete acknowledgements | tools, cluster/coordinator_batch_tests.rs |
| HTTP, metrics, scripts | Check response bodies and status, run Lua and metrics regression tests | http_api, lua, metrics_auth_tests |
| Drivers, pools and SDKs | Check transaction ownership, failed connection cleanup and shared conformance cases | driver_*, clients/js-client/tests, clients/conformance |
| Admin and documentation | Run Soli tests with coverage in isolated copies, replay changed examples, check changelog sync | admin, doc, scripts/check_docs_sync.sh |
| Packaging | Check rendered cluster arguments and compare node identities with declared peers | scripts/check_cluster_compose.sh |

A pass records what actually ran. Retain the failing example, fix it, test it,
update the user guide and both changelogs, and commit separately. Restart the
three-pass count for every confirmed defect. Vary inputs or paths between passes.
An ignored test, an unavailable platform and a physical power cut remain outside
the evidence until exercised.

## Review log

- Initial sweep, through `16dd98be`. Sixteen corrections cover distributed imports,
  exports, truncation, validation, explicit keys, uniqueness, vector ranking, SDBQL
  batch errors, stale embeddings, record framing, batch counts and zone routing during
  restore, JavaScript transactions and connections, Compose and the vector example.
  The tools suite passed all 30 cases after the final changes. A live rejected
  three-row INSERT changed from HTTP 200 to HTTP 400 with counts of zero and three.
  Compose rendered one executable and two peer flags for each of three nodes.
  The vector example returned HTTP 200 after the route change.
  Seed 121200 passed both process crash modes, corruption and five isolation
  checks. Seven distributed scenarios reported zero violations, including
  primary loss and process termination during resharding and rebalancing.
  The initial 27 Rust targets ran during editing. Recheck the committed tree
  before using any count as the result for this revision.
- Follow-up through `3999c2f1`. Seed 121201 passed process failures, corruption
  and isolation. All 91 SQL comparisons with SQLite agreed for nullable integer
  comparisons, grouping, aggregate functions and text LIKE patterns. Numeric
  coercion for LIKE differs between engines and is outside this comparison.
  A five-key restore had five readable keys. Cross-checking mutation results
  with scans exposed physical shard IDs in OLD and NEW. The 16 sharded mutation
  tests and a live replay passed after correction. The previously omitted Python
  transaction tests exposed a stale assertion and a follow-on failure. All 11
  Python tests and the Go suite passed after correction. PHP needs CI.
  Restart the clean-pass count.
- Clean pass 1. Run `python3 scripts/check_shard_results.py --seed 22` against
  the CI binary. Four shards and a standalone collection matched the model
  for 72 vector searches, 120 writes and 12 ordered scans. Seed 121202 passed
  crash, corruption and isolation checks. JavaScript, Python, Ruby and Go
  conformance passed. Admin passed 26 files at 93.4% coverage and documentation
  passed five at 93.3%. No new discrepancy in this pass.
- Clean pass 2. Seeds 23, 24 and 25 exercised five, two and three shards.
  The same oracle passed 216 rankings, 360 mutations and 36 scans. A separate
  four-shard dump with seven tenant values preserved the custom routing key,
  all 70 keys, nested data, Unicode strings and creation timestamps. A second
  set of 91 SQL comparisons included negative numbers, zeroes and repeated
  nulls. Seed 121203 passed the fault harness. JavaScript, Go and Python client
  suites and the rendered Compose configuration passed. No new discrepancy.
- Clean pass 3. The final targeted Rust matrix ran 37 targets with 4,963
  passed, zero failed and 19 ignored by the harness. Seed 121204 ran six
  process-kill cycles per durability mode, corruption and five isolation paths
  successfully. Eighty JavaScript transaction races across pool sizes 1, 2,
  4 and 8 each allowed one begin among six contenders. Clippy passed for the
  server, storage, cluster and SDBQL. The server and backup tools passed
  cargo check with only engine-solistore enabled. Ten Kubernetes manifests
  parsed and embedded shell commands passed syntax checks. No cluster was
  deployed. No new issue was confirmed in the last three passes.
