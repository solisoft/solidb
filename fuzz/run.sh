#!/usr/bin/env bash
# Run every fuzz target in turn for FUZZ_SECONDS (60) each, from the corpus
# in fuzz/corpus/<target> (kept between runs); a crash fails the run (card
# #1178). Its input lands in fuzz/artifacts/<target>/; reproduce with
#   cargo fuzz run <target> fuzz/artifacts/<target>/<file>
# The cargo on PATH must be a nightly one (cargo-fuzz needs it): CI installs
# nightly as the default; elsewhere run it as `RUSTUP_TOOLCHAIN=nightly
# fuzz/run.sh`, or with a nightly toolchain's bin first on PATH.
#
# Without AddressSanitizer (`--sanitizer none`): the solidb library links
# jemalloc as the process's `malloc` (unprefixed, see Cargo.toml), and ASan
# replacing `malloc` too crashes every target before its first input. What
# the targets look for in safe Rust (panics, hangs, unbounded allocation)
# needs no sanitizer.
set -euo pipefail
cd "$(dirname "$0")/.."
SECONDS_EACH=${FUZZ_SECONDS:-60}
status=0
# Every target in one build: cargo links them side by side, where building
# them one by one in the loop below repeated the work for each.
cargo fuzz build --sanitizer none
for target in $(cargo fuzz list); do
  mkdir -p "fuzz/corpus/$target"
  echo "::group::$target ($SECONDS_EACH s)"
  if ! cargo fuzz run --sanitizer none "$target" "fuzz/corpus/$target" -- \
      -max_total_time="$SECONDS_EACH" -rss_limit_mb=4096 -timeout=10; then
    echo "::error title=fuzz::$target crashed; the input is in fuzz/artifacts/$target"
    status=1
  fi
  echo "::endgroup::"
done
exit $status
