#!/usr/bin/env bash
# cargo-mutants on the modules where a wrong line costs the most (card #1188).
#
#   scripts/mutants.sh MODULE OUT_DIR
#
# MODULE is one of the names below; each names a package, its files and the
# tests that guard them (the package's own unit tests: the root crate's
# integration harnesses would make each mutant a ten-minute build). Writes
# OUT_DIR/MODULE/ (cargo-mutants' mutants.out) and OUT_DIR/MODULE.score:
#
#   module caught missed timeout unviable score
#
# score = caught / (caught + missed), in percent: what the tests would
# notice if the line were wrong. The surviving mutants are in
# OUT_DIR/MODULE/mutants.out/missed.txt; each needs a test that kills it,
# or `#[mutants::skip]` with the reason it is equivalent.
#
# Env: MUTANTS_TIMEOUT (seconds a test run may take, default 300),
# MUTANTS_JOBS (parallel builds, default 2), MUTANTS_SHARD (`k/n`: this run
# tests the k-th of n parts of the module's mutants; the score file is then
# MODULE.k.score, and the summary adds the parts up).
set -uo pipefail

MODULE=$1
OUT=$2
TIMEOUT=${MUTANTS_TIMEOUT:-300}
JOBS=${MUTANTS_JOBS:-2}

case "$MODULE" in
  codec)
    PKG=solidb-storage
    FILES=(crates/solidb-storage/src/storage/codec.rs) ;;
  index)
    PKG=solidb-storage
    FILES=(crates/solidb-storage/src/storage/index.rs) ;;
  transaction)
    PKG=solidb-storage
    FILES=(crates/solidb-storage/src/transaction/*.rs) ;;
  constraints)
    PKG=solidb-storage
    FILES=(crates/solidb-storage/src/storage/unique_arbiter.rs
      crates/solidb-storage/src/storage/foreign_keys.rs
      crates/solidb-storage/src/storage/counters.rs) ;;
  aggregation)
    PKG=solidb-sdbql
    FILES=(crates/solidb-sdbql/src/sdbql/executor/aggregation.rs) ;;
  guards)
    PKG=solidb-sdbql
    FILES=(crates/solidb-sdbql/src/sdbql/executor/execution/guards.rs
      crates/solidb-sdbql/src/sdbql/executor/const_fold.rs) ;;
  sync)
    # Everything in sync/ but the network and replication paths, which
    # `sync-net` measures apart (card #1234).
    PKG=solidb-cluster
    FILES=()
    for f in crates/solidb-cluster/src/sync/*.rs; do
      case "$f" in
        */worker.rs|*/transport.rs|*/columnar.rs) ;;
        *) FILES+=("$f") ;;
      esac
    done ;;
  sync-net)
    # The replication worker, its transport and columnar sync: driven
    # through sockets and a second node, so the package's unit tests reach
    # little of them (35 of 448 mutants caught, 8 %, 2026-12-04). They are
    # guarded by the root crate's `cluster` harness and by `faults
    # cluster` / `faults shards`, which cargo-mutants cannot run for each
    # mutant. Measured for the record; the 90 % goal is not theirs (card
    # #1234).
    PKG=solidb-cluster
    FILES=(crates/solidb-cluster/src/sync/worker.rs
      crates/solidb-cluster/src/sync/transport.rs
      crates/solidb-cluster/src/sync/columnar.rs) ;;
  ssrf)
    PKG=solidb-types
    FILES=(crates/solidb-types/src/ssrf.rs crates/solidb-types/src/crypto.rs) ;;
  *)
    echo "unknown module $MODULE" >&2
    exit 2 ;;
esac

NAME=$MODULE
shard=()
if [ -n "${MUTANTS_SHARD:-}" ]; then
  NAME="$MODULE.${MUTANTS_SHARD%/*}"
  shard=(--shard "$MUTANTS_SHARD")
fi
mkdir -p "$OUT/$NAME"
args=()
for f in "${FILES[@]}"; do
  [ -f "$f" ] && args+=(--file "$f")
done
if [ ${#args[@]} -eq 0 ]; then
  echo "$MODULE: none of its files exist" >&2
  exit 2
fi

cargo mutants --package "$PKG" "${args[@]}" "${shard[@]}" --output "$OUT/$NAME" \
  --timeout "$TIMEOUT" --jobs "$JOBS" --profile ci -- --lib
code=$?

d="$OUT/$NAME/mutants.out"
count() { if [ -f "$d/$1.txt" ]; then grep -c . "$d/$1.txt" || true; else echo 0; fi; }
caught=$(count caught)
missed=$(count missed)
timeout=$(count timeout)
unviable=$(count unviable)
score=$(awk -v c="$caught" -v m="$missed" 'BEGIN { if (c + m == 0) print "n/a"; else printf "%.1f", 100 * c / (c + m) }')
echo "$MODULE $caught $missed $timeout $unviable $score" | tee "$OUT/$NAME.score"
# cargo-mutants exits 2 when mutants were missed, 3 on timeouts: that is
# the measure, not a failure of the run. 1 or 4 is.
case $code in 0 | 2 | 3) exit 0 ;; *) exit "$code" ;; esac
