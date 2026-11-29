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
# CDN_CACHE_HEADER  the response header in which the CDN says whether it
#             answered from its cache (default cf-cache-status; x-cache for
#             several others). A value containing "hit" is a hit; one that
#             says stale, updating, revalidated or refresh is a stored
#             response that is not a plain hit, and fits no row; anything
#             else went to the app.
# RAW_FILE    where every sample is written, one per line, in the order it
#             was taken (default edge-bench-raw-<time>.tsv here).
#
# Every sample uses a new connection. Within each round the targets are
# asked one after another, and the one that goes first changes every round,
# so a change in the client's or the network's load during the run falls on
# all of them alike. RAW_FILE keeps the round and the position of each
# sample.
#
# Output is a Markdown table in milliseconds: connect (TCP), tls (TCP +
# TLS), ttfb, total; p50 / p95. Only samples that answered 200, with the
# whole body, in the cache state the row is about are in those numbers: a
# "first visit" the CDN answered from its cache is not a first visit, a
# dynamic request answered from a stale copy never reached the app, and a
# fast error or a body cut short is not a fast response. The last column
# says whether a row can be compared:
#   ok          every sample counted
#   unverified  the target sent no cache header, so its state is assumed
#   invalid     samples were left out (see the two columns before it)
# The script exits 2 when a row is invalid.

set -euo pipefail

: "${EDGE_URL:?set EDGE_URL to the app's address through a Temps edge}"
: "${CDN_URL:?set CDN_URL to the app's address through the CDN}"
: "${STATIC_PATHS_FILE:?set STATIC_PATHS_FILE to a file of asset paths, one per line}"
: "${DYNAMIC_PATH:?set DYNAMIC_PATH to a path that is never cached}"
ORIGIN_URL="${ORIGIN_URL:-}"
RUNS="${RUNS:-20}"
IDLE_SECONDS="${IDLE_SECONDS:-60}"
CDN_CACHE_HEADER="${CDN_CACHE_HEADER:-cf-cache-status}"
RAW_FILE="${RAW_FILE:-edge-bench-raw-$(date -u +%Y%m%dT%H%M%SZ).tsv}"

if [ ! -r "$STATIC_PATHS_FILE" ]; then
  echo "cannot read $STATIC_PATHS_FILE" >&2
  exit 1
fi

# The targets: name, address, and the header its cache reports in.
names=(edge cdn)
bases=("${EDGE_URL%/}" "${CDN_URL%/}")
cache_headers=(x-temps-cache "$CDN_CACHE_HEADER")
if [ -n "$ORIGIN_URL" ]; then
  names+=(origin)
  bases+=("${ORIGIN_URL%/}")
  cache_headers+=(none)
fi

printf 'phase\tround\tposition\ttarget\tconnect_ms\ttls_ms\tttfb_ms\ttotal_ms\tstatus\tcache\tcurl_exit\n' >"$RAW_FILE"

# One request on a new connection: $1 the URL, $2 the cache header to read
# ("none" for a target without a cache). Prints, tab-separated,
# "connect tls ttfb total status cache curl_exit" with times in
# milliseconds. A request that fails is a sample, not the end of the run:
# status 000 when nothing answered, and curl's own exit status when the
# transfer broke after the status line (a 200 whose body was cut short
# still says 200).
# It accepts what every browser accepts, whatever this curl was built with:
# a cache keeps one copy per set of accepted encodings, and the edge
# pre-warms the one browsers ask for.
sample() {
  local write='%{time_connect} %{time_appconnect} %{time_starttransfer} %{time_total} %{http_code} '
  local out status=0
  if [ "$2" != none ]; then
    write="$write%header{$2}"
  fi
  out="$(curl --silent --show-error --output /dev/null \
    --header 'Accept-Encoding: gzip, br' \
    --max-time 30 \
    --write-out "$write" \
    "$1")" || status=$?
  printf '%s\n' "$out" |
    awk -v curl_exit="$status" '{
      cache = $6
      for (i = 7; i <= NF; i++) cache = cache "_" $i
      printf "%.1f\t%.1f\t%.1f\t%.1f\t%s\t%s\t%s\n", $1*1000, $2*1000, $3*1000, $4*1000, ($5 == "" ? "000" : $5), (cache == "" ? "-" : cache), curl_exit
    }'
}

# One round of a phase: every target once, for path $3. Round $2 starts
# with target $2 modulo the number of targets, so each goes first, second
# and last equally often.
round() {
  local phase="$1" number="$2" path="$3"
  local count="${#names[@]}" position index
  for position in $(seq 0 $((count - 1))); do
    index=$(((number + position) % count))
    printf '%s\t%s\t%s\t%s\t' "$phase" "$number" "$position" "${names[$index]}" >>"$RAW_FILE"
    sample "${bases[$index]}$path" "${cache_headers[$index]}" >>"$RAW_FILE"
  done
}

# The cache state a row is about, for a target: hit, miss, nothit (answered
# by the app, for a response no cache may keep) or any (no cache in front).
expected() {
  local phase="$1" target="$2"
  if [ "$target" = origin ]; then
    echo any
    return
  fi
  case "$phase" in
  # Pre-warmed at the edge; new to the CDN.
  first) if [ "$target" = edge ]; then echo hit; else echo miss; fi ;;
  repeat) echo hit ;;
  *) echo nothit ;;
  esac
}

invalid=0

row() {
  # $1 label, $2 phase, $3 target
  local line
  line="$(awk -F '\t' -v phase="$2" -v target="$3" -v expected="$(expected "$2" "$3")" -v label="$1" '
    function percentile(values, n, p) { return values[int((n - 1) * p + 0.5) + 1] }
    function sorted(values, n,    i, j, held) {
      for (i = 2; i <= n; i++) {
        held = values[i]
        for (j = i - 1; j >= 1 && values[j] > held; j--) values[j + 1] = values[j]
        values[j + 1] = held
      }
    }
    # What a cache header says happened: hit, stored (answered from a copy
    # that is stale, being refreshed or just revalidated: not a plain hit,
    # and not the app either), miss (the app answered) or unknown.
    function state_of(value,    upper) {
      if (value == "-") return "unknown"
      upper = toupper(value)
      if (upper ~ /STALE|UPDATING|REVALIDATED|REFRESH/) return "stored"
      return (upper ~ /HIT/) ? "hit" : "miss"
    }
    $1 == phase && $4 == target {
      total++
      seen[$10]++
      if ($9 != 200 || $11 != 0) { failed++; next }
      state = state_of($10)
      if (expected == "hit" || expected == "miss") {
        if (state == "unknown") unknown++
        else if (state != expected) { wrong++; next }
      } else if (expected == "nothit" && (state == "hit" || state == "stored")) { wrong++; next }
      used++
      connect[used] = $5; tls[used] = $6; ttfb[used] = $7; whole[used] = $8
    }
    END {
      caches = ""
      for (value in seen) caches = caches seen[value] "×" value " "
      verdict = (failed + wrong > 0 || used == 0) ? "invalid" : (unknown > 0 ? "unverified" : "ok")
      if (used == 0) {
        numbers = "n/a | n/a | n/a | n/a"
      } else {
        sorted(connect, used); sorted(tls, used); sorted(ttfb, used); sorted(whole, used)
        numbers = sprintf("%.0f / %.0f | %.0f / %.0f | %.0f / %.0f | %.0f / %.0f", \
          percentile(connect, used, 0.50), percentile(connect, used, 0.95), \
          percentile(tls, used, 0.50), percentile(tls, used, 0.95), \
          percentile(ttfb, used, 0.50), percentile(ttfb, used, 0.95), \
          percentile(whole, used, 0.50), percentile(whole, used, 0.95))
      }
      printf "| %s | %s | %d of %d | %s | %s| %d | %d | %s |\n", \
        label, target, used, total, numbers, caches, failed, wrong, verdict
    }' "$RAW_FILE")"
  echo "$line"
  case "$line" in
  *'| invalid |') invalid=1 ;;
  esac
}

# 1. First visit after a deploy: each asset once per target.
number=0
while IFS= read -r path; do
  [ -n "$path" ] || continue
  round first "$number" "$path"
  number=$((number + 1))
done <"$STATIC_PATHS_FILE"

# 2. Repeat: the same assets again.
number=0
while IFS= read -r path; do
  [ -n "$path" ] || continue
  round repeat "$number" "$path"
  number=$((number + 1))
done <"$STATIC_PATHS_FILE"

# 3. Dynamic, back to back.
for number in $(seq 0 $((RUNS - 1))); do
  round busy "$number" "$DYNAMIC_PATH"
done

# 4. Dynamic after idle: one sample per target per pause, so the whole run
# takes RUNS pauses, not RUNS pauses per target.
for number in $(seq 0 $((RUNS - 1))); do
  sleep "$IDLE_SECONDS"
  round idle "$number" "$DYNAMIC_PATH"
done

echo "Measured from $(uname -sm) at $(date -u +%Y-%m-%dT%H:%M:%SZ), $RUNS samples."
echo
echo '| Request | Through | samples counted | connect p50 / p95 | tls p50 / p95 | TTFB p50 / p95 | total p50 / p95 | cache | not 200 or cut short | wrong cache state | comparable |'
echo '|---|---|---|---|---|---|---|---|---|---|---|'
for target in "${names[@]}"; do
  row "Static, first visit after deploy" first "$target"
  row "Static, repeat" repeat "$target"
  row "Dynamic, busy" busy "$target"
  row "Dynamic, after ${IDLE_SECONDS}s idle" idle "$target"
done
echo
echo "Every sample, in the order taken: $RAW_FILE"
if [ "$invalid" -ne 0 ]; then
  echo "Some rows are invalid: samples were left out because they did not answer 200, were cut short, or were not in the cache state the row is about. Do not compare those rows." >&2
  exit 2
fi
