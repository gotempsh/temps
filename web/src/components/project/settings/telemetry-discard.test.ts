// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  discardQueuedMetricsDescription,
  queuedMetricsToConfirm,
} from './telemetry-discard'

test('a refusal that asks to confirm the discard yields the count', () => {
  expect(
    queuedMetricsToConfirm({
      status: 409,
      blocked_by: 'queued_metrics_discard',
      queued_metrics: 5,
    })
  ).toBe(5)
})

test('other refusals are not a discard confirmation', () => {
  expect(
    queuedMetricsToConfirm({ blocked_by: 'queued_metrics', queued_metrics: 5 })
  ).toBeNull()
  expect(queuedMetricsToConfirm({ blocked_by: 'write_mode' })).toBeNull()
  expect(queuedMetricsToConfirm(new Error('network'))).toBeNull()
  expect(queuedMetricsToConfirm(undefined)).toBeNull()
})

test('the confirmation names the count and that the points are never delivered', () => {
  expect(discardQueuedMetricsDescription(1)).toContain('1 analytics point ')
  const many = discardQueuedMetricsDescription(12)
  expect(many).toContain('12 analytics points')
  expect(many).toContain('never be delivered')
})
