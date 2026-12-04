#!/usr/bin/env bash
# The short pass of the fault harness: a few kill -9 cycles on each
# durability mode, then a few seconds of the isolation workload on each
# path, and the damaged-file pass. What the `faults` CI job runs (card
# #864); the long runs of the
# README are still made by hand.
#
#   faults/ci.sh <solidb binary> [<solidb-faults binary>] [<output dir>]
#
# FAULTS_CYCLES (4), FAULTS_SECS (5) and FAULTS_SEED (random, printed) set
# its length and make a failure repeatable; FAULTS_CLUSTER=1 adds the
# cluster scenarios, FAULTS_SHARDS=1 the shard ones, FAULTS_ZONES=1 the
# zone ones, FAULTS_OLD_BIN=<previous release's solidb> a rolling upgrade. Exit status 1 when a
# run found a violation or an anomaly, or did not complete; the output
# directory then holds each failed run's report, history and server log.
set -uo pipefail

BIN=${1:?usage: faults/ci.sh <solidb binary> [<solidb-faults binary>] [<output dir>]}
HARNESS=${2:-$(dirname "$0")/target/release/solidb-faults}
OUT=${3:-$(mktemp -d)}
CYCLES=${FAULTS_CYCLES:-4}
SECS=${FAULTS_SECS:-5}
SEED=${FAULTS_SEED:-$((RANDOM + 1))}
PORT=${FAULTS_PORT:-6900}

BIN=$(realpath "$BIN")
HARNESS=$(realpath "$HARNESS")
mkdir -p "$OUT"
OUT=$(realpath "$OUT")
echo "[faults] seed $SEED, $CYCLES cycles, $SECS s of isolation; output in $OUT"

failed=0
run() { # name, then the harness's arguments
  local name=$1
  shift
  if "$HARNESS" "$@" --bin "$BIN" --port "$PORT" --seed "$SEED" \
    --data "$OUT/$name" >"$OUT/$name.report" 2>"$OUT/$name.log"; then
    echo "[faults] ok      $name"
    # Kept only for a run that failed: a history is tens of megabytes.
    rm -rf "$OUT/$name" "$OUT/$name.history.json"
  else
    echo "[faults] FAILED  $name (exit $?)"
    tail -n 20 "$OUT/$name.log"
    failed=1
  fi
}

for config in "solistore eventual" "solistore full"; do
  read -r engine durability <<<"$config"
  run "crash-$engine-$durability" crash --engine "$engine" --durability "$durability" \
    --cycles "$CYCLES" --min-ms 500 --max-ms 1500 --out "$OUT/crash-$engine-$durability.jsonl"
done

# Damaged files after a stop: a torn and a flipped log, a flipped table
# (card #1179). A few seconds.
run "corrupt-solistore" corrupt --engine solistore --kinds all --docs 3000 \
  --out "$OUT/corrupt-solistore.jsonl"

for config in "solistore cursor read_committed" "solistore sdbql read_committed" \
  "solistore sdbql serializable" "solistore doc serializable" \
  "solistore driver serializable"; do
  read -r engine mode level <<<"$config"
  name="isolation-$engine-$mode-$level"
  run "$name" isolation --engine "$engine" --mode "$mode" --isolation "$level" \
    --secs "$SECS" --history "$OUT/$name.history.json"
done

# The cluster scenarios take about ten minutes (they pass since cards
# #1079–#1086): run them with FAULTS_CLUSTER=1.
if [ "${FAULTS_CLUSTER:-0}" = 1 ]; then
  run "cluster-solistore" cluster --engine solistore --scenarios all \
    --out "$OUT/cluster-solistore.jsonl"
fi

# The shard scenarios, about five minutes (they pass since cards
# #1091–#1096): FAULTS_SHARDS=1.
if [ "${FAULTS_SHARDS:-0}" = 1 ]; then
  run "shards-solistore" shards --engine solistore --scenarios all \
    --out "$OUT/shards-solistore.jsonl"
fi

# A rolling upgrade from the previous release (card #1214): every node
# starts on it, then each is restarted on this build. FAULTS_OLD_BIN names
# that release's solidb; the sharded twin too (it passes since card #1240).
if [ -n "${FAULTS_OLD_BIN:-}" ]; then
  run "upgrade-solistore" cluster --engine solistore --scenarios rolling-upgrade \
    --old-bin "$(realpath "$FAULTS_OLD_BIN")" --out "$OUT/upgrade-solistore.jsonl"
  run "shard-upgrade-solistore" shards --engine solistore --scenarios shard-rolling-upgrade \
    --old-bin "$(realpath "$FAULTS_OLD_BIN")" --out "$OUT/shard-upgrade-solistore.jsonl"
fi

# Documents kept in their zone, five processes per scenario (card #1130):
# FAULTS_ZONES=1.
if [ "${FAULTS_ZONES:-0}" = 1 ]; then
  run "zones-solistore" zones --engine solistore --scenarios all \
    --out "$OUT/zones-solistore.jsonl"
fi

if [ "$failed" -ne 0 ]; then
  echo "[faults] at least one run failed; repeat with FAULTS_SEED=$SEED"
  exit 1
fi
echo "[faults] every run passed"
