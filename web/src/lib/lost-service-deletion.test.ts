// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'

import { serviceDeletionPlan } from './lost-service-deletion'

// CodeRabbit on #2287: a linked service on a lost node could not be
// unlinked on its own, and deleting it without unlink was refused, so the
// console offered no way out. Greptile: the console reads only the first
// page of links (and a failed read looks like none), so the plan does not
// depend on that count.
test('a lost service is deleted with every link, whatever the console read', () => {
  const plan = serviceDeletionPlan('unavailable')
  expect(plan.unlink).toBe(true)
  expect(plan.consequences).toContain('unlinked from every project')
  expect(plan.consequences).not.toMatch(/the \d+ project/)
})

// CodeRabbit on #2287: the lost node is not reached, so nothing on it is
// erased; the confirmation must not say it is.
test('a lost service does not promise to erase what stays on its node', () => {
  const plan = serviceDeletionPlan('unavailable')
  expect(plan.consequences).not.toContain('permanently removed')
  expect(plan.consequences).toContain('stay on the lost node')
  expect(plan.consequences).toContain('orphaned')
})

test('any other service is deleted as before', () => {
  for (const status of ['running', 'stopped', 'failed']) {
    const plan = serviceDeletionPlan(status)
    expect(plan.unlink).toBe(false)
    expect(plan.consequences).toContain('permanently removed')
    expect(plan.consequences).not.toContain('unlinked')
  }
})
