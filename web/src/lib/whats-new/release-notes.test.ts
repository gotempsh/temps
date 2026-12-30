// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  RELEASES_URL,
  isRunningRelease,
  publishedVersion,
  pullRequestUrl,
  releaseUrl,
  unseenVersions,
} from './release-notes'

const releases = [
  { version: '0.3.0' },
  { version: '0.2.0' },
  { version: '0.1.0' },
]

describe('links', () => {
  test('point at the tagged release and the pull request', () => {
    expect(releaseUrl('0.3.0')).toBe(`${RELEASES_URL}/tag/v0.3.0`)
    expect(pullRequestUrl(42)).toBe('https://github.com/gotempsh/temps/pull/42')
  })
})

describe('isRunningRelease', () => {
  test('matches the running tag with or without its v', () => {
    expect(isRunningRelease(releases[0], 'v0.3.0')).toBe(true)
    expect(isRunningRelease(releases[0], '0.3.0')).toBe(true)
    expect(isRunningRelease(releases[0], ' v0.3.0 ')).toBe(true)
  })

  test('matches no release for another version, a nightly or a development build', () => {
    expect(isRunningRelease(releases[0], 'v0.2.0')).toBe(false)
    expect(isRunningRelease(releases[0], 'v0.3.0-nightly.20260101.abc')).toBe(
      false
    )
    expect(isRunningRelease(releases[0], 'dev')).toBe(false)
    expect(isRunningRelease(releases[0], undefined)).toBe(false)
    expect(isRunningRelease(releases[0], '')).toBe(false)
  })
})

describe('unseenVersions', () => {
  const unseen = (seen: string | null) => [...unseenVersions(releases, seen)]

  test('is every release above the one last seen', () => {
    expect(unseen('0.1.0')).toEqual(['0.3.0', '0.2.0'])
    expect(unseen('0.2.0')).toEqual(['0.3.0'])
  })

  test('is nothing once the newest was seen', () => {
    expect(unseen('0.3.0')).toEqual([])
  })

  test('is nothing for a browser with no reading mark: a new installation', () => {
    expect(unseen(null)).toEqual([])
  })

  test('is only the newest when the release last seen is no longer bundled', () => {
    expect(unseen('0.0.1')).toEqual(['0.3.0'])
  })

  test('is nothing when the build has no notes', () => {
    expect([...unseenVersions([], null)]).toEqual([])
    expect([...unseenVersions([], '0.3.0')]).toEqual([])
  })
})

describe('publishedVersion', () => {
  test('reads the version of a release or a nightly, with or without the v', () => {
    expect(publishedVersion('v0.3.0')).toBe('0.3.0')
    expect(publishedVersion(' 0.3.0-beta.4 ')).toBe('0.3.0-beta.4')
    expect(publishedVersion('v0.3.0-nightly.20260101.abc1234')).toBe(
      '0.3.0-nightly.20260101.abc1234'
    )
  })

  test('is nothing for a build with no release page', () => {
    for (const version of [undefined, '', 'dev', 'main', 'v0.3', '0.3.0/../x'])
      expect(publishedVersion(version)).toBeUndefined()
  })
})
