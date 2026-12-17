// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { SecurityConfig } from '@/api/client'
import {
  latestStored,
  needsRateLimitChoice,
  rebaseSecurityDraft,
  securityToForm,
  securityToPayload,
  type FeatureSwitch,
  type RateLimitState,
  type SecurityFormValues,
} from './security-features'

const states = (
  stored: SecurityConfig | undefined,
  parent?: SecurityConfig
): [FeatureSwitch, RateLimitState] => {
  const form = securityToForm(stored, parent)
  return [form.headers.state, form.rateLimiting.state]
}

/**
 * What saving sends (as JSON) after `change` edits the form: an
 * environment's when a `parent` is given, a service's otherwise.
 */
function save(
  stored: SecurityConfig | undefined,
  change: (form: SecurityFormValues) => void,
  parent?: SecurityConfig
): unknown {
  const baseline = securityToForm(stored, parent)
  const form = structuredClone(baseline)
  change(form)
  const payload = securityToPayload(
    stored,
    baseline,
    form,
    parent ? 'environment' : 'service'
  )
  return payload && JSON.parse(JSON.stringify(payload))
}

describe('securityToForm', () => {
  test('reads each feature from its own switch', () => {
    expect(states(undefined)).toEqual(['inherit', 'inherit'])
    expect(
      states({ headers: { enabled: true }, rateLimiting: { enabled: false } })
    ).toEqual(['on', 'off'])
    expect(
      states({
        enabled: true,
        headers: { enabled: false },
        rateLimiting: { enabled: true },
      })
    ).toEqual(['off', 'on'])
  })

  test('shows what a configuration saved with the shared switch does', () => {
    const headers = { preset: 'strict' }
    const rateLimiting = { maxRequestsPerMinute: 5 }
    expect(states({ enabled: true, headers, rateLimiting })).toEqual([
      'on',
      'on',
    ])
    // Off only withheld the service's limits: the instance's still apply.
    expect(states({ enabled: false, headers, rateLimiting })).toEqual([
      'off',
      'inherit',
    ])
    expect(states({ headers, rateLimiting })).toEqual(['on', 'inherit'])
    // "Inherit from global" never reached the proxy: it adds no headers.
    expect(states({ enabled: true, headers: {}, rateLimiting: {} })).toEqual([
      'off',
      'on',
    ])
    expect(states({ headers: {}, rateLimiting: {} })).toEqual([
      'off',
      'inherit',
    ])
  })

  test("an environment's shared off is no choice of its own where the service limits", () => {
    const old = { enabled: false, rateLimiting: {} }
    expect(states(old, { rateLimiting: { enabled: true } })[1]).toBe('instance')
    // The service's own Off would lift the instance's limits.
    expect(states(old, { rateLimiting: { enabled: false } })[1]).toBe(
      'instance'
    )
    expect(
      states({ enabled: false }, { rateLimiting: { enabled: false } })[1]
    ).toBe('instance')
    // The service's shared on would switch on the limits stored here.
    const withLimits = {
      enabled: false,
      rateLimiting: { maxRequestsPerMinute: 5 },
    }
    expect(states(withLimits, { enabled: true })[1]).toBe('instance')
    expect(states({ enabled: false }, { enabled: true })[1]).toBe('inherit')
    expect(states(withLimits, { enabled: false })[1]).toBe('inherit')
    expect(states(old, undefined)[1]).toBe('inherit')
  })
})

describe('securityToPayload', () => {
  test('sends nothing when neither feature was changed', () => {
    for (const stored of [
      undefined,
      {},
      { enabled: true, headers: {}, rateLimiting: {} },
      { enabled: false, headers: { preset: 'strict' } },
      { headers: { enabled: true }, rateLimiting: { enabled: false } },
    ] satisfies (SecurityConfig | undefined)[]) {
      expect(save(stored, () => {})).toBeUndefined()
    }
  })

  test('turning one feature on leaves the other not set', () => {
    expect(
      save(undefined, (form) => {
        form.headers.state = 'on'
      })
    ).toEqual({ headers: { enabled: true } })
    expect(
      save(undefined, (form) => {
        form.rateLimiting.state = 'on'
        form.rateLimiting.maxRequestsPerMinute = 30
        // What an emptied number input holds.
        form.rateLimiting.maxRequestsPerHour = NaN
      })
    ).toEqual({
      rateLimiting: {
        enabled: true,
        maxRequestsPerMinute: 30,
        whitelistIps: [],
        blacklistIps: [],
      },
    })
  })

  test('changing one feature keeps the other and everything else as stored', () => {
    const stored = {
      enabled: true,
      headers: { preset: 'strict' },
      rateLimiting: { maxRequestsPerMinute: 5, whitelistIps: ['192.0.2.1'] },
      attackMode: 'off',
    } satisfies SecurityConfig
    expect(
      save(stored, (form) => {
        form.rateLimiting.state = 'off'
      })
    ).toEqual({
      ...stored,
      rateLimiting: {
        ...stored.rateLimiting,
        enabled: false,
        blacklistIps: [],
      },
    })
    expect(
      save(stored, (form) => {
        form.headers.state = 'off'
      })
    ).toEqual({ ...stored, headers: { enabled: false, preset: 'strict' } })
  })

  test('back to "not set" keeps a service\'s shared on and the other feature', () => {
    const stored = {
      enabled: true,
      headers: { preset: 'strict' },
      rateLimiting: { maxRequestsPerMinute: 5 },
    } satisfies SecurityConfig
    const headersInherit = save(stored, (form) => {
      form.headers.state = 'inherit'
    }) as SecurityConfig
    expect(headersInherit).toEqual({
      enabled: true,
      rateLimiting: { maxRequestsPerMinute: 5 },
    })
    expect(states(headersInherit)).toEqual(['inherit', 'on'])

    const limitsInherit = save(stored, (form) => {
      form.rateLimiting.state = 'inherit'
    }) as SecurityConfig
    expect(limitsInherit).toEqual({
      enabled: true,
      headers: { preset: 'strict' },
    })
    expect(states(limitsInherit)).toEqual(['on', 'inherit'])
  })

  test('a service\'s headers back to "not set" keep its environments\' older limits on', () => {
    // Saved before the switches were split: the service's shared on is what
    // switches on limits an environment stored, such as
    // `{ rateLimiting: { maxRequestsPerMinute: 5 } }`. The proxy merges it into
    // the environment's, so dropping it would lift those limits.
    const service = {
      enabled: true,
      headers: { preset: 'strict' },
    } satisfies SecurityConfig
    const saved = save(service, (form) => {
      form.headers.state = 'inherit'
    }) as SecurityConfig
    expect(saved).toEqual({ enabled: true })
    expect(states(saved)).toEqual(['inherit', 'inherit'])
  })

  test('back to "not set" drops an environment\'s shared switch but keeps the other feature', () => {
    const service = {
      rateLimiting: { enabled: false },
    } satisfies SecurityConfig
    const stored = {
      enabled: true,
      headers: { preset: 'strict' },
      rateLimiting: { maxRequestsPerMinute: 5 },
    } satisfies SecurityConfig
    // Its shared on would otherwise switch the service's limits back on.
    expect(
      save(
        stored,
        (form) => {
          form.headers.state = 'inherit'
        },
        service
      )
    ).toEqual({ rateLimiting: { enabled: true, maxRequestsPerMinute: 5 } })
    expect(
      save(
        stored,
        (form) => {
          form.rateLimiting.state = 'inherit'
        },
        service
      )
    ).toEqual({ headers: { enabled: true, preset: 'strict' } })
  })

  test("an environment's shared off stays until rate limiting gets a choice", () => {
    const stored = { enabled: false } satisfies SecurityConfig
    const baseline = securityToForm(stored, {
      rateLimiting: { enabled: true },
    })
    const changed = (headers: FeatureSwitch, rateLimiting: RateLimitState) => ({
      headers: { ...baseline.headers, state: headers },
      rateLimiting: { ...baseline.rateLimiting, state: rateLimiting },
    })
    // Another choice for the headers leaves the limits as they are.
    expect(
      securityToPayload(
        stored,
        baseline,
        changed('on', 'instance'),
        'environment'
      )
    ).toEqual({ enabled: false, headers: { enabled: true } })
    expect(needsRateLimitChoice(changed('on', 'instance'))).toBe(false)
    // Inheriting them needs the shared switch gone, which the limits still use.
    expect(needsRateLimitChoice(changed('inherit', 'instance'))).toBe(true)
    expect(needsRateLimitChoice(changed('inherit', 'inherit'))).toBe(false)
    expect(
      securityToPayload(
        stored,
        baseline,
        changed('off', 'inherit'),
        'environment'
      )
    ).toEqual({ headers: { enabled: false } })
    expect(
      securityToPayload(stored, baseline, changed('off', 'off'), 'environment')
    ).toEqual({
      enabled: false,
      rateLimiting: { enabled: false, whitelistIps: [], blacklistIps: [] },
    })
  })

  test('only "custom" keeps header values, so a preset or inherit applies', () => {
    const stored = {
      headers: {
        enabled: true,
        preset: 'custom',
        xFrameOptions: 'DENY',
      },
    } satisfies SecurityConfig
    expect(
      save(stored, (form) => {
        form.headers.preset = 'strict'
      })
    ).toEqual({ headers: { enabled: true, preset: 'strict' } })
    expect(
      save(stored, (form) => {
        form.headers.preset = ''
      })
    ).toEqual({ headers: { enabled: true } })
    expect(
      save(stored, (form) => {
        form.headers.referrerPolicy = 'origin'
      })
    ).toEqual({
      headers: { ...stored.headers, referrerPolicy: 'origin' },
    })
  })
})

describe('rebaseSecurityDraft', () => {
  test('a feature the draft left alone follows what is stored now', () => {
    // An environment on the older shared off, under a service that inherits.
    const started = securityToForm({ enabled: false })
    const draft = structuredClone(started)
    draft.headers.state = 'inherit'
    // The service then switches its rate limiting off.
    const current = securityToForm(
      { enabled: false },
      { rateLimiting: { enabled: false } }
    )
    const rebased = rebaseSecurityDraft(draft, started, current)
    expect(rebased.headers.state).toBe('inherit')
    expect(rebased.rateLimiting.state).toBe('instance')
    // So saving asks for a rate limiting choice instead of dropping the
    // shared off, which keeps the instance limits there.
    expect(needsRateLimitChoice(draft)).toBe(false)
    expect(needsRateLimitChoice(rebased)).toBe(true)
  })

  test('a feature the draft changed keeps the change', () => {
    const started = securityToForm(undefined)
    const draft = structuredClone(started)
    draft.rateLimiting.state = 'off'
    const current = securityToForm({ rateLimiting: { enabled: true } })
    expect(rebaseSecurityDraft(draft, started, current)).toEqual({
      headers: current.headers,
      rateLimiting: draft.rateLimiting,
    })
  })
})

describe('latestStored', () => {
  const record = (updatedAt: string, id = 1) => ({ id, updated_at: updatedAt })
  const submitted = record('2026-01-01T00:00:00Z')
  const answer = record('2026-01-01T00:00:02Z')
  const saved = { over: submitted, updated: answer }

  test('the save answer stands until a newer snapshot of the record arrives', () => {
    expect(latestStored(submitted, undefined)).toBe(submitted)
    expect(latestStored(submitted, saved)).toBe(answer)
    // Read before the save finished: older than its answer.
    expect(latestStored(record('2026-01-01T00:00:01Z'), saved)).toBe(answer)
    expect(latestStored(record('2026-01-01T00:00:02Z'), saved)).toBe(answer)
    const newer = record('2026-01-01T00:00:03Z')
    expect(latestStored(newer, saved)).toBe(newer)
  })

  test('snapshots are ordered below the millisecond', () => {
    const within = {
      over: submitted,
      updated: record('2026-01-01T00:00:02.123456Z'),
    }
    // Newer, in the same millisecond.
    const newer = record('2026-01-01T00:00:02.123999Z')
    expect(latestStored(newer, within)).toBe(newer)
    expect(latestStored(record('2026-01-01T00:00:02.123456Z'), within)).toBe(
      within.updated
    )
    expect(latestStored(record('2026-01-01T00:00:02.1234Z'), within)).toBe(
      within.updated
    )
  })

  test('another record never takes the answer', () => {
    const other = record('2026-01-01T00:00:01Z', 2)
    expect(latestStored(other, saved)).toBe(other)
  })
})
