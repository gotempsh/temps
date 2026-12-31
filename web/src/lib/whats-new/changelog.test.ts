// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  changeCount,
  parseChangelog,
  selectReleaseNotes,
  type ReleaseNotes,
} from './changelog'

const CHANGELOG = `# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

### Added

- **email:** Not released yet

## [0.2.0] - 2026-03-02

### Added

- **email:** Resend captured emails ([#12](https://example.invalid/issues/12))
- **otel,web:** Filter logs by environment (#13)
- Run \`temps run\` without a project
- **adr:** Record the decision ([#14](https://example.invalid/issues/14))

### Documentation

- **readme:** Explain the installer

### Fixed

- **cli:** Remove plugin publish ([#15](https://example.invalid/issues/15)) [**BREAKING**]: \`temps plugin publish\` is removed.

### Security

- **auth:** Refuse a replayed sign-in

## [v0.1.0] - 2026-02-01

### Removed

- **api:** Drop the legacy list endpoint

### Testing

- **e2e:** Cover the upgrade path

## [0.0.9] - 2026-01-01

### CI

- Cache the toolchain
`

describe('parseChangelog', () => {
  const releases = parseChangelog(CHANGELOG)

  test('reads every dated release in the order written, and no unreleased block', () => {
    expect(releases.map((release) => [release.version, release.date])).toEqual([
      ['0.2.0', '2026-03-02'],
      ['0.1.0', '2026-02-01'],
      ['0.0.9', '2026-01-01'],
    ])
  })

  test('splits a line into its scopes, text and pull request', () => {
    expect(releases[0].changes.added).toEqual([
      { text: 'Resend captured emails', scopes: ['email'], pr: 12 },
      { text: 'Filter logs by environment', scopes: ['otel', 'web'], pr: 13 },
      { text: 'Run `temps run` without a project', scopes: [] },
      { text: 'Record the decision', scopes: ['adr'], pr: 14 },
    ])
  })

  test('marks a breaking change and keeps what it says to do', () => {
    expect(releases[0].changes.fixed).toEqual([
      {
        text: 'Remove plugin publish: `temps plugin publish` is removed.',
        scopes: ['cli'],
        pr: 15,
        breaking: true,
      },
    ])
  })

  test('keeps the sections an operator reads and skips the rest', () => {
    expect(Object.keys(releases[0].changes).sort()).toEqual([
      'added',
      'fixed',
      'security',
    ])
    // Removed and deprecated are changes; tests and CI are not shown.
    expect(releases[1].changes).toEqual({
      changed: [{ text: 'Drop the legacy list endpoint', scopes: ['api'] }],
    })
    expect(releases[2].changes).toEqual({})
  })

  test('reads nothing from a document without releases', () => {
    expect(parseChangelog('')).toEqual([])
    expect(parseChangelog('# Changelog\n\n- a stray line\n')).toEqual([])
  })

  test('reads Windows line endings', () => {
    const [release] = parseChangelog(
      '## [1.0.0] - 2026-01-01\r\n\r\n### Added\r\n\r\n- **git:** Share connections\r\n'
    )
    expect(release.changes.added).toEqual([
      { text: 'Share connections', scopes: ['git'] },
    ])
  })
})

describe('selectReleaseNotes', () => {
  const releases = parseChangelog(CHANGELOG)

  test('drops the entries about the repository and the releases left empty', () => {
    const selected = selectReleaseNotes(releases)
    expect(selected.map((release) => release.version)).toEqual([
      '0.2.0',
      '0.1.0',
    ])
    expect(selected[0].changes.added?.map((entry) => entry.text)).toEqual([
      'Resend captured emails',
      'Filter logs by environment',
      'Run `temps run` without a project',
    ])
  })

  test('keeps the newest releases up to the limit', () => {
    expect(
      selectReleaseNotes(releases, 1).map((release) => release.version)
    ).toEqual(['0.2.0'])
    expect(selectReleaseNotes(releases, 0)).toEqual([])
  })

  test('does not count an emptied release against the limit', () => {
    const upkeep: ReleaseNotes = {
      version: '0.3.0',
      date: '2026-04-01',
      changes: { added: [{ text: 'Pin an action', scopes: ['ci'] }] },
    }
    expect(
      selectReleaseNotes([upkeep, ...releases], 1).map(
        (release) => release.version
      )
    ).toEqual(['0.2.0'])
  })

  test('leaves the parsed releases as they were', () => {
    selectReleaseNotes(releases)
    expect(changeCount(releases[0], 'added')).toBe(4)
  })
})

describe('changeCount', () => {
  test('counts a kind, and a kind the release lacks as none', () => {
    const [release] = parseChangelog(CHANGELOG)
    expect(changeCount(release, 'added')).toBe(4)
    expect(changeCount(release, 'performance')).toBe(0)
  })
})
