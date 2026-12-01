#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

# Tests for release-notes-intro.sh, and that release.yml publishes its output.

set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
intro="$root/.github/scripts/release-notes-intro.sh"
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

printf '# Example 1.2.3\n\nUpgrade notes.\n' >"$dir/v1.2.3.md"
printf '# Candidate four\n' >"$dir/v1.2.3-rc.4.md"
printf '<!-- release-notes: draft -->\n# Example 2.0.0\n' >"$dir/v2.0.0.md"

# A stable release prints its own file, unchanged.
out="$("$intro" v1.2.3 "$dir")"
[[ "$out" == $'# Example 1.2.3\n\nUpgrade notes.' ]] || fail "stable notes were altered: $out"

# A candidate without its own file gets the stable notes under a candidate line.
out="$("$intro" v1.2.3-rc.1 "$dir")"
[[ "$out" == '> **Release candidate.** v1.2.3-rc.1 is a candidate for v1.2.3.'* ]] ||
  fail "a candidate must say so first: $out"
[[ "$out" == *'use `v1.2.3-rc.1` wherever a command below names `v1.2.3`.'* ]] ||
  fail "a candidate must say which tag its commands take: $out"
[[ "$out" == *$'\n\n# Example 1.2.3\n\nUpgrade notes.' ]] || fail "a candidate must carry the stable notes: $out"

# A candidate with its own file uses that file only.
out="$("$intro" v1.2.3-rc.4 "$dir")"
[[ "$out" == '# Candidate four' ]] || fail "a candidate's own notes must win: $out"

# Releases without notes, other prereleases and non-release refs print nothing.
for ref in v9.9.9 v9.9.9-rc.1 v1.2.3-beta.7 v1.2.3-nightly.20260101.abcdef0 main ../v1.2.3 libraries/v1.2.3-beta.1; do
  out="$("$intro" "$ref" "$dir")" || fail "$ref must not fail"
  [[ -z "$out" ]] || fail "$ref must print nothing, got: $out"
done

# Draft notes are refused for the release and for its candidates.
for ref in v2.0.0 v2.0.0-rc.1; do
  if out="$("$intro" "$ref" "$dir" 2>&1)"; then
    fail "$ref published draft notes"
  fi
  [[ "$out" == *"still marked as a draft"* ]] || fail "$ref must explain the refusal: $out"
done

if "$intro" >/dev/null 2>&1; then fail "a missing tag must be a usage error"; fi

# Every notes file in the repository is named after a release tag.
shopt -s nullglob
for file in "$root"/docs/release-notes/*.md; do
  name="$(basename "$file" .md)"
  [[ "$name" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] ||
    fail "docs/release-notes/$name.md is not named after a release tag, so no release would publish it"
done

# release.yml refuses draft notes before building anything, and publishes the
# introduction ahead of the generated sections.
ruby - "$root/.github/workflows/release.yml" <<'RUBY'
require "yaml"
release = YAML.load_file(ARGV.fetch(0))
call = '.github/scripts/release-notes-intro.sh "$RELEASE_TAG"'
validate = release.dig("jobs", "validate-release-ref", "steps")
abort "FAIL: draft release notes must be refused before anything is built" unless
  validate.any? { |step| step.fetch("run", "").include?("#{call} >/dev/null") }
notes = release.dig("jobs").values.flat_map { |job| job.fetch("steps", []) }
  .find { |step| step["name"] == "Create release notes file" }
run = notes.fetch("run")
abort "FAIL: the release notes must start with the hand-written introduction" unless
  run.include?(call) && run.index(call) < run.index('echo "## Changes"')
abort "FAIL: a dry run on a branch must not read release notes named like the branch" unless
  run.index('if [[ "$REF_TYPE" == "tag" ]]; then') < run.index(call) &&
  notes.dig("env", "REF_TYPE") == "${{ github.ref_type }}"
RUBY

echo "release notes introduction tests passed"
