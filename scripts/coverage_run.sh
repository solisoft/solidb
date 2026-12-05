#!/usr/bin/env bash
# Line coverage of everything that tests the code (card #1247): every test
# of the workspace, then the server as the fault harness and the Hurl suite
# run it, a separate process the tests never counted. What the nightly
# `coverage` job runs; run it by hand the same way (it needs cargo-llvm-cov
# and llvm-tools-preview).
#
#   scripts/coverage_run.sh [<output dir>]
#
# Writes <output dir>/cov.json (summary), coverage.lcov, coverage-html/ and
# coverage.md (scripts/coverage_summary.py). Exit status 1 when a test, a
# fault run or the Hurl suite failed; the report is written either way.
#
# One instrumented build serves all three. Its counters live in memory
# mapped onto the profile file (LLVM's continuous mode), so a server the
# harness kills with SIGKILL still leaves what it ran; without it, only a
# process that exits writes its profile. A profile cut mid-write by a kill
# is unreadable and left out of the report (the count is printed).
#
# COVERAGE_FAULTS=0 skips the fault harness, COVERAGE_HURL=0 the Hurl suite
# (it runs when `hurl` is on the PATH).
set -uo pipefail

OUT=$(realpath -m "${1:-coverage-out}")
mkdir -p "$OUT"
cd "$(dirname "$0")/.."

eval "$(cargo llvm-cov show-env --sh 2>/dev/null)"
# The continuous mode: counters relocated at run time onto the mapped file
# (`%c`); it does not combine with the merge pool (`%m`), so one file per
# process.
export __CARGO_LLVM_COV_RUSTC_WRAPPER_RUSTFLAGS="$__CARGO_LLVM_COV_RUSTC_WRAPPER_RUSTFLAGS"$'\x1f'"-Cllvm-args=-runtime-counter-relocation"
export LLVM_PROFILE_FILE="$CARGO_LLVM_COV_TARGET_DIR/solidb-%p%c.profraw"
# A target/ restored from CI's cache has no CACHEDIR.TAG, and `clean` then
# refuses it: the previous run's profiles and instrumented objects stayed,
# and llvm-cov dropped the counts of 1,301 functions whose stale record it
# met first ("mismatched data"). The tag lets it clean; a failure stops.
mkdir -p "$CARGO_LLVM_COV_TARGET_DIR"
[ -f "$CARGO_LLVM_COV_TARGET_DIR/CACHEDIR.TAG" ] ||
  printf 'Signature: 8a477f597d28d172789f06886806bc55\n' >"$CARGO_LLVM_COV_TARGET_DIR/CACHEDIR.TAG"
cargo llvm-cov clean --workspace || {
  echo "[coverage] cannot clean $CARGO_LLVM_COV_TARGET_DIR" >&2
  exit 1
}
rm -f "$CARGO_LLVM_COV_TARGET_DIR"/*.profraw

status=0
step() { # name, command...
  local name=$1
  shift
  echo "::group::$name"
  if ! "$@"; then
    echo "[coverage] FAILED: $name"
    status=1
  fi
  echo "::endgroup::"
}

# The fault harness runs here for what it covers. Its verdict is the
# `faults-long` job's: some of its checks are timings (a writer elected
# within 12 s), which an instrumented server misses for being slower. A
# violation is reported, not counted as a failure of this pass.
measure() { # name, command...
  local name=$1
  shift
  echo "::group::$name"
  if ! "$@"; then
    echo "::warning title=coverage::$name reported a violation under instrumentation (judged by faults-long)"
  fi
  echo "::endgroup::"
}

# The workspace crates' own tests (the root `cargo test` of ci.yml does not
# run them), then the `solidb` package's harnesses as ci.yml runs them. The
# second also builds target/ci/solidb, the instrumented server below.
step "crate tests" cargo test --profile ci --no-fail-fast \
  -p solidb-types -p solidb-kv -p solidb-storage -p solidb-cluster \
  -p solidb-sdbql -p solidb-sql -p solidb-cli -p solidb-client -p sdbql-core \
  --lib --tests
step "solidb tests" cargo test --profile ci --no-fail-fast --features lua --lib --bins --tests

BIN="$CARGO_LLVM_COV_TARGET_DIR/ci/solidb"
if [ "${COVERAGE_FAULTS:-1}" = 1 ]; then
  # The harness itself is not measured: built without the wrapper.
  step "fault harness build" env -u RUSTC_WRAPPER -u LLVM_PROFILE_FILE -u CARGO_LLVM_COV \
    cargo build --release --manifest-path faults/Cargo.toml
  measure "fault harness" env FAULTS_CLUSTER=1 FAULTS_SHARDS=1 FAULTS_ZONES=1 \
    faults/ci.sh "$BIN" faults/target/release/solidb-faults "$OUT/faults-out"
fi
if [ "${COVERAGE_HURL:-1}" = 1 ] && command -v hurl >/dev/null; then
  step "hurl suite" env SOLIDB_BIN="$BIN" tests/hurl/run.sh
fi

# A profile a kill cut short makes the whole merge fail: leave it out.
profdata=$(find "$(rustc --print sysroot)" -name llvm-profdata -type f | head -1)
dropped=0
for f in "$CARGO_LLVM_COV_TARGET_DIR"/*.profraw; do
  if ! "$profdata" show "$f" >/dev/null 2>&1; then
    rm -f "$f"
    dropped=$((dropped + 1))
  fi
done
echo "[coverage] $dropped unreadable profile(s) left out"

# --workspace: without it the report keeps the root package's files only.
cargo llvm-cov report --workspace --profile ci --json --summary-only --output-path "$OUT/cov.json"
cargo llvm-cov report --workspace --profile ci --lcov --output-path "$OUT/coverage.lcov"
cargo llvm-cov report --workspace --profile ci --html --output-dir "$OUT/coverage-html"
python3 scripts/coverage_summary.py "$OUT/cov.json" >"$OUT/coverage.md"
grep -F "**total**" "$OUT/coverage.md"
exit $status
