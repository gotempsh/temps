// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { checkContainerStreamAccess } from './container-stream-access'

const ask = async (respond: () => Response) => {
  const api = mockApi({
    'GET /projects/1/environments/2/containers/abc': respond,
  })
  try {
    return await checkContainerStreamAccess(
      { projectId: 1, environmentId: 2, containerId: 'abc' },
      new AbortController().signal
    )
  } finally {
    api.restore()
  }
}

test.each([401, 403, 404])(
  'a %i from the server is a refusal with a reason',
  async (status) => {
    const access = await ask(() => jsonResponse({ title: 'x' }, status))
    expect(access.kind).toBe('refused')
    expect('reason' in access && access.reason).toBeTruthy()
  }
)

test('a server that answers normally refuses nothing', async () => {
  expect(await ask(() => jsonResponse({ container_id: 'abc' }))).toEqual({
    kind: 'available',
  })
})

test('no answer, a passing error and a proxy 404 are all an outage', async () => {
  for (const respond of [
    () => {
      throw new TypeError('Failed to fetch')
    },
    () => jsonResponse({ title: 'x' }, 503),
    () => jsonResponse({ title: 'x' }, 408),
    () => jsonResponse({ title: 'x' }, 429),
    () => new Response('Bad gateway', { status: 502 }),
    () => new Response('404 page not found', { status: 404 }),
  ]) {
    expect(await ask(respond)).toEqual({ kind: 'unreachable' })
  }
})
