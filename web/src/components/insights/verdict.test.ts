// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  baselineVerdict,
  deletionStatus,
  directionVerdict,
  experimentStatus,
  impactVerdict,
  pageSpeedVerdict,
} from './verdict'

test('a regression is an error and no change is idle', () => {
  expect(impactVerdict('regressed')).toEqual({
    tone: 'error',
    label: 'Regressed',
  })
  expect(impactVerdict('improved').tone).toBe('ok')
  expect(impactVerdict('no_significant_change').label).toBe('No clear change')
  expect(impactVerdict('not_enough_data').tone).toBe('idle')
})

test('a baseline below normal is an error', () => {
  expect(baselineVerdict('below_normal').tone).toBe('error')
  expect(baselineVerdict('above_normal').tone).toBe('ok')
})

test('a metric moving the wrong way is worse', () => {
  expect(directionVerdict('worse').label).toBe('Worse')
  expect(directionVerdict('unknown').tone).toBe('idle')
})

test('page speed verdicts read as sentences', () => {
  expect(pageSpeedVerdict('slower_converts_less').tone).toBe('error')
  expect(pageSpeedVerdict('not_enough_data').label).toBe(
    'Needs 30 visitors per side'
  )
})

test('experiment and deletion states use the status vocabulary', () => {
  expect(experimentStatus('stopping').tone).toBe('running')
  expect(experimentStatus('stopped').tone).toBe('warn')
  expect(deletionStatus('pending').label).toBe('Queued')
  expect(deletionStatus('running').label).toBe('Deleting')
})
