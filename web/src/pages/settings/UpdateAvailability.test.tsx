// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { UpdateAvailability } from './UpdateAvailability'

function render(
  overrides: Partial<Parameters<typeof UpdateAvailability>[0]> = {}
) {
  return renderToStaticMarkup(
    <UpdateAvailability
      latestVersion="v0.1.0-beta.67"
      updateAvailable={false}
      comparison="up_to_date"
      currentVersion="v0.1.0-nightly.20261205.aaaa1111"
      releaseUrl={null}
      checked
      error={null}
      canApply
      onUpdate={() => {}}
      {...overrides}
    />
  )
}

test('a build newer than the channel is not reported as up to date', () => {
  const html = render({ comparison: 'ahead_of_channel' })
  expect(html).toContain(
    'Running a newer build than this channel&#x27;s newest release'
  )
  expect(html).toContain('v0.1.0-beta.67')
  expect(html).not.toContain('Up to date')
  expect(html).not.toContain('Update now')
})

test('running the channel newest release reads as up to date', () => {
  const html = render({ currentVersion: 'v0.1.0-beta.67' })
  expect(html).toContain(
    'Up to date — the newest release on this channel is v0.1.0-beta.67.'
  )
  expect(html).not.toContain('Running a newer build')
})

test('a release that cannot be ordered is not reported as up to date', () => {
  const html = render({ comparison: 'undetermined' })
  expect(html).toContain('It could not be established whether it is newer')
  expect(html).toContain('v0.1.0-beta.67')
  expect(html).not.toContain('Up to date')
  expect(html).not.toContain('Update now')
})

test('an available release offers the update', () => {
  const html = render({
    updateAvailable: true,
    comparison: 'update_available',
  })
  expect(html).toContain('is available')
  expect(html).toContain('Update now')
  expect(html).not.toContain('Running a newer build')
})

test('before any check the ahead state is not claimed', () => {
  const html = render({ comparison: 'ahead_of_channel', checked: false })
  expect(html).toContain('No newer release has been found')
  expect(html).not.toContain('Running a newer build')
})
