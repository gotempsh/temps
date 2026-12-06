// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'

import { serviceDeletionPlan } from './lost-service-deletion'

// CodeRabbit on #2287: a linked service on a lost node could not be
// unlinked on its own, and deleting it without unlink was refused, so the
// console offered no way out.
test('a lost linked service is deleted with its links, and says so', () => {
  const plan = serviceDeletionPlan('unavailable', 2)
  expect(plan.unlink).toBe(true)
  expect(plan.consequences).toContain('unlinked from the 2 projects')
  expect(plan.consequences).toContain('orphaned')
})

test('any other service is deleted as before', () => {
  for (const [status, links] of [
    ['running', 2],
    ['unavailable', 0],
    ['stopped', 1],
  ] as const) {
    const plan = serviceDeletionPlan(status, links)
    expect(plan.unlink).toBe(false)
    expect(plan.consequences).not.toContain('unlinked')
  }
})
