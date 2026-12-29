#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

set -euo pipefail

repository_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
nightly_workflow="$repository_root/.github/workflows/nightly-release.yml"
release_workflow="$repository_root/.github/workflows/release.yml"
sandbox_workflow="$repository_root/.github/workflows/sandbox-images-beta.yml"
e2e_workflow="$repository_root/.github/workflows/e2e-tests.yml"
rust_tests_workflow="$repository_root/.github/workflows/rust-tests.yml"
decision_script="$repository_root/.github/scripts/nightly-release-decision.sh"
validation_script="$repository_root/.github/scripts/validate-release-ref.sh"

fail() {
  echo "nightly workflow regression: $*" >&2
  exit 1
}

# The no-checkout dispatch job must identify both repository and tag explicitly.
# shellcheck disable=SC2016
grep -Fq -- '--repo "$REPOSITORY"' "$nightly_workflow" ||
  fail "the no-checkout dispatch job cannot identify its repository"

# shellcheck disable=SC2016
grep -Fq -- '--ref "$TAG"' "$nightly_workflow" ||
  fail "nightly tags are not explicitly dispatched to the release workflow"

grep -Fq -- '--field dry_run=false' "$nightly_workflow" ||
  fail "nightly release dispatches would use the safe dry-run default"

# The active-run query must be scoped to the nightly tag, not merely the SHA;
# an unrelated branch dry-run can share the same commit.
# shellcheck disable=SC2016
grep -Fq -- '--branch "$last_nightly_tag"' "$nightly_workflow" ||
  fail "nightly recovery can mistake an unrelated branch run for the release"

grep -A5 -F 'dry_run:' "$release_workflow" | grep -Fq 'default: true' ||
  fail "manual release dispatches must default to a safe dry-run"

tag_aware_dispatch_count="$(
  # The workflow variable must remain literal here.
  # shellcheck disable=SC2016
  grep -Fc 'if [[ "$DRY_RUN" == "true" ]]; then' "$release_workflow"
)"
if [[ "$tag_aware_dispatch_count" -ne 7 ]]; then
  fail "expected release channel and version logic to distinguish dry-runs from tag dispatches"
fi

ruby - "$repository_root" "$nightly_workflow" "$release_workflow" "$sandbox_workflow" "$e2e_workflow" "$rust_tests_workflow" <<'RUBY'
require "yaml"
require "open3"
require "tmpdir"

repository_root = ARGV[0]
nightly = YAML.safe_load(File.read(ARGV[1]), aliases: true)
release = YAML.safe_load(File.read(ARGV[2]), aliases: true)
daemon = YAML.safe_load(File.read(File.join(repository_root, ".github/workflows/daemon-images.yml")), aliases: true)
sandbox = YAML.safe_load(File.read(ARGV[3]), aliases: true)
e2e = YAML.safe_load(File.read(ARGV[4]), aliases: true)
rust_tests = YAML.safe_load(File.read(ARGV[5]), aliases: true)

e2e_sandbox_channel = e2e.dig("jobs", "e2e-test", "env", "TEMPS_SANDBOX_CHANNEL")
abort "E2E must pull the beta sandbox images published for main and PR builds" unless
  e2e_sandbox_channel == "beta"

check_permissions = nightly.dig("jobs", "check-and-tag", "permissions")
abort "check-and-tag permissions are not read-actions/write-contents" unless
  check_permissions == {"actions" => "read", "contents" => "write"}

dispatch_permissions = nightly.dig("jobs", "dispatch-release", "permissions")
abort "dispatch-release must only have actions: write" unless
  dispatch_permissions == {"actions" => "write"}

abort "release builds can bypass ref validation" unless
  release.dig("jobs", "build-web-assets", "needs") == "validate-release-ref"

# Default success() dependency semantics must gate publication on every flavor.
publish = release.dig("jobs", "create-release")
abort "standalone runtime manifest is not a published release asset" unless
  publish.fetch("steps").any? { |step| step.fetch("run", "").match?(/release_assets=\([^)]*release\/runtime-images\.json/m) }
abort "the release does not publish a git-cliff generated CHANGELOG.md" unless
  publish.fetch("steps").any? { |step| step.fetch("uses", "").start_with?("orhun/git-cliff-action@") && step.dig("env", "OUTPUT") == "release/CHANGELOG.md" } &&
  publish.fetch("steps").any? { |step| step.fetch("run", "").match?(/release_assets=\([^)]*release\/CHANGELOG\.md/m) }
attest_steps = publish.fetch("steps").select { |step| step.fetch("uses", "").start_with?("actions/attest@") }
abort "release tarballs must get provenance and SBOM attestations before publication" unless
  attest_steps.length == 2 &&
  attest_steps.all? { |step| step.dig("with", "subject-path").include?("release/temps-*.tar.gz") } &&
  attest_steps.any? { |step| step.dig("with", "sbom-path") == "release/temps-sbom.spdx.json" } &&
  publish.fetch("steps").index { |step| step["name"] == "Create GitHub Release" } >
    publish.fetch("steps").rindex { |step| step.fetch("uses", "").start_with?("actions/attest@") }
# Only the highest stable version may become GitHub's Latest release, which
# is what the installer's default channel downloads.
release_step = publish.fetch("steps").find { |step| step["name"] == "Create GitHub Release" }
abort "stable releases must not be marked Latest unconditionally" unless
  release_step.fetch("run").include?("python3 .github/scripts/release_latest.py") &&
  release_step.fetch("run").include?('PRERELEASE_FLAG="--latest=$make_latest"') &&
  !release_step.fetch("run").include?('PRERELEASE_FLAG="--latest"')
notes_step = publish.fetch("steps").find { |step| step["name"] == "Create release notes file" }
abort "release notes must install the release they describe, not the stable channel" unless
  notes_step.fetch("run").include?("/install.sh | bash -s -- ${{ github.ref_name }}")
manifest_job = release.dig("jobs", "create-docker-manifest")
image_attest = manifest_job.fetch("steps").select { |step| step.fetch("uses", "").start_with?("actions/attest@") }
abort "the server image must get a registry-pushed provenance attestation by digest" unless
  image_attest.length == 2 &&
  image_attest.all? { |step| step.dig("with", "push-to-registry") == true && step["if"].to_s.include?("inputs.dry_run != true") } &&
  image_attest.map { |step| step.dig("with", "subject-digest") }.sort ==
    ["${{ steps.image.outputs.channel_digest }}", "${{ steps.image.outputs.digest }}"] &&
  manifest_job.fetch("steps").index { |step| step["id"] == "image" } <
    manifest_job.fetch("steps").index { |step| step.fetch("uses", "").start_with?("actions/attest@") }
abort "public release can precede required daemon images" unless
  publish.fetch("needs").include?("runtime-image-manifest") &&
  publish.fetch("needs").include?("promote-runtime-images") && !publish.key?("if")
# The runtime images are staged while the tests run, under this commit's
# revision tag only (see the tag and daemon checks below). Waiting for the
# tests first added their whole duration to every release.
staging_jobs = %w[daemon-images build-and-push-sandbox-images build-and-push-preview-gateway]
staging_jobs.each do |name|
  abort "#{name} waits for the tests before building" if
    Array(release.dig("jobs", name, "needs")).include?("require-tests")
end
# The only condition a server job may carry skips it for a libraries-only tag.
server_gate = "needs.validate-release-ref.outputs.server == 'true'"
database_call = release.dig("jobs", "database-images")
abort "a release can publish without its managed-database images being pullable" unless
  database_call && database_call["uses"] == "./.github/workflows/database-images.yml" &&
  database_call["needs"].sort == %w[validate-release-ref require-tests].sort &&
  database_call.dig("with", "ensure") == true && database_call["if"] == server_gate &&
  !database_call.key?("continue-on-error") && publish.fetch("needs").include?("database-images")
daemon_call = release.dig("jobs", "daemon-images")
abort "daemon staging must follow ref validation without moving channel tags" unless
  daemon_call["needs"] == "validate-release-ref" &&
  daemon_call.dig("with", "revision_only") == true && !daemon_call.key?("continue-on-error")
manifest = release.dig("jobs", "runtime-image-manifest")
abort "manifest can precede one of the required image sets" unless
  manifest["needs"].sort == %w[daemon-images build-and-push-sandbox-images build-and-push-preview-gateway].sort &&
  !manifest.key?("if") && !manifest.key?("continue-on-error")
%w[build-linux-amd64 build-linux-arm64 build-darwin-amd64 build-darwin-arm64].each do |platform|
  job = release.dig("jobs", platform)
  abort "#{platform} can compile before its runtime images exist" unless
    job["needs"].include?("runtime-image-manifest") && !job.key?("if")
  build = job.fetch("steps").find { |step| step["name"] == "Build release binary" }
  abort "#{platform} does not embed the verified runtime manifest" unless
    build.dig("env", "TEMPS_RELEASE_IMAGE_MANIFEST") == "${{ github.workspace }}/release-inputs/runtime-images.json"
  abort "#{platform} does not download the manifest" unless
    job.fetch("steps").any? { |step| step.dig("with", "name") == "runtime-image-manifest" }
  abort "#{platform} tarball omits runtime manifest" unless
    job.fetch("steps").any? { |step| step.fetch("run", "").include?("-C release-inputs runtime-images.json") }
end
# Nothing public may happen before rust-tests.yml has passed for the commit.
gate = release.dig("jobs", "require-tests")
abort "release test gate is missing or can be skipped" unless
  gate && gate["needs"] == "validate-release-ref" && !gate.key?("if") && !gate.key?("continue-on-error")
gate_run = gate.fetch("steps").map { |step| step.fetch("run", "") }.join("\n")
abort "release test gate does not wait for rust-tests.yml on the released SHA" unless
  gate_run.include?("release_test_gate.py") && gate_run.include?("--workflow rust-tests.yml") &&
  gate.fetch("steps").any? { |step| step.dig("env", "RELEASE_SHA") == "${{ github.sha }}" }
abort "the test gate bypass must be an explicit, default-off dispatch input" unless
  # Psych reads the bare `on:` key as YAML 1.1 boolean true.
  (release["on"] || release[true]).dig("workflow_dispatch", "inputs", "skip_test_gate", "default") == false
%w[promote-runtime-images database-images create-release publish-sdks].each do |name|
  abort "#{name} can publish before the test gate passes" unless
    Array(release.dig("jobs", name, "needs")).include?("require-tests")
end
# Staging is the only thing that may push before the gate: every other job
# that can write to a registry, a release or a tag sits behind it.
behind_gate = lambda do |name|
  needs = Array(release.dig("jobs", name, "needs"))
  needs.include?("require-tests") || needs.any? { |need| behind_gate.call(need) }
end
release.fetch("jobs").each do |name, job|
  writes = job.fetch("permissions").values.include?("write")
  abort "#{name} can publish before the test gate passes" if
    writes && !staging_jobs.include?(name) && !behind_gate.call(name)
end
# A release commit's tests must not wait behind, or be dropped for, other merges.
abort "a release commit's tests share the queue of main" unless
  rust_tests.dig("concurrency", "group").include?(
    "startsWith(github.event.head_commit.message, 'chore: bump version to v') && format('-{0}', github.sha)")
abort "release.sh no longer writes the commit message rust-tests.yml looks for" unless
  File.read(File.join(repository_root, "scripts/release.sh")).include?('git commit -s -m "chore: bump version to v${VERSION}"')
# The release reads the cargo cache the beta workflow saves on main, so both
# must compute the same key: shared-key, and the CARGO_* and RUST_* variables.
cargo_caches = [release.dig("jobs", "prepare-sandbox-context"), sandbox.dig("jobs", "prepare-context")].map do |job|
  job.fetch("steps").find { |step| step.fetch("uses", "").start_with?("Swatinem/rust-cache@") }.fetch("with")
end
abort "the release cannot read the sandbox helper cache main saves" unless
  cargo_caches.map { |with| with["shared-key"] } == %w[sandbox-image-builder sandbox-image-builder] &&
  cargo_caches.none? { |with| with.key?("key") } && release["env"] == sandbox["env"]
# Nightlies tag the commit that was checked, not whatever main points at.
nightly_steps = nightly.dig("jobs", "check-and-tag", "steps")
nightly_check = nightly_steps.find { |step| step["id"] == "check" }.fetch("run")
abort "nightlies are not cut from the newest commit with passing tests" unless
  nightly_check.include?("--newest-passing-on main") && nightly_check.include?('echo "sha=$head_sha" >> "$GITHUB_OUTPUT"')
nightly_tag = nightly_steps.find { |step| step["name"] == "Create and push nightly tag" }
abort "nightlies tag a commit other than the one that was checked" unless
  nightly_tag.dig("env", "RELEASE_SHA") == "${{ steps.check.outputs.sha }}" &&
  nightly_tag.fetch("run").include?('git tag -a "$TAG" -m "Nightly build $TAG" "$RELEASE_SHA"')
# Run the step that names the tag against a manifest larger than a pipe holds:
# a reader that stops at the first match kills `git show` and fails the step.
nightly_name = nightly_steps.find { |step| step["id"] == "tag" }
Dir.mktmpdir("nightly-tag-test-") do |directory|
  output = File.join(directory, "outputs")
  manifest = File.join(directory, "manifest")
  File.write(manifest, "[workspace.package]\nversion = \"1.2.3-beta.4\"\n" + "# padding\n" * 100_000 + "version = \"9.9.9\"\n")
  File.write(File.join(directory, "git"), <<~SH)
    #!/bin/sh
    case "$1 $2" in
      "show abc123:Cargo.toml") exec cat "$MANIFEST" ;;
      "rev-parse --short") echo abc ;;
      *) echo "unexpected git $*" >&2; exit 2 ;;
    esac
  SH
  File.chmod(0700, File.join(directory, "git"))
  environment = {"PATH" => directory + File::PATH_SEPARATOR + ENV.fetch("PATH"), "GITHUB_OUTPUT" => output,
    "MANIFEST" => manifest, "RELEASE_SHA" => "abc123", "EXISTING_TAG" => ""}
  _, error, status = Open3.capture3(environment, "bash", "-euo", "pipefail", "-c", nightly_name.fetch("run"), chdir: directory)
  abort "naming a nightly tag failed: #{error}" unless status.success?
  tag = File.read(output)
  abort "wrong nightly tag: #{tag}" unless tag.match?(/\Atag=v1\.2\.3-nightly\.\d{8}\.abc\n\z/)
end
abort "the server image can be pushed before the test gate passes" unless
  Array(release.dig("jobs", "build-and-push-docker", "needs")).include?("create-release")

# crates.io trusted publishing: the token the auth step mints must reach
# Cargo under the only name it reads for crates.io (`registry.token`).
# CARGO_REGISTRIES_CRATES_IO_TOKEN is the alternate-registry form and is
# ignored, which left `cargo publish` with "no token found".
publish_steps = release.dig("jobs", "publish-sdks", "steps")
crates_auth = publish_steps.find { |step| step.fetch("uses", "").start_with?("rust-lang/crates-io-auth-action@") }
crate_publish = publish_steps.find { |step| step["name"] == "Publish verified Rust packages" }
abort "crates.io publication must take its token from the trusted-publishing step" unless
  crates_auth && crate_publish && crates_auth["id"] == "crates-auth" &&
  publish_steps.index(crates_auth) < publish_steps.index(crate_publish) &&
  crate_publish["env"] == {"CARGO_REGISTRY_TOKEN" => "${{ steps.crates-auth.outputs.token }}"} &&
  crate_publish.fetch("run").include?("sdk_release.py publish --tag \"$RELEASE_TAG\" --kind crate")
Dir.glob(File.join(repository_root, ".github/workflows/*.{yml,yaml}")).each do |path|
  abort "#{File.basename(path)} sets CARGO_REGISTRIES_CRATES_IO_TOKEN, which Cargo ignores; use CARGO_REGISTRY_TOKEN" if
    File.read(path).match?(/^\s*(?:-\s+)?(?:export\s+)?CARGO_REGISTRIES_CRATES[_-]IO_TOKEN\s*[:=]/i)
end

# Libraries-only tags (libraries/v*) publish SDKs and nothing of the server.
release_on = release["on"] || release[true]
abort "release.yml must run for libraries-only tags next to the server tags" unless
  release_on.dig("push", "tags") == ["v*.*.*", "v*.*.*-*", "libraries/v*.*.*-beta.*"]
abort "libraries-only mode must come from the validated ref, not an input" unless
  release.dig("jobs", "validate-release-ref", "outputs", "server") == "${{ steps.ref.outputs.server }}" &&
  release.dig("jobs", "validate-release-ref", "steps").any? { |step| step["id"] == "ref" && step.fetch("run", "").include?("validate-release-ref.sh") } &&
  !release_on.dig("workflow_dispatch", "inputs").keys.any? { |name| name.include?("librar") }
number_check = release.dig("jobs", "validate-release-ref", "steps").find { |step| step["name"] == "Refuse a release number another release already took" }
abort "a server and a libraries release can share a number" unless
  number_check && number_check["run"].include?("sdk_release.py check-release-tag --tag \"$RELEASE_TAG\" --at-tag") &&
  !number_check.key?("continue-on-error")
sdk_jobs = %w[validate-release-ref require-tests build-web-assets publish-sdks]
jobs = release.fetch("jobs")
gated = %w[daemon-images database-images prepare-sandbox-context build-and-push-sandbox-images build-and-push-preview-gateway]
gated.each { |name| abort "#{name} runs for libraries-only tags" unless jobs.dig(name, "if") == server_gate }
# Every other server job must be skipped through a gated dependency: no
# status function (always(), !cancelled()) may let it run past a skipped one.
skipped = lambda do |name, seen = []|
  job = jobs.fetch(name)
  next true if job["if"] == server_gate
  next false if seen.include?(name) || job["if"].to_s.match?(/always\(\)|cancelled\(\)|failure\(\)/)
  Array(job["needs"]).any? { |need| skipped.call(need, seen + [name]) }
end
# request-retry runs past failed jobs, so it carries the server gate itself (checked below).
(jobs.keys - sdk_jobs - %w[request-retry]).each { |name| abort "#{name} can run for a libraries-only tag" unless skipped.call(name) }
sdk_jobs.each { |name| abort "#{name} would be skipped for a libraries-only tag" if skipped.call(name) }
web = jobs.fetch("build-web-assets").fetch("steps")
first_sdk_step = web.index { |step| step["name"] == "Install pinned SDK Bun" }
web[0...first_sdk_step].each do |step|
  next if step["uses"].to_s.start_with?("actions/checkout@", "dtolnay/rust-toolchain@")
  abort "web build step '#{step["name"]}' runs for libraries-only tags" unless step["if"] == server_gate
end
abort "SDK packaging must run in both modes" if web[first_sdk_step..].any? { |step| step["if"].to_s.include?("outputs.server") }
publish_if = jobs.dig("publish-sdks", "if")
["!cancelled()", "inputs.dry_run != true", "needs.validate-release-ref.result == 'success'",
 "needs.require-tests.result == 'success'", "needs.build-web-assets.result == 'success'",
 "needs.validate-release-ref.outputs.sdk_selected == 'true'", "needs.create-release.result == 'success' ||",
 "(needs.validate-release-ref.outputs.server == 'false' && needs.create-release.result == 'skipped')"].each do |clause|
  abort "publish-sdks does not require: #{clause}" unless publish_if.include?(clause)
end

# Mutable package repositories must be refreshed even if the pinned base and
# Dockerfile haven't changed. Scan each published candidate by digest before
# either architecture can reach a floating channel tag.
server_image = release.dig("jobs", "build-and-push-docker")
image_steps = server_image.fetch("steps")
build = image_steps.find { |step| step["id"] == "release_image" }
abort "release images can reuse stale OS packages" unless
  build && build.dig("with", "pull") == true && build.dig("with", "no-cache") == true
abort "unscanned candidates must not update channel tags" unless
  build.dig("with", "tags").lines.map(&:strip) ==
    ['ghcr.io/${{ github.repository_owner }}/temps:${{ steps.version.outputs.version }}-${{ steps.platform_tag.outputs.tag }}']
scan = image_steps.find { |step| step.fetch("uses", "").start_with?("aquasecurity/trivy-action@") }
abort "release image vulnerability gate is missing or scans a mutable tag" unless
  scan && image_steps.index(scan) > image_steps.index(build) &&
  scan["if"] == build.dig("with", "push") &&
  scan.dig("with", "image-ref") == 'ghcr.io/${{ github.repository_owner }}/temps@${{ steps.release_image.outputs.digest }}' &&
  scan.dig("with", "format") == "table" &&
  scan.dig("with", "scanners") == "vuln" &&
  scan.dig("with", "severity") == "CRITICAL,HIGH" &&
  scan.dig("with", "exit-code").to_s == "1" &&
  scan.dig("with", "ignore-unfixed") == true &&
  scan.dig("env", "TRIVY_PLATFORM") == '${{ matrix.platform }}' &&
  scan.dig("env", "TRIVY_IMAGE_SRC") == "remote" &&
  !scan.key?("continue-on-error") && !server_image.key?("continue-on-error")
abort "release scan matrix must cover both supported architectures" unless
  server_image.dig("strategy", "matrix", "include").map { |entry| entry["platform"] }.sort ==
    %w[linux/amd64 linux/arm64]
manifest_job = release.dig("jobs", "create-docker-manifest")
abort "channel promotion can bypass the architecture scans" unless
  manifest_job.fetch("needs").include?("build-and-push-docker") &&
  manifest_job["if"] == scan["if"] && !manifest_job.key?("continue-on-error")
record = image_steps.find { |step| step["name"] == "Record scanned server image digest" }
upload = image_steps.find { |step| step["name"] == "Upload scanned server image digest" }
abort "scanned digests must only be recorded after a successful scan" unless
  record && upload && image_steps.index(record) > image_steps.index(scan) &&
  image_steps.index(upload) > image_steps.index(record) &&
  [record, upload].all? { |step| step["if"] == scan["if"] && !step.key?("continue-on-error") } &&
  record.dig("env", "IMAGE_DIGEST") == '${{ steps.release_image.outputs.digest }}' &&
  record.dig("env", "PLATFORM_TAG") == '${{ steps.platform_tag.outputs.tag }}' &&
  upload.fetch("uses").start_with?("actions/upload-artifact@") &&
  upload.dig("with", "name") == 'scanned-server-${{ steps.platform_tag.outputs.tag }}' &&
  upload.dig("with", "path") == "scanned-images/*" &&
  upload.dig("with", "if-no-files-found") == "error"
manifest_steps = manifest_job.fetch("steps")
download = manifest_steps.find { |step| step["name"] == "Download scanned server image digests" }
validate = manifest_steps.find { |step| step["id"] == "scanned_images" }
abort "promotion must download and validate this run's scanned digests" unless
  download && validate && manifest_steps.index(validate) > manifest_steps.index(download) &&
  download.fetch("uses").start_with?("actions/download-artifact@") &&
  download.dig("with", "pattern") == "scanned-server-linux-*" &&
  download.dig("with", "merge-multiple") == true &&
  download.dig("with", "path") == "scanned-images" &&
  !download.fetch("with").key?("run-id") && !download.fetch("with").key?("repository") &&
  [download, validate].none? { |step| step.key?("if") || step.key?("continue-on-error") }
merge_steps = manifest_steps.select { |step| ["Create and push manifest for channel", "Create and push manifest for version"].include?(step["name"]) }
abort "version and channel promotion must both follow digest validation" unless
  merge_steps.length == 2 && merge_steps.all? { |step|
    manifest_steps.index(step) > manifest_steps.index(validate) &&
    step.dig("env", "AMD64_IMAGE") == '${{ steps.scanned_images.outputs.amd64_ref }}' &&
    step.dig("env", "ARM64_IMAGE") == '${{ steps.scanned_images.outputs.arm64_ref }}'
  }

# Execute the workflow scripts: malformed/missing digests fail closed, and
# changing a versioned architecture tag after scanning cannot change a merge.
Dir.mktmpdir("scanned-server-test-") do |directory|
  output = File.join(directory, "outputs")
  environment = {"IMAGE_REPOSITORY" => "ghcr.io/example/temps", "GITHUB_OUTPUT" => output}
  digests = {"amd64" => "sha256:" + "a" * 64, "arm64" => "sha256:" + "b" * 64}
  digests.each do |arch, digest|
    _, error, status = Open3.capture3(environment.merge("IMAGE_DIGEST" => digest, "PLATFORM_TAG" => "linux-#{arch}"), "bash", "-euc", record.fetch("run"), chdir: directory)
    abort "cannot record scanned digest: #{error}" unless status.success?
  end
  ["", "latest", "sha256:abc", "sha256:" + "g" * 64].each do |invalid|
    _, _, status = Open3.capture3(environment.merge("IMAGE_DIGEST" => invalid, "PLATFORM_TAG" => "linux-invalid"), "bash", "-euc", record.fetch("run"), chdir: directory)
    abort "accepted malformed build digest" if status.success? || File.exist?(File.join(directory, "scanned-images/linux-invalid"))
  end
  _, error, status = Open3.capture3(environment, "bash", "-euc", validate.fetch("run"), chdir: directory)
  abort "cannot validate scanned digests: #{error}" unless status.success?
  refs = File.readlines(output, chomp: true).map { |line| line.split("=", 2) }.to_h
  digests.each { |arch, digest| abort "wrong scanned reference" unless refs["#{arch}_ref"] == "ghcr.io/example/temps@#{digest}" }
  [nil, "", "latest", "sha256:abc", "sha256:" + "g" * 64, digests["arm64"] + "\nlatest"].each do |invalid|
    file = File.join(directory, "scanned-images/linux-arm64")
    invalid.nil? ? File.delete(file) : File.write(file, invalid)
    _, _, status = Open3.capture3(environment, "bash", "-euc", validate.fetch("run"), chdir: directory)
    abort "accepted missing/malformed architecture digest" if status.success?
  end
  File.write(File.join(directory, "docker"), <<~SH)
    #!/bin/sh
    for reference in "$@"; do
      case "$reference" in
        ghcr.io/example/temps@*) printf '%s\\n' "$reference" ;;
        ghcr.io/example/temps:*-linux-*) printf '%s\\n' "$REPLACEMENT_REF" ;;
      esac
    done > "$PROMOTED"
  SH
  File.chmod(0700, File.join(directory, "docker"))
  environment.merge!("PATH" => directory + File::PATH_SEPARATOR + ENV.fetch("PATH"),
    "AMD64_IMAGE" => refs["amd64_ref"], "ARM64_IMAGE" => refs["arm64_ref"], "CHANNEL" => "beta",
    "REPLACEMENT_REF" => "ghcr.io/example/temps@sha256:" + "c" * 64, "PROMOTED" => File.join(directory, "promoted"))
  merge_steps.each do |step|
    script = step.fetch("run").gsub('${{ github.repository_owner }}', 'example').gsub('${{ steps.version.outputs.version }}', '1.0.0')
    _, error, status = Open3.capture3(environment, "bash", "-euc", script, chdir: directory)
    abort "manifest merge failed: #{error}" unless status.success?
    abort "manifest promoted a replacement tag instead of scanned digests" unless
      File.readlines(environment["PROMOTED"], chomp: true) == [refs["amd64_ref"], refs["arm64_ref"]]
  end
end
# The published nightly's ARM64 binary is tested after publication, in a run
# whose result cannot reach the release.
workflow = ->(name) { YAML.safe_load(File.read(File.join(repository_root, ".github/workflows", name)), aliases: true) }
arm64_dispatch = release.dig("jobs", "test-nightly-linux-arm64")
abort "a published nightly does not start the Linux ARM64 tests" unless
  arm64_dispatch && arm64_dispatch["needs"] == "create-release" &&
  arm64_dispatch["if"] == "inputs.dry_run != true && contains(github.ref_name, '-nightly.')" &&
  arm64_dispatch.fetch("steps").any? { |step|
    step.dig("env", "RELEASE_TAG") == "${{ github.ref_name }}" &&
    step.fetch("run", "").include?("gh workflow run linux-arm64-nightly.yml") &&
    step.fetch("run", "").include?('--field tag="$RELEASE_TAG"') }
abort "starting the ARM64 tests can fail a release that is already published" unless
  arm64_dispatch["continue-on-error"] == true && arm64_dispatch["permissions"] == {"actions" => "write"} &&
  jobs.none? { |_, job| Array(job["needs"]).include?("test-nightly-linux-arm64") }
arm64 = workflow.call("linux-arm64-nightly.yml")
abort "the ARM64 nightly tests must stay read-only" if
  [arm64, *arm64.fetch("jobs").values].any? { |scope| scope.fetch("permissions", {}).values.include?("write") }
resolved_tag = "${{ needs.resolve.outputs.tag }}"
abort "the ARM64 suites do not test the one resolved release" unless
  arm64.dig("jobs", "first-run", "with") == {"arch" => "arm64", "release-tag" => resolved_tag} &&
  arm64.dig("jobs", "upgrade", "with") ==
    {"arch" => "arm64", "candidate-version" => resolved_tag, "source-ref" => "refs/tags/#{resolved_tag}"}
%w[first-run.yml upgrade-tests.yml].each do |name|
  suite = workflow.call(name)
  triggers = suite["on"] || suite[true]
  %w[workflow_call workflow_dispatch].each do |event|
    abort "#{name} must default to amd64 on #{event}" unless
      triggers.dig(event, "inputs", "arch", "default") == "amd64"
  end
end
# A fork's pull request has the release tag resolved here, not in the fork.
suite_env = workflow.call("first-run.yml").dig("jobs", "first-run", "steps")
  .find { |step| step["name"] == "Run the first-run suite" }.fetch("env")
abort "a release's sample app must be cloned from this repository at the release tag" unless
  suite_env["FIRST_RUN_GIT_URL"].include?("!inputs.release-tag && github.event.pull_request.head.repo.full_name || github.repository") &&
  suite_env["FIRST_RUN_GIT_BRANCH"].start_with?("${{ inputs.release-tag ||")
upgrade_call = rust_tests.fetch("jobs").values.find { |job| job["uses"] == "./.github/workflows/upgrade-tests.yml" }
abort "pull requests must run the amd64 upgrade test on the binary they built" unless
  upgrade_call && upgrade_call.fetch("with").keys == ["binary-artifact"]

dependency_scan = YAML.safe_load(File.read(File.join(repository_root, ".github/workflows/dependency-scan.yml")), aliases: true)
audit_job = dependency_scan.fetch("jobs").fetch("cargo-audit")
audit_steps = audit_job.fetch("steps")
pr_audit = audit_steps.find { |step| step["name"] == "Audit pull request dependencies" }
abort "PR audit must run without Check API reporting" unless pr_audit &&
  pr_audit["if"] == "github.event_name == 'pull_request'" && !pr_audit["continue-on-error"]
report_audit = audit_steps.find { |step| step.fetch("uses", "").start_with?("rustsec/audit-check@") }
abort "scheduled audit reporting must retain the shared advisory policy" unless report_audit &&
  report_audit["if"] == "github.event_name != 'pull_request'" &&
  report_audit.dig("with", "ignore") == '${{ env.AUDIT_IGNORE }}'
Dir.mktmpdir do |directory|
  File.write(File.join(directory, "cargo"), <<~SH)
    #!/bin/bash
    printf '%s\\n' "$@" > "$AUDIT_ARGS"
    exit "$AUDIT_EXIT"
  SH
  File.chmod(0700, File.join(directory, "cargo"))
  environment = {"PATH" => directory + File::PATH_SEPARATOR + ENV.fetch("PATH"),
    "AUDIT_IGNORE" => audit_job.fetch("env").fetch("AUDIT_IGNORE"),
    "AUDIT_ARGS" => File.join(directory, "args")}
  [0, 1, 2].each do |exit_code|
    _, error, status = Open3.capture3(environment.merge("AUDIT_EXIT" => exit_code.to_s),
      "bash", "-euo", "pipefail", "-c", pr_audit.fetch("run"), chdir: directory)
    abort "audit exit status was masked: #{error}" unless status.exitstatus == exit_code
    expected = ["audit", "--file", "Cargo.lock"] + environment["AUDIT_IGNORE"].split(",").flat_map { |id| ["--ignore", id] }
    abort "audit changed advisory policy" unless File.readlines(environment["AUDIT_ARGS"], chomp: true) == expected
  end
end
channels = dependency_scan.dig("jobs", "container-scan", "strategy", "matrix", "include")
abort "published channel scans must retain existing SARIF categories and cover nightly" unless
  channels == [
    {"channel" => "latest", "sarif-category" => ".github/workflows/dependency-scan.yml:container-scan"},
    {"channel" => "beta", "sarif-category" => ".github/workflows/dependency-scan.yml:container-scan-beta"},
    {"channel" => "nightly", "sarif-category" => ".github/workflows/dependency-scan.yml:container-scan-nightly"},
  ]
promotion = release.dig("jobs", "promote-runtime-images")
abort "runtime aliases can move before binaries pass" unless
  (%w[build-linux-amd64 build-linux-arm64 build-darwin-amd64 build-darwin-arm64] - promotion["needs"]).empty? &&
  !promotion.key?("if") && !promotion.key?("continue-on-error")
# Catch accidental dependency cycles when adding another release prerequisite.
visit = lambda do |name, ancestors|
  abort "release dependency cycle: #{(ancestors + [name]).join(' -> ')}" if ancestors.include?(name)
  job = release.fetch("jobs").fetch(name)
  Array(job["needs"]).each { |dependency| visit.call(dependency, ancestors + [name]) }
end
release.fetch("jobs").each_key { |name| visit.call(name, []) }
%w[build-and-push-sandbox-images build-and-push-preview-gateway].each do |name|
  job = release.dig("jobs", name)
  checkout_index = job.fetch("steps").index { |step| step.fetch("uses", "").start_with?("actions/checkout@") }
  record_index = job.fetch("steps").index { |step| step["name"] == "Record runtime image digest" }
  abort "#{name} records digests without checking out its script" unless
    checkout_index && record_index && checkout_index < record_index
  abort "#{name} still depends on the public release" if job["needs"].include?("create-release")
  tags = job["steps"].find { |step| step["name"] == "Compose tag list" }.fetch("run")
  abort "#{name} moves version/channel tags before binary verification" if tags.include?('$REPO:$VER') || tags.include?('$REPO:beta') || tags.include?('$REPO:latest')
  build = job["steps"].find { |step| step["id"] == "image" }
  abort "#{name} dry-run cannot export a digest" unless build.dig("with", "outputs").include?("type=oci,dest=")
end
abort "daemon channel must match release stable/prerelease/dry-run policy" unless
  daemon_call.dig("with", "channel") == "${{ (inputs.dry_run == true || contains(github.ref_name, '-')) && 'beta' || 'stable' }}"
# Each daemon architecture is built and smoke-tested on a runner of its own
# architecture (QEMU crashed Node while building arm64), pushed by digest only,
# and tagged only once both architectures of a flavor have passed.
daemon_jobs = daemon.fetch("jobs")
abort "daemon images must resolve inputs, build per architecture, then publish" unless
  daemon_jobs.keys.sort == %w[build images resolve]
abort "daemon images must never run under QEMU emulation" if
  daemon_jobs.values.flat_map { |job| job.fetch("steps") }.any? { |step| step.fetch("uses", "").start_with?("docker/setup-qemu-action@") }
resolve = daemon_jobs.fetch("resolve")
abort "coding-agent CLI releases must be resolved once for every build" unless
  resolve.dig("outputs", "cli_build_args") == "${{ steps.cli.outputs.cli_build_args }}" &&
  resolve.fetch("steps").any? { |step| step["id"] == "cli" && step["run"].include?("tools/sandbox-runtime/cli_versions.py") }

build = daemon_jobs.fetch("build")
build_matrix = build.dig("strategy", "matrix")
runners = build_matrix.fetch("include").to_h { |entry| [entry.fetch("arch"), entry.fetch("runner")] }
abort "every daemon flavor and architecture must be built on a native runner" unless
  build_matrix["flavor"] == ["nodejs", "python", "all"] && build_matrix["arch"] == ["amd64", "arm64"] &&
  build["runs-on"] == "${{ matrix.runner }}" && build["needs"] == "resolve" &&
  runners.fetch("amd64") !~ /arm/ && runners.fetch("arm64").end_with?("-arm") &&
  !build.key?("continue-on-error") && build.dig("strategy", "fail-fast") == false
build_steps = build.fetch("steps")
daemon_cache = "type=registry,ref=ghcr.io/gotempsh/temps-sandbox-${{ matrix.flavor }}:daemon-buildcache-${{ matrix.arch }}"
daemon_builds = build_steps.select { |step| step.fetch("uses", "").start_with?("docker/build-push-action@") }
abort "every daemon build must read its persistent flavor- and architecture-specific registry cache" unless
  daemon_builds.length == 2 && daemon_builds.all? { |step| step.dig("with", "cache-from") == daemon_cache } &&
  daemon_builds.all? { |step| step.dig("with", "build-args") == "${{ needs.resolve.outputs.cli_build_args }}" }
load_index = build_steps.index { |step| step["name"] == "Load image for lifecycle verification" }
verify_index = build_steps.index { |step| step["name"] == "Verify daemon lifecycle without provider credentials" }
push_index = build_steps.index { |step| step["name"] == "Push verified architecture by digest" }
upload_index = build_steps.index { |step| step["name"] == "Upload architecture digest" }
abort "each architecture must be loaded and verified unconditionally before it is pushed" unless
  load_index && verify_index && push_index && upload_index &&
  load_index < verify_index && verify_index < push_index && push_index < upload_index &&
  [load_index, verify_index, push_index, upload_index].all? { |index| !build_steps[index].key?("if") && !build_steps[index].key?("continue-on-error") } &&
  build_steps[load_index].dig("with", "platforms") == "linux/${{ matrix.arch }}" &&
  build_steps[load_index].dig("with", "load") == true &&
  build_steps[load_index].dig("with", "push") == false &&
  build_steps[load_index].dig("with", "tags") == "temps-daemon-release:check" &&
  build_steps[verify_index].dig("env", "DOCKER_DEFAULT_PLATFORM") == "linux/${{ matrix.arch }}" &&
  build_steps[verify_index]["run"].include?("docker info >/dev/null\n") &&
  build_steps[verify_index]["run"].include?("bash tools/sandbox-runtime/smoke.sh temps-daemon-release:check")
abort "daemon verification can use an overwritten image tag" if
  build_steps[(load_index + 1)...verify_index].any? { |step| step.dig("with", "load") == true }
push = build_steps[push_index]
abort "a verified architecture must be pushed by digest only, and only by a publishing run" unless
  push["id"] == "image" && push.dig("with", "platforms") == "linux/${{ matrix.arch }}" && push.dig("with", "push") == false &&
  push.dig("with", "outputs") ==
    "${{ steps.metadata.outputs.publish == 'true' && format('type=image,name=ghcr.io/gotempsh/temps-sandbox-{0},push-by-digest=true,name-canonical=true,push=true', matrix.flavor) || 'type=oci,dest=/tmp/daemon-image.oci.tar' }}" &&
  !push.fetch("with").key?("tags")
abort "only validated publishing runs may export the daemon cache after lifecycle checks" unless
  push.dig("with", "cache-to") ==
    "${{ steps.metadata.outputs.publish == 'true' && format('type=registry,ref=ghcr.io/gotempsh/temps-sandbox-{0}:daemon-buildcache-{1},mode=max,ignore-error=true', matrix.flavor, matrix.arch) || '' }}" &&
  build_steps.each_with_index.all? { |step, index| index == push_index || !step.fetch("with", {}).key?("cache-to") }

images = daemon_jobs.fetch("images")
abort "all required daemon flavors must be verified" unless
  images.dig("strategy", "matrix", "flavor") == ["nodejs", "python", "all"] &&
  images["needs"] == "build" && !images.key?("continue-on-error") &&
  # A failed flavor must not block the others; each still needs both its digests.
  images["if"] == "${{ !cancelled() }}"
steps = images.fetch("steps")
publish_index = steps.index { |step| step["name"] == "Build and publish daemon image" }
abort "daemon publication step is missing or bypasses failed checks" unless
  publish_index && !steps[publish_index].key?("if") && !steps[publish_index].key?("continue-on-error") &&
  steps[publish_index]["id"] == "image" &&
  steps[publish_index]["run"] == "bash .github/scripts/daemon-image-index.sh arch-digest"
download_index = steps.index { |step| step.fetch("uses", "").start_with?("actions/download-artifact@") }
abort "daemon publication must combine the digests both architectures recorded" unless
  download_index && download_index < publish_index &&
  steps[download_index].dig("with", "pattern") == "daemon-arch-digest-${{ matrix.flavor }}-*" &&
  steps[download_index].dig("with", "path") == "arch-digest"
abort "daemon publication must not rebuild an image" if
  steps.any? { |step| step.fetch("uses", "").start_with?("docker/build-push-action@") }

daemon_check = YAML.safe_load(File.read(File.join(repository_root, ".github/workflows/daemon-images-check.yml")), aliases: true)
check_job = daemon_check.dig("jobs", "build")
abort "PR checks must exercise every published flavor and architecture" unless
  check_job.dig("strategy", "matrix", "flavor") == ["nodejs", "python", "all"] &&
  check_job.dig("strategy", "matrix", "arch") == ["amd64", "arm64"] &&
  !check_job.key?("continue-on-error")
check_runners = check_job.dig("strategy", "matrix", "include").to_h { |entry| [entry.fetch("arch"), entry.fetch("runner")] }
abort "PR checks must build each architecture on a native runner" unless
  check_job["runs-on"] == "${{ matrix.runner }}" &&
  check_runners.fetch("amd64") !~ /arm/ && check_runners.fetch("arm64").end_with?("-arm")
check_steps = check_job.fetch("steps")
check_builds = check_steps.select { |step| step.fetch("uses", "").start_with?("docker/build-push-action@") }
abort "PR checks must never run under QEMU emulation" if
  check_steps.any? { |step| step.fetch("uses", "").start_with?("docker/setup-qemu-action@") }
abort "PR builds must consume daemon cache without registry login or cache writes" unless
  check_builds.length == 1 && check_builds.all? { |step| step.dig("with", "cache-from") == daemon_cache } &&
  check_steps.all? { |step| !step.fetch("with", {}).key?("cache-to") && !step.fetch("uses", "").start_with?("docker/login-action@") }
check_load_index = check_steps.index { |step| step["name"] == "Load image for lifecycle verification" }
check_smoke_index = check_steps.index { |step| step["name"] == "Verify daemon lifecycle without provider credentials" }
abort "PR image smoke checks must not skip matrix entries" unless
  check_load_index && check_smoke_index && check_load_index < check_smoke_index &&
  check_steps.all? { |step| !step.key?("if") && !step.key?("continue-on-error") } &&
  check_steps[check_load_index].dig("with", "platforms") == "linux/${{ matrix.arch }}" &&
  check_steps[check_load_index].dig("with", "target") == "${{ matrix.flavor }}" &&
  check_steps[check_load_index].dig("with", "load") == true &&
  check_steps[check_load_index].dig("with", "push") == false &&
  check_steps[check_load_index].dig("with", "tags") == "temps-daemon-ci:check" &&
  check_steps[check_smoke_index].dig("env", "DOCKER_DEFAULT_PLATFORM") == "linux/${{ matrix.arch }}" &&
  check_steps[check_smoke_index]["run"].include?("docker info >/dev/null\n") &&
  check_steps[check_smoke_index]["run"].include?("bash tools/sandbox-runtime/smoke.sh temps-daemon-ci:check")

abort "release dependency fetches can fall back to Cargo's embedded Git client" unless
  release.dig("env", "CARGO_NET_GIT_FETCH_WITH_CLI") == "true"

workflow_documents = Dir[File.join(repository_root, ".github/workflows/*.{yml,yaml}")].sort.map do |path|
  [path, YAML.safe_load(File.read(path), aliases: true)]
end
privileged_workflows = workflow_documents.select do |_path, workflow|
  workflow_permissions = workflow.fetch("permissions", {}).values
  job_permissions = workflow.fetch("jobs", {}).values.flat_map do |job|
    job.fetch("permissions", {}).values
  end
  (workflow_permissions + job_permissions).include?("write")
end
privileged_action_refs = privileged_workflows.flat_map do |path, workflow|
  workflow.fetch("jobs", {}).flat_map do |job_name, job|
    refs = []
    refs << ["#{path}: job #{job_name}", job["uses"]] if job["uses"]
    job.fetch("steps", []).each_with_index do |step, index|
      refs << ["#{path}: job #{job_name} step #{index + 1}", step["uses"]] if step["uses"]
    end
    refs
  end
end
mutable_action_refs = privileged_action_refs.select do |_location, action_ref|
  !action_ref.start_with?("./") && !action_ref.match?(/@[0-9a-f]{40}\z/)
end
abort "privileged workflows contain mutable action refs:\n#{mutable_action_refs.map { |location, ref| "#{location}: #{ref}" }.join("\n")}" unless
  mutable_action_refs.empty?
inconsistent_action_pins = privileged_action_refs
  .reject { |_location, action_ref| action_ref.start_with?("./") }
  .group_by { |_location, action_ref| action_ref.split("@", 2).first }
  .select { |_action, refs| refs.map(&:last).uniq.length > 1 }
unless inconsistent_action_pins.empty?
  abort "privileged workflows pin the same action to different commits:\n" \
    "#{inconsistent_action_pins.inspect}"
end

abort "release workflow must deny token permissions by default" unless
  release["permissions"] == {}
read_contents = {"contents" => "read"}
publish_packages = {"contents" => "read", "packages" => "write"}
expected_release_permissions = {
  "daemon-images" => publish_packages.merge("id-token" => "write"),
  "database-images" => publish_packages.merge("id-token" => "write"),
  "validate-release-ref" => read_contents,
  "require-tests" => {"actions" => "read", "contents" => "read"},
  "runtime-image-manifest" => {"contents" => "read", "packages" => "read"},
  "promote-runtime-images" => publish_packages.merge("actions" => "read"),
  "build-web-assets" => read_contents,
  # OIDC uploads plus immutable package tags, isolated from SDK builds.
  "publish-sdks" => {"actions" => "read", "contents" => "write", "id-token" => "write"},
  "build-linux-amd64" => read_contents,
  "build-linux-arm64" => read_contents,
  "build-darwin-amd64" => read_contents,
  "build-darwin-arm64" => read_contents,
  "create-release" => {"actions" => "read", "contents" => "write", "id-token" => "write", "attestations" => "write"},
  "test-nightly-linux-arm64" => {"actions" => "write"},
  "build-and-push-docker" => publish_packages,
  "create-docker-manifest" => publish_packages.merge("actions" => "read", "id-token" => "write", "attestations" => "write"),
  "request-retry" => {"actions" => "write"},
  "prepare-sandbox-context" => read_contents,
  "build-and-push-sandbox-images" => publish_packages.merge("id-token" => "write"),
  "build-and-push-preview-gateway" => publish_packages.merge("id-token" => "write"),
}
actual_release_permissions = release.fetch("jobs").map do |name, job|
  [name, job["permissions"]]
end.to_h
unless actual_release_permissions == expected_release_permissions
  abort "release job permissions differ from the least-privilege allowlist:\n" \
    "expected #{expected_release_permissions.inspect}\nactual #{actual_release_permissions.inspect}"
end

# A release that got no runner is retried, and an automatic retry never
# publishes over a newer release: it asks right before every step that moves
# something shared, and leaves the beta aliases `main` also moves alone.
automatic = "github.run_attempt > 1 && github.triggering_actor == 'github-actions[bot]'"
{"promote-runtime-images" => "Promote only after every binary build succeeds",
 "create-release" => "Create GitHub Release",
 "create-docker-manifest" => "Create and push manifest for channel",
 "publish-sdks" => "Stage npm artifacts for maintainer approval (trusted publishing)"}.each do |name, title|
  steps = release.dig("jobs", name, "steps")
  index = steps.index { |step| step["name"] == title }
  guard = steps[index - 1]
  abort "#{name}: an automatic retry can publish over a newer release" unless
    guard["if"] == automatic && !guard.key?("continue-on-error") &&
    guard["run"] == 'python3 .github/scripts/release_retry.py guard --run-id "$RUN_ID"' &&
    guard.dig("env", "RUN_ID") == "${{ github.run_id }}" &&
    (steps[index]["timeout-minutes"] == 10 || name == "publish-sdks")
end
promote_if = release.dig("jobs", "promote-runtime-images", "steps")
  .find { |step| step["name"] == "Promote only after every binary build succeeds" }.fetch("if")
abort "an automatic retry can move the beta image aliases back" unless
  promote_if.end_with?("&& !(contains(github.ref_name, '-') && #{automatic})")
retry_script = File.read(File.join(repository_root, ".github/scripts/release_retry.py"))
request = release.dig("jobs", "request-retry")
abort "release_retry.py looks for another job than the one that starts it" unless
  retry_script.include?("REQUEST_JOB = \"#{request["name"]}\"")
abort "the retry is not asked for once every publishing job has ended" unless
  (%w[validate-release-ref require-tests database-images build-linux-amd64 build-linux-arm64 build-darwin-amd64
      build-darwin-arm64 promote-runtime-images create-release build-and-push-docker create-docker-manifest publish-sdks] -
    request["needs"]).empty? &&
  request["if"] == "always() && inputs.dry_run != true && #{server_gate} && " \
    "(contains(needs.*.result, 'cancelled') || contains(needs.*.result, 'failure'))" &&
  request.dig("steps", 0, "run").include?("gh workflow run release-retry.yml") &&
  jobs.none? { |_, job| Array(job["needs"]).include?("request-retry") }
artifact_steps = jobs.values.flat_map { |job| job.fetch("steps", []) }
one_day = artifact_steps.select { |step| step["uses"].to_s.start_with?("actions/upload-artifact@") && step.dig("with", "retention-days") == 1 }
  .map { |step| step.dig("with", "name") }
late_downloads = %w[build-darwin-amd64 build-darwin-arm64 promote-runtime-images create-release build-and-push-docker create-docker-manifest]
  .flat_map { |name| jobs.dig(name, "steps") }
  .select { |step| step["uses"].to_s.start_with?("actions/download-artifact@") }.map { |step| step.dig("with", "name") }
needed = retry_script[/^NEEDED_ARTIFACTS = \((.*)\)$/, 1].scan(/"([^"]+)"/).flatten
abort "release_retry.py does not check every short-lived artifact a retry reads" unless
  needed.sort == (one_day & late_downloads).sort
# The retry workflow can write to Actions only, and runs the default branch.
retry_workflow = YAML.safe_load(File.read(File.join(repository_root, ".github/workflows/release-retry.yml")), aliases: true)
retry_job = retry_workflow.dig("jobs", "retry")
abort "the retry workflow can do more than re-run a release" unless
  retry_workflow["permissions"] == {} && retry_workflow["jobs"].keys == ["retry"] &&
  retry_job["permissions"] == {"actions" => "write", "checks" => "read", "contents" => "read"} &&
  retry_job["if"] == "github.ref_name == github.event.repository.default_branch" &&
  !retry_job["steps"].first.fetch("with").key?("ref") &&
  retry_job["steps"].none? { |step| step["run"].to_s.include?("${{") } &&
  retry_job["timeout-minutes"] == 60

# A full disk in this job must leave evidence of what filled it.
# The three unit groups share one list of steps, written under unit-a.
unit_test_steps = rust_tests.fetch("jobs").fetch("unit-a").fetch("steps").map { |step| step["name"] }
["Free up disk space", "Start disk usage samples", "Run unit tests", "Report disk usage"].each_cons(2) do |first, second|
  abort "unit tests must run #{first} before #{second}" unless
    unit_test_steps.index(first) && unit_test_steps.index(second) &&
    unit_test_steps.index(first) < unit_test_steps.index(second)
end
%w[unit-b unit-integration].each do |group|
  abort "#{group} must run the same steps as unit-a" unless
    rust_tests.fetch("jobs").fetch(group).fetch("steps") == rust_tests.fetch("jobs").fetch("unit-a").fetch("steps")
end
unit_test_report = rust_tests.fetch("jobs").fetch("unit-a").fetch("steps").find { |step| step["name"] == "Report disk usage" }
abort "the unit test disk report must still run after failed tests" unless
  unit_test_report["if"].to_s.include?("!cancelled()")
abort "the unit test disk report must not fail the job" unless unit_test_report["continue-on-error"] == true
abort "the unit test disk report must keep going after a failed command" unless
  unit_test_report.fetch("run").lines.first.strip == "set +e"

arm64_build = release.fetch("jobs").fetch("build-linux-arm64").fetch("steps").find do |step|
  step["name"] == "Build release binary"
end
abort "the Linux ARM64 release build must exist" unless arm64_build
# Unrestricted parallelism stopped this runner mid-build on every attempt.
abort "the Linux ARM64 release build must limit parallel crates to 2" unless
  arm64_build.fetch("env", {})["CARGO_BUILD_JOBS"] == 2
arm64_run = arm64_build.fetch("run", "")
arm64_probes = %w[MemAvailable SwapFree df]
abort "the Linux ARM64 release build must log memory and disk while it compiles" unless
  arm64_probes.all? { |probe| arm64_run.include?(probe) }
arm64_first_sleep = arm64_run.index("sleep 60")
abort "the Linux ARM64 release build must log resources before its first sleep" unless
  arm64_first_sleep && arm64_probes.all? { |probe| arm64_run.index(probe) < arm64_first_sleep }
abort "the Linux ARM64 release build must link with lld (GNU ld overflows AArch64 call range)" unless
  arm64_build.fetch("env", {})["CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"].to_s.include?("-fuse-ld=lld") &&
  arm64_run.match?(/readelf -p \.comment target\/release\/temps \| grep -q 'LLD' \\\n\s*\|\| \{ echo "::error::target\/release\/temps was not linked with lld"; exit 1; \}/) &&
  release.fetch("jobs").fetch("build-linux-arm64").fetch("steps").any? { |step|
    step["name"] == "Install build dependencies" && step.fetch("run", "").split.include?("lld")
  }
# lld rewrites half of a shared GOT load, and the binary then misreads the CPU's
# features: SIGILL on Neoverse N1 (llvm/llvm-project#138254).
abort "the Linux ARM64 release build must link with --no-relax and check the linked binary" unless
  arm64_build.fetch("env", {})["CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"].to_s.include?("-C link-arg=-Wl,--no-relax") &&
  arm64_run.lines.map(&:strip).include?("python3 .github/scripts/check_arm64_got_relaxation.py target/release/temps")

otel_protobuf_compat = rust_tests.fetch("jobs").fetch("otel-protobuf-compat")
abort "OTEL protobuf compatibility must use the release runner image" unless
  otel_protobuf_compat["runs-on"] == "ubuntu-22.04"
otel_protobuf_steps = otel_protobuf_compat.fetch("steps")
protobuf_install = otel_protobuf_steps.find { |step| step["name"] == "Install protobuf compiler" }
abort "OTEL protobuf compatibility must install protobuf-compiler" unless
  protobuf_install&.fetch("run", "")&.include?("protobuf-compiler")
protobuf_compile = otel_protobuf_steps.find { |step| step["name"] == "Compile OTEL protobuf bindings" }
abort "OTEL protobuf compatibility must compile temps-otel" unless
  protobuf_compile&.fetch("run", "") == "cargo check --lib -p temps-otel"

release_steps = release.fetch("jobs").values.flat_map { |job| job.fetch("steps", []) }
bun_versions = release_steps.map { |step| step.dig("with", "bun-version") }.compact
abort "release workflow uses an unpinned Bun version" unless
  bun_versions == ["1.3.14", "1.4.2"]
wasm_pack_installs = release_steps.flat_map do |step|
  step.fetch("run", "").lines.map(&:strip).select { |line| line.include?("cargo install wasm-pack") }
end
abort "release workflow uses an unpinned wasm-pack version" unless
  wasm_pack_installs == ["cargo install wasm-pack --version 0.15.0 --locked"]

expected_sandbox_permissions = {
  "daemon-images" => publish_packages.merge("id-token" => "write"),
  "prepare-context" => read_contents,
  "build-and-push-sandbox-images" => publish_packages.merge("id-token" => "write"),
  "build-and-push-preview-gateway" => publish_packages.merge("id-token" => "write"),
}
actual_sandbox_permissions = sandbox.fetch("jobs").map do |name, job|
  [name, job["permissions"]]
end.to_h
unless sandbox["permissions"] == read_contents &&
    actual_sandbox_permissions == expected_sandbox_permissions
  abort "beta workflow permissions differ from the least-privilege allowlist"
end

sandbox_steps = release.dig("jobs", "prepare-sandbox-context", "steps")
sandbox_dependencies = sandbox_steps.find { |step| step["name"] == "Install build dependencies" }
abort "sandbox helper builds do not install protoc" unless
  sandbox_dependencies&.fetch("run", "")&.include?("protobuf-compiler")

puts "privileged workflow action pinning valid: #{privileged_action_refs.length} uses " \
  "across #{privileged_workflows.length} workflows"
puts "release permission allowlists and tool pins are valid"
RUBY

expect_decision() {
  local expected="$1"
  shift
  local actual
  actual="$("$decision_script" "$@")"
  if [[ "$actual" != "$expected" ]]; then
    fail "unexpected nightly decision for inputs '$*': expected '$expected', got '$actual'"
  fi
}

expect_decision $'should_release=true\nshould_create_tag=true\nexisting_tag=' \
  new-sha "" "" false missing success
expect_decision $'should_release=true\nshould_create_tag=true\nexisting_tag=' \
  new-sha old-tag old-sha true success success
expect_decision $'should_release=false\nshould_create_tag=false\nexisting_tag=nightly-tag' \
  same-sha nightly-tag same-sha true success success
expect_decision $'should_release=false\nshould_create_tag=false\nexisting_tag=nightly-tag' \
  same-sha nightly-tag same-sha false active success
expect_decision $'should_release=true\nshould_create_tag=false\nexisting_tag=nightly-tag' \
  same-sha nightly-tag same-sha false missing success
expect_decision $'should_release=true\nshould_create_tag=false\nexisting_tag=nightly-tag' \
  same-sha nightly-tag same-sha true failed success
expect_decision $'should_release=true\nshould_create_tag=false\nexisting_tag=nightly-tag' \
  same-sha nightly-tag same-sha false success success
# A commit that failed rust-tests.yml is never tagged or re-dispatched...
expect_decision $'should_release=false\nshould_create_tag=false\nexisting_tag=' \
  new-sha old-tag old-sha true success failed
expect_decision $'should_release=false\nshould_create_tag=false\nexisting_tag=nightly-tag' \
  same-sha nightly-tag same-sha false failed failed
# ...but a pending, missing or unknown test state still proceeds: release.yml's
# own gate waits for it or rejects it.
for tests_state in pending missing unknown; do
  expect_decision $'should_release=true\nshould_create_tag=true\nexisting_tag=' \
    new-sha old-tag old-sha true success "$tests_state"
done
if "$decision_script" new-sha old-tag old-sha true success bogus >/dev/null 2>&1; then
  fail "the nightly decision accepted an unknown tests state"
fi

channel_script="$repository_root/.github/scripts/release-channel.sh"
expect_channel() {
  local expected="$1" actual
  shift
  actual="$("$channel_script" "$@")"
  if [[ "$actual" != "$expected" ]]; then
    fail "unexpected release channel for '$*': expected '$expected', got '$actual'"
  fi
}
# Docker channels: nightlies must never move :beta, ad-hoc prereleases move
# nothing, and dry-runs never look stable.
expect_channel $'is_prerelease=false\nchannel_tag=latest' false v1.2.3
expect_channel $'is_prerelease=true\nchannel_tag=beta' false v0.1.0-beta.56
expect_channel $'is_prerelease=true\nchannel_tag=beta' false v1.0.0-rc.1
expect_channel $'is_prerelease=true\nchannel_tag=nightly' false v0.1.0-nightly.20261004.32a8e9c1
expect_channel $'is_prerelease=true\nchannel_tag=' false v0.1.0-test
expect_channel $'is_prerelease=true\nchannel_tag=' false v0.1.0-beta
expect_channel $'is_prerelease=true\nchannel_tag=beta' true main
if "$channel_script" false latest >/dev/null 2>&1; then
  fail "a malformed tag was assigned a release channel"
fi
# shellcheck disable=SC2016
grep -Fq '.github/scripts/release-channel.sh "$DRY_RUN" "$RELEASE_TAG"' "$release_workflow" ||
  fail "create-release does not use the tested channel script"

"$validation_script" true branch main >/dev/null
"$validation_script" false tag v0.1.0 >/dev/null
"$validation_script" false tag v0.1.0-beta.55 >/dev/null
"$validation_script" false tag v0.1.0-nightly.20260729.abc12345 >/dev/null
"$validation_script" false tag libraries/v0.1.0-beta.64 >/dev/null

expect_server_output() {
  local expected="$1" output
  shift
  output="$(mktemp)"
  GITHUB_OUTPUT="$output" "$validation_script" "$@" >/dev/null
  if [[ "$(cat "$output")" != "server=$expected" ]]; then
    rm -f "$output"
    fail "ref '$*' must set server=$expected"
  fi
  rm -f "$output"
}
expect_server_output true false tag v0.1.0-beta.64
expect_server_output false false tag libraries/v0.1.0-beta.64
expect_server_output false true tag libraries/v0.1.0-beta.64
expect_server_output true true branch libraries/v0.1.0-beta.64

for malformed in libraries/v0.1.0 libraries/v0.1.0-rc.1 libraries/v0.1.0-beta.01 libraries/0.1.0-beta.1 libraries/v0.1.0-beta.1/x; do
  for dry_run in true false; do
    if "$validation_script" "$dry_run" tag "$malformed" >/dev/null 2>&1; then
      fail "a malformed libraries-only tag was accepted: $malformed (dry run: $dry_run)"
    fi
  done
done

if "$validation_script" false branch main >/dev/null 2>&1; then
  fail "a non-dry branch dispatch was accepted for publishing"
fi

if "$validation_script" false tag latest >/dev/null 2>&1; then
  fail "a malformed release tag was accepted for publishing"
fi

echo "nightly release workflow wiring and publishing workflow security are valid"
python3 "$repository_root/.github/scripts/test_release_image_manifest.py"

python3 "$repository_root/.github/scripts/test_sign_release_image.py"
