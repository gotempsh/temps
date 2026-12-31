// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReleaseNotes } from './changelog'

/** Where releases older than the bundled ones are read. */
export const RELEASES_URL = 'https://github.com/gotempsh/temps/releases'

/** The published page of one release. */
export function releaseUrl(version: string): string {
  return `${RELEASES_URL}/tag/v${version}`
}

/** The pull request a change came from. */
export function pullRequestUrl(pr: number): string {
  return `https://github.com/gotempsh/temps/pull/${pr}`
}

/**
 * Whether `release` is the build that is running. The running version is a
 * tag (`v0.1.0-beta.70`); a nightly or a development build matches none.
 */
export function isRunningRelease(
  release: Pick<ReleaseNotes, 'version'>,
  runningVersion: string | undefined
): boolean {
  if (!runningVersion) return false
  return runningVersion.trim().replace(/^v/, '') === release.version
}

/**
 * `runningVersion` as the version of a published build (`0.3.0`,
 * `0.3.0-nightly.20260101.abc1234`), or nothing for a build with no release
 * page: a local one, or one whose version is not a version.
 */
export function publishedVersion(
  runningVersion: string | undefined
): string | undefined {
  const version = runningVersion?.trim().replace(/^v/, '')
  return version && /^\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?$/.test(version)
    ? version
    : undefined
}

/**
 * The releases the reader has not opened yet: those above the one they last
 * saw. Someone with no reading mark has none: a new installation is not
 * news. One whose last-seen release is no longer bundled is shown the newest
 * as new and not the whole page.
 */
export function unseenVersions(
  releases: readonly Pick<ReleaseNotes, 'version'>[],
  seenVersion: string | null
): ReadonlySet<string> {
  const versions = releases.map((release) => release.version)
  if (versions.length === 0 || seenVersion === null) return new Set()
  const seenIndex = versions.indexOf(seenVersion)
  if (seenIndex === -1) return new Set([versions[0]])
  return new Set(versions.slice(0, seenIndex))
}
