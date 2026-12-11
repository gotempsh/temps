#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Combines the per-architecture daemon images, each built and smoke-tested on a
# runner of its own architecture and pushed by digest only, into the published
# multi-architecture image, and writes `digest=<index digest>` to
# $GITHUB_OUTPUT.
#
# Usage: daemon-image-index.sh <directory holding files named amd64 and arm64>
# Environment:
#   IMAGE_REPOSITORY  ghcr.io/<owner>/<repository>
#   PUBLISH           "true" to create and tag the index; anything else is a
#                     dry run, which pushed nothing
#   TAGS              comma-separated tags for the index (required to publish)
#   GITHUB_OUTPUT     file the digest is appended to
set -euo pipefail

directory="${1:?usage: daemon-image-index.sh <digest directory>}"
: "${IMAGE_REPOSITORY:?IMAGE_REPOSITORY is required}"
: "${PUBLISH:?PUBLISH is required}"
: "${GITHUB_OUTPUT:?GITHUB_OUTPUT is required}"

# Both architectures, or nothing: a missing file means that architecture's
# build or smoke test did not pass, so no tag may point at the other one.
sources=()
for arch in amd64 arm64; do
  file="$directory/$arch"
  if [[ ! -f "$file" ]]; then
    echo "::error::No verified linux/$arch digest for $IMAGE_REPOSITORY in $directory" >&2
    exit 1
  fi
  digest="$(tr -d '[:space:]' < "$file")"
  if [[ ! "$digest" =~ ^sha256:[a-f0-9]{64}$ ]]; then
    echo "::error::Invalid linux/$arch digest for $IMAGE_REPOSITORY: '$digest'" >&2
    exit 1
  fi
  sources+=("$IMAGE_REPOSITORY@$digest")
done

if [[ "$PUBLISH" != "true" ]]; then
  # A dry run pushed nothing, so there is no index to create. Record a
  # deterministic digest of the two verified architectures instead; the
  # release manifest checks registry contents only when it publishes.
  digest="sha256:$(printf '%s\n' "${sources[@]}" | sha256sum | cut -d' ' -f1)"
  echo "Dry run: ${sources[*]} -> $digest"
  echo "digest=$digest" >> "$GITHUB_OUTPUT"
  exit 0
fi

: "${TAGS:?TAGS is required to publish}"
IFS=',' read -r -a requested <<< "$TAGS"
tags=()
for tag in "${requested[@]}"; do
  [[ -n "$tag" ]] && tags+=("$tag")
done
if (( ${#tags[@]} == 0 )); then
  echo "::error::No tags to publish $IMAGE_REPOSITORY under" >&2
  exit 1
fi

arguments=()
for tag in "${tags[@]}"; do
  arguments+=(--tag "$tag")
done
# The digest comes from this run's own create result, never from reading a
# tag back: another run publishing the same commit could move the tag.
metadata="$(mktemp)"
trap 'rm -f "$metadata"' EXIT
docker buildx imagetools create --metadata-file "$metadata" "${arguments[@]}" "${sources[@]}"
digest="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["containerimage.descriptor"]["digest"])' "$metadata" 2>/dev/null || true)"
if [[ ! "$digest" =~ ^sha256:[a-f0-9]{64}$ ]]; then
  echo "::error::Cannot read the digest of the index just published for ${tags[0]} (got '$digest')" >&2
  exit 1
fi
echo "Published ${tags[*]} -> $digest"
echo "digest=$digest" >> "$GITHUB_OUTPUT"
