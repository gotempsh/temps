// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  commitMatches,
  readDeploymentBaseline,
  selectTriggeredDeployment,
  waitForTriggeredDeployment,
  type DeploymentCandidate,
} from './find-triggered-deployment.js'

const NEW_COMMIT = 'abcdef0123456789abcdef0123456789abcdef01'
const OLD_COMMIT = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
const OTHER_COMMIT = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'

const deployments: DeploymentCandidate[] = [
  { id: 352, commit_hash: NEW_COMMIT },
  { id: 341, commit_hash: OLD_COMMIT },
  { id: 300, commit_hash: OTHER_COMMIT },
]

describe('readDeploymentBaseline', () => {
  test('uses zero only for a successful empty snapshot', async () => {
    expect(await readDeploymentBaseline(async () => ({ data: { deployments: [] } }))).toBe(0)
    expect(await readDeploymentBaseline(async () => ({ data: { deployments } }))).toBe(352)
  })

  test('a failed or malformed snapshot cannot authorize tracking prior deployments', async () => {
    expect(await readDeploymentBaseline(async () => ({ error: 'unavailable' }))).toBeNull()
    expect(await readDeploymentBaseline(async () => ({}))).toBeNull()
    const invalid = { data: { deployments: [{ id: 0 }] } }
    expect(await readDeploymentBaseline(async () => invalid)).toBeNull()
  })

  test('a rejected lookup leaves the trigger free to proceed without tracking', async () => {
    const baseline = await readDeploymentBaseline(async () => {
      throw new Error('unavailable')
    })
    expect(baseline).toBeNull()
  })
})

describe('commitMatches', () => {
  test('accepts empty requested commit', () => {
    expect(commitMatches('abc', null)).toBe(true)
    expect(commitMatches('abc', '')).toBe(true)
    expect(commitMatches('abc', '   ')).toBe(true)
  })

  test('matches full and abbreviated SHAs either direction', () => {
    expect(commitMatches(NEW_COMMIT, 'abcdef0')).toBe(true)
    expect(commitMatches('abcdef0', NEW_COMMIT)).toBe(true)
    expect(commitMatches('ABCDEF0123', 'abcdef0')).toBe(true)
  })

  test('rejects mismatched hashes and missing deployment hash', () => {
    expect(commitMatches('deadbeef', 'abcdef0')).toBe(false)
    expect(commitMatches(null, 'abcdef0')).toBe(false)
  })
})

describe('selectTriggeredDeployment', () => {
  test('rejects the pre-trigger latest deployment (regression: latching onto prior id)', () => {
    expect(
      selectTriggeredDeployment(deployments, {
        afterId: 341,
        commit: NEW_COMMIT,
      })?.id,
    ).toBe(352)
  })

  test('returns null when only older deployments exist', () => {
    expect(
      selectTriggeredDeployment(
        [
          { id: 341, commit_hash: OLD_COMMIT },
          { id: 300, commit_hash: OTHER_COMMIT },
        ],
        { afterId: 341 },
      ),
    ).toBeNull()
  })

  test('with a confirmed empty history (first deploy) accepts the newest row', () => {
    expect(selectTriggeredDeployment(deployments, { afterId: 0 })?.id).toBe(352)
  })

  test('skips a newer row that does not match the requested commit', () => {
    const mixed: DeploymentCandidate[] = [
      { id: 360, commit_hash: 'cccccccccccccccccccccccccccccccccccccccc' },
      { id: 352, commit_hash: NEW_COMMIT },
      { id: 341, commit_hash: OLD_COMMIT },
    ]
    expect(
      selectTriggeredDeployment(mixed, {
        afterId: 341,
        commit: 'abcdef0',
      })?.id,
    ).toBe(352)
  })

  test('without commit filter returns the first id after the baseline', () => {
    expect(selectTriggeredDeployment(deployments, { afterId: 300 })?.id).toBe(352)
  })
})

describe('waitForTriggeredDeployment', () => {
  test('keeps polling until a post-baseline deployment appears', async () => {
    let calls = 0
    const result = await waitForTriggeredDeployment(
      async () => {
        calls += 1
        if (calls < 3) {
          return {
            deployments: [{ id: 341, commit_hash: OLD_COMMIT }],
          }
        }
        return {
          deployments: [
            { id: 352, commit_hash: NEW_COMMIT },
            { id: 341, commit_hash: OLD_COMMIT },
          ],
        }
      },
      {
        afterId: 341,
        commit: 'abcdef0',
        maxAttempts: 5,
        intervalMs: 1,
        sleep: async () => {},
      },
    )

    expect(result).toEqual({ ok: true, deploymentId: 352 })
    expect(calls).toBe(3)
  })

  test('returns fetch_failed when the list call errors', async () => {
    const result = await waitForTriggeredDeployment(
      async () => ({ error: new Error('boom') }),
      { afterId: 0, maxAttempts: 1, sleep: async () => {} },
    )
    expect(result.ok).toBe(false)
    if (!result.ok) {
      expect(result.error).toBe('fetch_failed')
    }
  })

  test('asks again after a failure that may pass', async () => {
    for (const status of [undefined, 408, 425, 429, 500, 503]) {
      let calls = 0
      const result = await waitForTriggeredDeployment(
        async () => (++calls === 1 ? { error: new Error('try again'), status } : { deployments: [{ id: 42 }] }),
        { afterId: 41, maxAttempts: 3, sleep: async () => {} },
      )
      expect(result).toEqual({ ok: true, deploymentId: 42 })
      expect(calls).toBe(2)
    }
  })

  test('stops at the first refusal, and reports a failure that never passes', async () => {
    const cause = new Error('no')
    for (const { status, asked } of [401, 403, 404].map((status) => ({ status, asked: 1 })).concat({ status: 503, asked: 3 })) {
      let calls = 0
      const result = await waitForTriggeredDeployment(
        async () => {
          calls++
          return { error: cause, status }
        },
        { afterId: 0, maxAttempts: 3, sleep: async () => {} },
      )
      expect(result).toEqual({ ok: false, error: 'fetch_failed', cause })
      expect(calls).toBe(asked)
    }
  })

  test('returns not_found after exhausting attempts', async () => {
    const result = await waitForTriggeredDeployment(
      async () => ({
        deployments: [{ id: 341, commit_hash: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' }],
      }),
      { afterId: 341, maxAttempts: 2, intervalMs: 1, sleep: async () => {} },
    )
    expect(result).toEqual({ ok: false, error: 'not_found' })
  })
})
