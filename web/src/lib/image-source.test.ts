// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { ImageSourceResponse } from '@/api/client'
import {
  EMPTY_IMAGE_SOURCE,
  describeDeployment,
  describeFollowed,
  formValuesOf,
  imageSourceSchema,
  intervalOptions,
  isPausedByRollback,
  isSourceChanged,
  nextPoll,
  requestOf,
  requestedOutcome,
  scanIsDue,
  scanSummary,
  shortDigest,
} from './image-source'

const DIGEST = `sha256:${'ab12'.repeat(16)}`

function source(
  overrides: Partial<ImageSourceResponse> = {}
): ImageSourceResponse {
  return {
    id: 1,
    version: '1.0',
    project_id: 3,
    environment_id: 8,
    image: 'ghcr.io/org/app',
    registry_host: 'ghcr.io',
    repository: 'org/app',
    policy: 'tag',
    tag: 'latest',
    semver_range: null,
    tag_pattern: null,
    interval_seconds: 300,
    paused: false,
    next_scan_at: '2026-12-23T10:05:00Z',
    last_scan_at: null,
    last_scan_status: null,
    last_scan_error: null,
    consecutive_failures: 0,
    last_seen_tag: null,
    last_seen_digest: null,
    last_attempted_tag: null,
    last_attempted_digest: null,
    last_attempted_at: null,
    configured_by: 1,
    created_at: '2026-12-23T10:00:00Z',
    updated_at: '2026-12-23T10:00:00Z',
    ...overrides,
  }
}

function issues(values: Partial<typeof EMPTY_IMAGE_SOURCE>): string[] {
  const parsed = imageSourceSchema.safeParse({
    ...EMPTY_IMAGE_SOURCE,
    image: 'ghcr.io/org/app',
    ...values,
  })
  return parsed.success
    ? []
    : parsed.error.issues.map(
        (issue) => `${issue.path.join('.')}: ${issue.message}`
      )
}

test('an image is given without its tag or digest', () => {
  expect(issues({ image: 'ghcr.io/org/app' })).toEqual([])
  expect(issues({ image: 'nginx' })).toEqual([])
  // The colon of a registry port is not a tag.
  expect(issues({ image: 'registry.example:5000/team/app' })).toEqual([])

  for (const image of [
    'ghcr.io/org/app:v1',
    'nginx:latest',
    'registry.example:5000/team/app:v1',
    `ghcr.io/org/app@${DIGEST}`,
  ]) {
    expect(issues({ image })).toEqual([
      'image: Leave the tag out; the policy picks it',
    ])
  }
  expect(issues({ image: '   ' })).toEqual(['image: Enter the image to follow'])
})

test('each policy asks only for what it reads', () => {
  expect(issues({ policy: 'tag', tag: ' ' })).toEqual([
    'tag: Enter the tag to follow',
  ])
  expect(issues({ policy: 'semver', tag: '', semverRange: '' })).toEqual([
    'semverRange: Enter a version range, or * for any version',
  ])
  expect(issues({ policy: 'semver', tag: '', semverRange: '>=1.0.0' })).toEqual(
    []
  )
  expect(issues({ policy: 'numerical', tag: '' })).toEqual([])
  expect(issues({ policy: 'alphabetical', tag: '' })).toEqual([])
})

test('the request carries only the fields of the chosen policy', () => {
  // The user typed a range and a pattern, then went back to one tag.
  expect(
    requestOf({
      image: ' ghcr.io/org/app ',
      policy: 'tag',
      tag: ' stable ',
      semverRange: '>=1.0.0',
      tagPattern: 'v(.*)',
      intervalSeconds: '900',
      paused: true,
    })
  ).toEqual({
    image: 'ghcr.io/org/app',
    policy: 'tag',
    tag: 'stable',
    semver_range: null,
    tag_pattern: null,
    interval_seconds: 900,
    paused: true,
  })

  expect(
    requestOf({
      image: 'ghcr.io/org/app',
      policy: 'semver',
      tag: 'latest',
      semverRange: ' >=1.0.0, <2.0.0 ',
      tagPattern: '',
      intervalSeconds: '300',
      paused: false,
    })
  ).toEqual({
    image: 'ghcr.io/org/app',
    policy: 'semver',
    tag: null,
    semver_range: '>=1.0.0, <2.0.0',
    tag_pattern: null,
    interval_seconds: 300,
    paused: false,
  })

  expect(
    requestOf({
      image: 'ghcr.io/org/app',
      policy: 'numerical',
      tag: 'latest',
      semverRange: '>=1.0.0',
      tagPattern: 'build-(\\d+)',
      intervalSeconds: '60',
      paused: false,
    })
  ).toMatchObject({
    tag: null,
    semver_range: null,
    tag_pattern: 'build-(\\d+)',
  })
})

test('a saved source fills the form, and saving it unchanged sends it back', () => {
  const saved = source({
    policy: 'semver',
    tag: null,
    semver_range: '>=1.0.0',
    tag_pattern: 'v(.*)',
    interval_seconds: 3600,
    paused: true,
  })
  const values = formValuesOf(saved)
  expect(values).toEqual({
    image: 'ghcr.io/org/app',
    policy: 'semver',
    tag: '',
    semverRange: '>=1.0.0',
    tagPattern: 'v(.*)',
    intervalSeconds: '3600',
    paused: true,
  })
  expect(requestOf(values)).toEqual({
    image: 'ghcr.io/org/app',
    policy: 'semver',
    tag: null,
    semver_range: '>=1.0.0',
    tag_pattern: 'v(.*)',
    interval_seconds: 3600,
    paused: true,
  })
  expect(formValuesOf(null)).toEqual(EMPTY_IMAGE_SOURCE)
})

test('a change names the saved source it was made on, and a first save names none', () => {
  const values = formValuesOf(source())
  expect(requestOf(values, '1.0')).toEqual({
    ...requestOf(values),
    version: '1.0',
  })
  for (const none of [undefined, null, '']) {
    expect('version' in requestOf(values, none)).toBe(false)
  }
})

test('only the refusal for a source that changed is told apart from other conflicts', () => {
  expect(
    isSourceChanged({ status: 409, title: 'Image Source Changed', detail: '…' })
  ).toBe(true)
  // A paused source also answers 409, and is not a reason to reload.
  expect(
    isSourceChanged({ status: 409, title: 'Image Source Is Paused' })
  ).toBe(false)
  expect(isSourceChanged({ status: 403, title: 'Image Source Changed' })).toBe(
    false
  )
  expect(isSourceChanged(new Error('offline'))).toBe(false)
  expect(isSourceChanged(null)).toBe(false)
})

test('what a saved source follows is named with its image and its policy', () => {
  expect(describeFollowed(source())).toBe('ghcr.io/org/app:latest')
  expect(
    describeFollowed(
      source({ policy: 'semver', tag: null, semver_range: '>=1.0.0, <2.0.0' })
    )
  ).toBe('ghcr.io/org/app, highest version in >=1.0.0, <2.0.0')
  expect(
    describeFollowed(
      source({ policy: 'numerical', tag: null, tag_pattern: 'build-(\\d+)' })
    )
  ).toBe('ghcr.io/org/app, highest number, tags matching build-(\\d+)')
  expect(describeFollowed(source({ policy: 'alphabetical', tag: null }))).toBe(
    'ghcr.io/org/app, last in order'
  )
})

test('an interval set through the API stays selectable', () => {
  expect(intervalOptions(300).map((option) => option.value)).toEqual([
    '60',
    '300',
    '900',
    '3600',
    '21600',
    '86400',
  ])
  const custom = intervalOptions(120)
  expect(custom.map((option) => option.value)).toEqual([
    '60',
    '120',
    '300',
    '900',
    '3600',
    '21600',
    '86400',
  ])
  expect(custom[1].label).toBe('Every 120 seconds')
})

test('the last scan reads as one line', () => {
  expect(scanSummary(source())).toEqual({
    tone: 'neutral',
    text: 'First scan is on its way',
  })
  expect(scanSummary(source({ paused: true }))).toEqual({
    tone: 'neutral',
    text: 'Not scanned yet',
  })
  expect(
    scanSummary(
      source({
        last_scan_status: 'ok',
        last_seen_tag: 'v1.4.0',
        last_seen_digest: DIGEST,
      })
    )
  ).toEqual({ tone: 'ok', text: 'Found v1.4.0 (sha256:ab12ab12ab12)' })
  expect(scanSummary(source({ last_scan_status: 'no_match' }))).toEqual({
    tone: 'warning',
    text: 'No tag matches the policy',
  })
  expect(
    scanSummary(
      source({
        last_scan_status: 'failed',
        last_scan_error: 'The registry refused the credentials',
        consecutive_failures: 1,
      })
    )
  ).toEqual({ tone: 'error', text: 'The registry refused the credentials' })
  expect(
    scanSummary(
      source({
        last_scan_status: 'failed',
        last_scan_error: 'The registry refused the credentials',
        consecutive_failures: 4,
      })
    ).text
  ).toBe('The registry refused the credentials (4 scans in a row)')
})

test('a digest is shortened without losing its algorithm', () => {
  expect(shortDigest(DIGEST)).toBe('sha256:ab12ab12ab12')
  expect(shortDigest('not-a-digest')).toBe('not-a-digest')
})

test('a scan is due only for a source that is scanning', () => {
  const now = Date.parse('2026-12-23T10:00:00Z')
  expect(scanIsDue(source({ next_scan_at: '2026-12-23T09:59:00Z' }), now)).toBe(
    true
  )
  expect(scanIsDue(source({ next_scan_at: '2026-12-23T10:00:15Z' }), now)).toBe(
    true
  )
  expect(scanIsDue(source({ next_scan_at: '2026-12-23T10:05:00Z' }), now)).toBe(
    false
  )
  expect(
    scanIsDue(
      source({ next_scan_at: '2026-12-23T09:59:00Z', paused: true }),
      now
    )
  ).toBe(false)
  expect(scanIsDue(null, now)).toBe(false)
})

test('a scan is watched from when it is due until its result arrives', () => {
  const now = Date.parse('2026-12-23T10:00:00Z')
  const previous = '2026-12-23T09:55:00Z'

  // Due: poll, and remember what the last result was.
  const due = nextPoll(
    source({ next_scan_at: '2026-12-23T10:00:00Z', last_scan_at: previous }),
    null,
    now
  )
  expect(due.interval).toBe(5000)
  expect(due.watch).toEqual({ lastScanAt: previous, until: now + 90_000 })

  // The scanner started the scan and moved the next one ahead. The result
  // is not in yet, so the card keeps asking.
  const running = nextPoll(
    source({ next_scan_at: '2026-12-23T10:05:02Z', last_scan_at: previous }),
    due.watch,
    now + 5000
  )
  expect(running.interval).toBe(5000)
  expect(running.watch).toEqual(due.watch)

  // The result arrived: sleep until the next scan is due (10:05:02, less
  // the 20 seconds a scan counts as due in advance).
  expect(
    nextPoll(
      source({
        next_scan_at: '2026-12-23T10:05:02Z',
        last_scan_at: '2026-12-23T10:00:08Z',
        last_scan_status: 'ok',
      }),
      running.watch,
      now + 10_000
    )
  ).toEqual({ interval: 272_000, watch: null })
})

test('a first scan is watched too, and a result that never comes is given up on', () => {
  const now = Date.parse('2026-12-23T10:00:00Z')
  const due = nextPoll(
    source({ next_scan_at: '2026-12-23T10:00:00Z' }),
    null,
    now
  )
  expect(due.watch).toEqual({ lastScanAt: null, until: now + 90_000 })

  const claimed = source({ next_scan_at: '2026-12-23T10:05:00Z' })
  expect(nextPoll(claimed, due.watch, now + 60_000).interval).toBe(5000)
  expect(nextPoll(claimed, due.watch, now + 90_000)).toEqual({
    interval: 190_000,
    watch: null,
  })
})

test('nothing is polled for a paused or absent source', () => {
  const now = Date.parse('2026-12-23T10:00:00Z')
  const watch = { lastScanAt: null, until: now + 90_000 }
  expect(nextPoll(null, watch, now)).toEqual({ interval: false, watch: null })
  expect(
    nextPoll(
      source({ next_scan_at: '2026-12-23T10:00:00Z', paused: true }),
      watch,
      now
    )
  ).toEqual({ interval: false, watch: null })
})

test('a card left open wakes up for every later scan', () => {
  const now = Date.parse('2026-12-23T10:00:00Z')
  const asleep = (nextScanAt: string) =>
    nextPoll(source({ next_scan_at: nextScanAt }), null, now)

  // Five minutes off: asked again when that scan is about to be due.
  expect(asleep('2026-12-23T10:05:00Z')).toEqual({
    interval: 280_000,
    watch: null,
  })
  // A day off: still asked every five minutes, so a change made elsewhere
  // (another person, the CLI) shows up.
  expect(asleep('2026-12-24T10:00:00Z').interval).toBe(300_000)
  // Never faster than the watch itself, and never a stop.
  expect(asleep('2026-12-23T10:00:21Z').interval).toBe(5000)
  expect(asleep('not a date').interval).toBe(300_000)

  // Once that scan is due the watch starts again.
  const later = Date.parse('2026-12-23T10:04:40Z')
  expect(
    nextPoll(source({ next_scan_at: '2026-12-23T10:05:00Z' }), null, later)
      .interval
  ).toBe(5000)
})

test('an image that waits says what for', () => {
  expect(
    scanSummary(
      source({
        last_scan_status: 'held',
        last_seen_tag: 'v2',
        last_scan_error: 'Deployment 9 is paused.',
      })
    )
  ).toEqual({
    tone: 'warning',
    text: 'Found v2, not deployed yet. Deployment 9 is paused.',
  })
})

test('only a rollback pause is reported as one', () => {
  expect(isPausedByRollback(null)).toBe(false)
  expect(isPausedByRollback(source({ paused: true }))).toBe(false)
  expect(
    isPausedByRollback(source({ paused: true, pause_reason: 'rollback' }))
  ).toBe(true)
})

test('an outcome belongs to the image that was asked for last', () => {
  const last_deployment = {
    deployment_id: 41,
    state: 'failed',
    tag: 'v1',
    digest: DIGEST,
  }
  expect(
    requestedOutcome(source({ last_attempted_digest: DIGEST, last_deployment }))
  ).toEqual({ tone: 'error', text: '#41 failed' })
  expect(
    requestedOutcome(
      source({ last_attempted_digest: 'sha256:newer', last_deployment })
    )
  ).toBeNull()
  expect(requestedOutcome(source())).toBeNull()
  expect(describeDeployment({ deployment_id: 7, state: 'completed' })).toBe(
    '#7'
  )
})
