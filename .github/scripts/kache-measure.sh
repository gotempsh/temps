#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Measurement only, for the "Build Test Binaries (kache measurement)" job in
# rust-tests.yml. Nothing reads its output but the job summary and the log.
#
#   kache-measure.sh build LABEL DIR
#       Builds every test binary in DIR (the same `cargo test --no-run` the
#       real job runs) through kache, with a fresh target directory, and adds
#       a row with the wall time, hit rate, store size and target size.
#   kache-measure.sh pack
#       Packs the store the way actions/cache would (tar + zstd) without
#       uploading it, and reports the archive size and how long packing took.
set -euo pipefail

store=${KACHE_CACHE_DIR:?KACHE_CACHE_DIR must name the kache store}
summary=${GITHUB_STEP_SUMMARY:-/dev/null}
# Every row also goes to the log, which outlives the job summary in the API.
# shellcheck disable=SC2059 # the callers' literal format strings are the point
report() { printf "$@" | tee -a "$summary"; }

gib() { du -s --block-size=1M "$1" 2>/dev/null | awk '{printf "%.1f", $1 / 1024}'; }

case ${1:-} in
  build)
    label=${2:?label}
    dir=${3:?directory}
    rm -rf "$dir/target"
    start=$(date +%s)
    (cd "$dir" && cargo test --no-run --workspace --all-targets)
    elapsed=$(($(date +%s) - start))
    kache stats --last-build | tee "$RUNNER_TEMP/kache-$label.txt"
    hit_rate=$(grep -m1 -E '^\s*Hit rate' "$RUNNER_TEMP/kache-$label.txt" | sed -E 's/^\s*Hit rate\s+//' || true)
    report '| %s | %s | %d min %02d s | %s | %s GiB | %s GiB | %s |\n' \
      "$label" "$(git -C "$dir" rev-parse --short HEAD)" $((elapsed / 60)) $((elapsed % 60)) \
      "${hit_rate:-n/a}" "$(gib "$store")" "$(gib "$dir/target")" \
      "$(df -BG --output=avail / | tail -n 1 | tr -d ' ')"
    ;;
  pack)
    start=$(date +%s)
    bytes=$(tar -C "$store" -cf - . | zstd -T0 -3 -q | wc -c)
    elapsed=$(($(date +%s) - start))
    report '\nStore on disk: %s GiB; tar+zstd -3 archive (what actions/cache would upload): %s GiB, packed in %d s.\n' \
      "$(gib "$store")" "$(awk -v b="$bytes" 'BEGIN { printf "%.1f", b / 1073741824 }')" "$elapsed"
    ;;
  *)
    echo "usage: $0 build LABEL DIR | pack" >&2
    exit 2
    ;;
esac
