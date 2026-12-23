// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { errorListEmptyCopy } from './error-list-empty'

test('groups outside the selected environment are named, with a way to them', () => {
  expect(
    errorListEmptyCopy({
      status: 'unresolved',
      rangeLabel: 'last 24 hours',
      environmentName: 'production',
      elsewhere: 3,
    })
  ).toEqual({
    title: 'No unresolved errors in production',
    description:
      '3 groups match in other environments, or have none because their DSN is not tied to one.',
    offerAllEnvironments: true,
  })
  expect(
    errorListEmptyCopy({
      status: 'all',
      rangeLabel: 'last 24 hours',
      environmentName: 'staging',
      elsewhere: 1,
    }).description
  ).toBe(
    '1 group matches in other environments, or has none because their DSN is not tied to one.'
  )
})

test('an empty list stays plain when nothing matches anywhere, or every environment is shown', () => {
  for (const elsewhere of [0, undefined]) {
    expect(
      errorListEmptyCopy({
        status: 'unresolved',
        rangeLabel: 'last 24 hours',
        environmentName: 'production',
        elsewhere,
      })
    ).toEqual({
      title: 'No unresolved errors',
      description:
        'Nothing needs attention in the last 24 hours for the selected environment.',
      offerAllEnvironments: false,
    })
  }
  expect(
    errorListEmptyCopy({
      status: 'resolved',
      rangeLabel: 'last 7 days',
      environmentName: undefined,
      elsewhere: 5,
    })
  ).toEqual({
    title: 'No resolved errors',
    description: 'No resolved error groups found in the last 7 days.',
    offerAllEnvironments: false,
  })
  expect(
    errorListEmptyCopy({
      status: 'ignored',
      rangeLabel: 'last 7 days',
      environmentName: undefined,
      elsewhere: undefined,
    }).title
  ).toBe('No errors in this period')
})
