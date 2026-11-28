#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

# Measure one app reached three ways, from the machine this runs on
# (ADR-119, "The real run"). Needs only curl and awk.
#
#   EDGE_URL=https://app-edge.example.com \
#   CDN_URL=https://app-cdn.example.com \
#   ORIGIN_URL=https://app-origin.example.com \
#   STATIC_PATHS_FILE=assets.txt \
#   DYNAMIC_PATH=/api/health \
#   tools/edge-bench/real/measure.sh
#
# EDGE_URL    the app through a Temps edge (the name your GeoDNS steers).
# CDN_URL     the same app through the CDN's proxied record.
# ORIGIN_URL  the same app with no edge and no CDN (optional).
# STATIC_PATHS_FILE  one content-hashed asset path per line, from the
#             deployment that just went live. Each path is requested once
#             per target for the "first visit" numbers, so run this once,
#             right after a deploy, before anything else requests them.
# DYNAMIC_PATH  a path the app never lets a shared cache keep.
# RUNS        samples per measurement (default 20).
# IDLE_SECONDS  pause before each dynamic "idle" sample (default 60), so
#             the CDN's and the edge's origin connections go cold the way
#             they do for a site with little traffic.
#
# Every sample uses a new connection. Output is a Markdown table in
# milliseconds: connect (TCP), tls (TCP + TLS), ttfb, total; p50 / p95.

set -euo pipefail

: "${EDGE_URL:?set EDGE_URL to the app's address through a Temps edge}"
: "${CDN_URL:?set CDN_URL to the app's address through the CDN}"
: "${STATIC_PATHS_FILE:?set STATIC_PATHS_FILE to a file of asset paths, one per line}"
: "${DYNAMIC_PATH:?set DYNAMIC_PATH to a path that is never cached}"
ORIGIN_URL="${ORIGIN_URL:-}"
RUNS="${RUNS:-20}"
IDLE_SECONDS="${IDLE_SECONDS:-60}"

if [ ! -r "$STATIC_PATHS_FILE" ]; then
  echo "cannot read $STATIC_PATHS_FILE" >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# One request on a new connection. Prints
# "connect tls ttfb total status cache" with times in milliseconds.
# It accepts what every browser accepts, whatever this curl was built with:
# a cache keeps one copy per set of accepted encodings, and the edge
# pre-warms the one browsers ask for.
sample() {
  curl --silent --show-error --output /dev/null \
    --header 'Accept-Encoding: gzip, br' \
    --max-time 30 \
    --write-out '%{time_connect} %{time_appconnect} %{time_starttransfer} %{time_total} %{http_code} %header{x-temps-cache}%header{cf-cache-status}\n' \
    "$1" |
    awk '{ printf "%.1f %.1f %.1f %.1f %s %s\n", $1*1000, $2*1000, $3*1000, $4*1000, $5, ($6 == "" ? "-" : $6) }'
}

# p50 and p95 of column $2 of file $1.
percentiles() {
  sort -n -k "$2" "$1" | awk -v column="$2" '
    { values[NR] = $column }
    END {
      if (NR == 0) { printf "n/a"; exit }
      p50 = values[int((NR - 1) * 0.50 + 0.5) + 1]
      p95 = values[int((NR - 1) * 0.95 + 0.5) + 1]
      printf "%.0f / %.0f", p50, p95
    }'
}

row() {
  # $1 label, $2 target name, $3 samples file
  local caches
  caches="$(awk '{ print $6 }' "$3" | sort | uniq -c | awk '{ printf "%s×%s ", $1, $2 }')"
  local failed
  failed="$(awk '$5 != 200 { n++ } END { print n + 0 }' "$3")"
  printf '| %s | %s | %s | %s | %s | %s | %s | %s |\n' \
    "$1" "$2" \
    "$(percentiles "$3" 1)" "$(percentiles "$3" 2)" \
    "$(percentiles "$3" 3)" "$(percentiles "$3" 4)" \
    "${caches:-}" "$failed"
}

targets=("edge:$EDGE_URL" "cdn:$CDN_URL")
if [ -n "$ORIGIN_URL" ]; then
  targets+=("origin:$ORIGIN_URL")
fi

echo "Measured from $(uname -sm) at $(date -u +%Y-%m-%dT%H:%M:%SZ), $RUNS samples."
echo
echo '| Request | Through | connect p50 / p95 | tls p50 / p95 | TTFB p50 / p95 | total p50 / p95 | cache | not 200 |'
echo '|---|---|---|---|---|---|---|---|'

for target in "${targets[@]}"; do
  name="${target%%:*}"
  base="${target#*:}"
  base="${base%/}"

  # 1. First visit after a deploy: each asset once.
  out="$work/$name-first"
  : >"$out"
  while IFS= read -r path; do
    [ -n "$path" ] || continue
    sample "$base$path" >>"$out"
  done <"$STATIC_PATHS_FILE"
  row "Static, first visit after deploy" "$name" "$out"

  # 2. Repeat: the same assets again.
  out="$work/$name-repeat"
  : >"$out"
  while IFS= read -r path; do
    [ -n "$path" ] || continue
    sample "$base$path" >>"$out"
  done <"$STATIC_PATHS_FILE"
  row "Static, repeat" "$name" "$out"

  # 3. Dynamic, back to back.
  out="$work/$name-dynamic"
  : >"$out"
  for _ in $(seq "$RUNS"); do
    sample "$base$DYNAMIC_PATH" >>"$out"
  done
  row "Dynamic, busy" "$name" "$out"
done

# 4. Dynamic after idle: one sample per target per pause, so the three
# targets are measured under the same conditions and the whole run takes
# RUNS pauses, not RUNS pauses per target.
for target in "${targets[@]}"; do
  : >"$work/${target%%:*}-idle"
done
for _ in $(seq "$RUNS"); do
  sleep "$IDLE_SECONDS"
  for target in "${targets[@]}"; do
    name="${target%%:*}"
    base="${target#*:}"
    sample "${base%/}$DYNAMIC_PATH" >>"$work/$name-idle"
  done
done
for target in "${targets[@]}"; do
  name="${target%%:*}"
  row "Dynamic, after ${IDLE_SECONDS}s idle" "$name" "$work/$name-idle"
done
