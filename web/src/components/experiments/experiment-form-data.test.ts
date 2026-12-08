// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  experimentDefaults,
  experimentFlags,
  experimentSchema,
  secondaryGoalChoices,
  toCreateRequest,
  toUpdateRequest,
} from './experiment-form-data'
import { experiment, flag } from './fixtures.test-data'
import {
  endFact,
  experimentRefetchMs,
  exposureFact,
  stopLine,
} from './experiment-data'
import { lastReplacing, runningByFlag } from './flag-experiments'

describe('the experiment form', () => {
  test('a flag preset fills every variant and the first as control', () => {
    const values = experimentDefaults(undefined, flag())
    expect(values.flagKey).toBe('checkout-button')
    expect(values.variants).toEqual(['control', 'new-layout'])
    expect(values.control).toBe('control')
    expect(values.exposurePercent).toBe(100)
    expect(values.plannedDays).toBe(14)
  })

  test('only flags with two variants can run an experiment', () => {
    expect(
      experimentFlags([
        flag(),
        flag({ key: 'one', variants: [{ key: 'a', value: 'a' }] }),
        flag({ key: 'old', archived_at: '2026-01-01T00:00:00Z' }),
      ]).map((f) => f.key)
    ).toEqual(['checkout-button'])
  })

  test('the request carries the metric picked and exposure as a share', () => {
    const values = {
      ...experimentDefaults(undefined, flag()),
      name: 'Copy',
      goalId: '3',
    }
    const parsed = experimentSchema.parse({ ...values, exposurePercent: 50 })
    expect(toCreateRequest(parsed)).toEqual({
      name: 'Copy',
      hypothesis: null,
      flag_key: 'checkout-button',
      control_variant: 'control',
      variants: ['control', 'new-layout'],
      primary_goal_id: 3,
      primary_funnel_id: null,
      secondary_goal_ids: [],
      exposure_sample_rate: 0.5,
      planned_days: 14,
    })
    expect('flag_key' in toUpdateRequest(parsed)).toBe(false)
  })

  test('clearing the hypothesis of a draft clears it', () => {
    const parsed = experimentSchema.parse({
      ...experimentDefaults(experiment({ hypothesis: 'Bigger wins' })),
      hypothesis: '',
    })
    expect(toUpdateRequest(parsed).hypothesis).toBe('')
  })

  test('the form refuses a missing metric, one variant and a stray control', () => {
    const base = { ...experimentDefaults(undefined, flag()), name: 'Copy' }
    const issues = (values: object) =>
      experimentSchema
        .safeParse(values)
        .error?.issues.map((i) => i.path.join('.')) ?? []
    expect(issues(base)).toContain('goalId')
    expect(
      issues({ ...base, goalId: '1', variants: ['new-layout'] })
    ).toContain('variants')
    expect(issues({ ...base, metricKind: 'funnel', funnelId: '' })).toContain(
      'funnelId'
    )
    expect(issues({ ...base, goalId: '1', plannedDays: 91 })).toContain(
      'plannedDays'
    )
  })

  test('a draft opens with what it saved', () => {
    const values = experimentDefaults(
      experiment({
        status: 'draft',
        primary_goal_id: null,
        primary_funnel_id: 5,
        exposure_sample_rate: 0.25,
      })
    )
    expect(values.metricKind).toBe('funnel')
    expect(values.funnelId).toBe('5')
    expect(values.exposurePercent).toBe(25)
  })

  test('a fractional exposure survives editing the draft', () => {
    for (const [rate, percent] of [
      [0.015, 1.5],
      [0.004, 0.4],
    ]) {
      const draft = experiment({
        status: 'draft',
        primary_goal_id: 1,
        exposure_sample_rate: rate,
      })
      const values = experimentDefaults(draft)
      expect(values.exposurePercent).toBe(percent)
      expect(experimentSchema.safeParse(values).success).toBe(true)
      // Left alone, it is not resent; changed, it is.
      expect(toUpdateRequest(values, draft)).not.toHaveProperty(
        'exposure_sample_rate'
      )
      expect(
        toUpdateRequest({ ...values, exposurePercent: 10 }, draft)
          .exposure_sample_rate
      ).toBe(0.1)
    }
  })
})

describe('experiment facts', () => {
  test('the exposure says what it returns to while running', () => {
    expect(exposureFact(experiment())).toBe('100%, back to 10% when it ends')
    expect(exposureFact(experiment({ status: 'stopped' }))).toBe(
      '100% while it ran, now 10%'
    )
    expect(
      exposureFact(
        experiment({ status: 'draft', previous_exposure_sample_rate: null })
      )
    ).toBe('100%')
  })

  test('the end, and who ended it', () => {
    expect(endFact(experiment()).label).toBe('Ends')
    const stopped = experiment({
      status: 'stopped',
      stop_source: 'safety_check',
      stopped_at: '2026-12-03T10:00:00Z',
    })
    expect(endFact(stopped).label).toBe('Stopped')
    expect(stopLine(stopped)).toContain('Stopped automatically')
    expect(
      stopLine(experiment({ status: 'completed', stop_source: 'planned_end' }))
    ).toContain('Ended as planned')
    expect(stopLine(experiment())).toBeNull()
  })

  test('a flag finds its running experiment and its last rule replacement', () => {
    const running = runningByFlag([
      experiment(),
      experiment({ id: 8, flag_key: 'x', status: 'draft' }),
    ])
    expect(running.get('checkout-button')?.id).toBe(7)
    expect(running.has('x')).toBe(false)
    const replaced = lastReplacing(
      [
        experiment({
          id: 1,
          status: 'stopped',
          stopped_at: '2026-11-01T00:00:00Z',
          replaced_rules: [{ environment_id: 1, rules: [] }],
        }),
        experiment({
          id: 2,
          status: 'stopped',
          stopped_at: '2026-12-01T00:00:00Z',
          replaced_rules: [{ environment_id: 1, rules: [] }],
        }),
        experiment({
          id: 3,
          status: 'stopped',
          stopped_at: '2026-12-05T00:00:00Z',
          replaced_rules: [],
        }),
      ],
      'checkout-button'
    )
    expect(replaced?.id).toBe(2)
  })
})

test('a running experiment is re-read every minute, a stop every 5 s', () => {
  expect(experimentRefetchMs('running')).toBe(60_000)
  expect(experimentRefetchMs('stopping')).toBe(5_000)
  expect(experimentRefetchMs('stopped')).toBe(false)
  expect(experimentRefetchMs(undefined)).toBe(false)
})

test('the primary goal is not offered again as a secondary goal', () => {
  const goals = [
    { value: '1', label: 'Signup' },
    { value: '2', label: 'Purchase' },
  ]
  expect(secondaryGoalChoices(goals, 'goal', '1')).toEqual([
    { value: '2', label: 'Purchase' },
  ])
  // A funnel as the primary metric leaves every goal available.
  expect(secondaryGoalChoices(goals, 'funnel', '1')).toEqual(goals)
})
