#!/usr/bin/env bash
# Elle's cycle search over the isolation harness's histories (card #1180).
#
#   faults/elle.sh SOLIDB_BIN HARNESS_BIN ELLE_JAR OUT_DIR
#
# Each path and level the harness drives records a list-append history,
# which elle-cli checks against the model that level promises. One check is
# a control: a read_committed history, which allows anomalies, checked as
# serializable, must be found invalid, or Elle is not looking. The verdict
# of each check is in OUT_DIR/summary.txt; the histories of a failed check
# are kept. Exit 1 when a check fails.
#
# Env: ELLE_SECS (5) seconds of load per history, ELLE_SEED (11),
# ELLE_HEAP (10g) the JVM's heap, ELLE_TIMEOUT (1200) seconds per check.
set -uo pipefail

BIN=$1
HARNESS=$2
JAR=$3
OUT=$4
SECS=${ELLE_SECS:-5}
SEED=${ELLE_SEED:-11}
HEAP=${ELLE_HEAP:-10g}
TIMEOUT=${ELLE_TIMEOUT:-1200}
PORT=6921
mkdir -p "$OUT"
: >"$OUT/summary.txt"
failed=0

# The verdict Elle printed: "true", "false", or "" when it printed none.
# Its result map's `valid?` (JSON or EDN), else a line "<file>\t<valid?>".
verdict() {
  local v
  v=$(grep -oE '"?:?valid\??"?[[:space:]]*:?[[:space:]]*(true|false)' "$1" | head -1 |
    grep -oE '(true|false)$')
  if [ -z "$v" ]; then
    v=$(grep -oE '[[:space:]](true|false)[[:space:]]*$' "$1" | head -1 | grep -oE '(true|false)')
  fi
  echo "$v"
}

# name, mode, level, the Elle model, and whether the history must be valid.
check() {
  local name=$1 mode=$2 level=$3 model=$4 want=$5
  local history="$OUT/$name.history.json"
  if ! "$HARNESS" isolation --bin "$BIN" --mode "$mode" --isolation "$level" \
    --secs "$SECS" --seed "$SEED" --port "$PORT" --data "$OUT/$name.data" \
    --history "$history" >"$OUT/$name.report" 2>"$OUT/$name.log"; then
    echo "FAILED  $name: the harness itself failed (its own anomalies, see $name.report)" |
      tee -a "$OUT/summary.txt"
    failed=1
    return
  fi
  rm -rf "$OUT/$name.data"
  timeout "$TIMEOUT" java -Xmx"$HEAP" -jar "$JAR" -m list-append -f json -v json \
    -c "$model" -b 0 -d "$OUT/$name.elle" "$history" >"$OUT/$name.elle.out" 2>&1
  local code=$?
  local got
  got=$(verdict "$OUT/$name.elle.out")
  # An unclear answer (no verdict printed, or a timeout) is a failure too.
  if [ -z "$got" ]; then
    echo "FAILED  $name: Elle gave no verdict (exit $code)" | tee -a "$OUT/summary.txt"
    tail -n 20 "$OUT/$name.elle.out"
    failed=1
  elif [ "$got" != "$want" ]; then
    echo "FAILED  $name: valid? $got as $model, expected $want (exit $code)" |
      tee -a "$OUT/summary.txt"
    head -c 4000 "$OUT/$name.elle.out"
    echo
    failed=1
  else
    echo "ok      $name: valid? $got as $model" | tee -a "$OUT/summary.txt"
    rm -rf "$history" "$OUT/$name.elle"
  fi
}

# The levels that check reads at commit, the HTTP document path and the
# cursor path (one statement, no transaction) are serializable in these
# histories (faults/README.md, "After card #802").
check sdbql-serializable sdbql serializable serializable true
check sdbql-repeatable_read sdbql repeatable_read serializable true
check doc-serializable doc serializable serializable true
check driver-serializable driver serializable serializable true
check driver-repeatable_read driver repeatable_read serializable true
check cursor-read_committed cursor read_committed serializable true
# The control: read_committed lets a key read twice change (G-single) and
# reads go unchecked (G2). Elle must see it.
check control-sdbql-read_committed sdbql read_committed serializable false

exit $failed
