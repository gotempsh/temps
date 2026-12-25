// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { dataOrThrow, gitProviderSetupPath } from './api-problem'
import { httpStatusOf } from './http-error-status'

describe('gitProviderSetupPath', () => {
  test('accepts the repository connection route from a rate limit problem', () => {
    expect(
      gitProviderSetupPath({
        setup_path: '/projects/example-app/git/change-repository',
      })
    ).toBe('/projects/example-app/git/change-repository')
    expect(
      gitProviderSetupPath({
        setup_path: '/projects/café-東京/git/change-repository',
      })
    ).toBe('/projects/café-東京/git/change-repository')
  })

  test('rejects external or unrelated routes', () => {
    expect(gitProviderSetupPath({ setup_path: 'https://evil.example' })).toBe(
      undefined
    )
    expect(gitProviderSetupPath({ setup_path: '//evil.example' })).toBe(
      undefined
    )
    expect(gitProviderSetupPath({ setup_path: '/settings/nodes' })).toBe(
      undefined
    )
    expect(
      gitProviderSetupPath({
        setup_path: '/projects/../git/change-repository',
      })
    ).toBe(undefined)
    expect(
      gitProviderSetupPath({
        setup_path: '/projects/example%2Fother/git/change-repository',
      })
    ).toBe(undefined)
  })
})

describe('dataOrThrow', () => {
  const failure = async (call: Parameters<typeof dataOrThrow>[0]) => {
    try {
      await dataOrThrow(call, 'Could not load it')
    } catch (error) {
      return error as Error
    }
    throw new Error('it did not throw')
  }

  test('keeps the status of a failure whose body is not JSON', async () => {
    const error = await failure(
      Promise.resolve({
        error: 'upstream connect error',
        response: new Response('upstream connect error', { status: 503 }),
      })
    )
    expect(error.message).toBe('Could not load it')
    expect(httpStatusOf(error)).toBe(503)
  })

  test('a request that got no answer keeps its error and has no status', async () => {
    const offline = new TypeError('Failed to fetch')
    const error = await failure(Promise.resolve({ error: offline }))
    expect(error).toBe(offline)
    expect(httpStatusOf(error)).toBeUndefined()
  })
})
