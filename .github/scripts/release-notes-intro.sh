#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

# Print the hand-written introduction of a release's notes, if it has one.
#
# The generated notes list the commits since the previous release. A release
# that needs more than that (an upgrade path, a support policy, what is
# Stable and what is not) keeps it in docs/release-notes/<tag>.md, and this
# prints it ahead of the generated sections:
#
#   v1.2.3        docs/release-notes/v1.2.3.md
#   v1.2.3-rc.4   docs/release-notes/v1.2.3-rc.4.md, else v1.2.3.md under a
#                 line saying this is a candidate for v1.2.3 and that its
#                 commands take the candidate's tag
#
# A release without such a file prints nothing. A file that still carries the
# `release-notes: draft` marker fails, so notes nobody has approved are never
# published; remove the marker line once they are reviewed.

set -euo pipefail

if [[ "$#" -lt 1 || "$#" -gt 2 ]]; then
  echo "usage: $0 <release-tag> [notes-directory]" >&2
  exit 2
fi

tag="$1"
dir="${2:-docs/release-notes}"

# Only release tags name a notes file; anything else (a dry run on a branch)
# has none, and a ref is never used as a path unless it is one.
tag_pattern='^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$'
rc_pattern='^(v[0-9]+\.[0-9]+\.[0-9]+)-rc\.[0-9]+$'
[[ "$tag" =~ $tag_pattern ]] || exit 0

file="$dir/$tag.md"
candidate_of=""
if [[ ! -f "$file" && "$tag" =~ $rc_pattern ]]; then
  candidate_of="${BASH_REMATCH[1]}"
  file="$dir/$candidate_of.md"
fi
[[ -f "$file" ]] || exit 0

if grep -q 'release-notes: draft' "$file"; then
  echo "::error file=$file::$file is still marked as a draft. Remove its 'release-notes: draft' line once the notes are reviewed." >&2
  exit 1
fi

if [[ -n "$candidate_of" ]]; then
  # The stable notes name the stable version in their commands, which does
  # not exist while this candidate is being tested.
  printf '> **Release candidate.** %s is a candidate for %s. The notes below describe %s as it is planned; anything found in this candidate can still change them. To install or upgrade to this candidate, use `%s` wherever a command below names `%s`.\n\n' \
    "$tag" "$candidate_of" "$candidate_of" "$tag" "$candidate_of"
fi
cat "$file"
printf '\n'
