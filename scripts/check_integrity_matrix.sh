#!/usr/bin/env bash
# The normal CI test job already runs these integration targets. For a
# local hardening pass, build only the named targets and stop on failure.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo_args=(--profile ci --offline -j "${CARGO_BUILD_JOBS:-4}" --no-fail-fast)
suites=(arrow cluster column_blocks_tests columnar columnar_blocks_tests
    columnar_memory_tests counter_full_durability_tests driver_client_tests
    driver_client_transaction_tests driver_coverage_tests driver_http_client_tests
    driver_remote_tx_tests http_api lua metrics_auth_tests sdbql sdbql_auto_index_tests search
    storage stream_window_tests timeseries_prune_tests tools transactions
    vector_text_search_tests write_path_tests)
targets=(--lib --bin solidb-dump --bin solidb-restore)
for suite in "${suites[@]}"; do
    targets+=(--test "$suite")
done
cargo test "${cargo_args[@]}" --features lua "${targets[@]}"
cargo test "${cargo_args[@]}" --lib -p solidb-types -p solidb-kv -p solidb-storage \
    -p solidb-cluster -p solidb-sdbql -p solidb-sql -p solidb-cli \
    -p solidb-client -p sdbql-core
scripts/check_docs_sync.sh
cargo fmt --all -- --check
git diff --check
