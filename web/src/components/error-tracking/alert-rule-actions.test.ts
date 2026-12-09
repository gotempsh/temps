// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  NO_RULE_ACTIONS,
  parseMinEventCount,
  ruleActionsFromRule,
  ruleActionsSchema,
  levelThresholdLabel,
  ruleFilterBadges,
} from './alert-rule-actions'

test('the most severe level reads "fatal only", not "fatal or worse"', () => {
  expect(levelThresholdLabel('fatal')).toBe('fatal only')
  expect(levelThresholdLabel('error')).toBe('error or worse')
  expect(ruleFilterBadges({ min_level: 'fatal' })).toEqual(['fatal only'])
})

describe('ruleActionsSchema', () => {
  test('no actions is valid', () => {
    expect(ruleActionsSchema.parse(NO_RULE_ACTIONS)).toEqual(NO_RULE_ACTIONS)
  })

  test('the event count is 1 to 1,000,000', () => {
    const at = (n: number) =>
      ruleActionsSchema.safeParse({ ...NO_RULE_ACTIONS, min_event_count: n })
        .success
    expect(at(1)).toBe(true)
    expect(at(1_000_000)).toBe(true)
    expect(at(0)).toBe(false)
    expect(at(1_000_001)).toBe(false)
    expect(at(2.5)).toBe(false)
    expect(at(Number.NaN)).toBe(false)
  })

  test('only known levels are accepted', () => {
    expect(
      ruleActionsSchema.safeParse({ ...NO_RULE_ACTIONS, min_level: 'warning' })
        .success
    ).toBe(true)
    expect(
      ruleActionsSchema.safeParse({ ...NO_RULE_ACTIONS, min_level: 'loud' })
        .success
    ).toBe(false)
  })
})

describe('ruleActionsFromRule', () => {
  test('a saved rule fills the form; an unknown level reads as every level', () => {
    expect(
      ruleActionsFromRule({
        open_issue: true,
        min_event_count: 10,
        min_level: 'error',
      })
    ).toEqual({ open_issue: true, min_event_count: 10, min_level: 'error' })
    expect(ruleActionsFromRule({ min_level: 'loud' })).toEqual(NO_RULE_ACTIONS)
  })
})

test('an empty count means any count', () => {
  expect(parseMinEventCount('  ')).toBeNull()
  expect(parseMinEventCount('25')).toBe(25)
})

test('a card names the minimum count and level a rule sets, and nothing else', () => {
  expect(
    ruleFilterBadges({ min_event_count: 1200, min_level: 'warning' })
  ).toEqual(['≥ 1,200 events', 'warning or worse'])
  expect(ruleFilterBadges({ min_event_count: null, min_level: null })).toEqual(
    []
  )
})
