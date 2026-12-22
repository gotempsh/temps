// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, fireEvent, render } from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EnvironmentImagePolicyCard } from './EnvironmentImagePolicyCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

const POLICY = '/projects/3/environments/8/image-policy'

function policy(own: boolean, server = false, revision = 0) {
  return {
    require_digest: own,
    server_require_digest: server,
    effective_require_digest: own || server,
    revision,
  }
}

function renderCard() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <EnvironmentImagePolicyCard projectId={3} environmentId={8} />
      <Toaster />
    </QueryClientProvider>
  )
}

test('the rule is sent with the revision that was read', async () => {
  const sent: unknown[] = []
  const api = mockApi({
    [`GET ${POLICY}`]: () => jsonResponse(policy(false, false, 4)),
    [`PUT ${POLICY}`]: async (request) => {
      sent.push(await request.json())
      return jsonResponse(policy(true, false, 5))
    },
  })
  const view = renderCard()

  const toggle = await view.findByRole('switch')
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  await act(async () => {
    fireEvent.click(toggle)
  })

  expect(await view.findByText('Digests required')).toBeTruthy()
  expect(sent).toEqual([{ require_digest: true, expected_revision: 4 }])
  api.restore()
})

test("the server's rule is shown and cannot be lifted here", async () => {
  const api = mockApi({
    [`GET ${POLICY}`]: () => jsonResponse(policy(false, true)),
  })
  const view = renderCard()

  const toggle = await view.findByRole('switch')
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect((toggle as HTMLButtonElement).disabled).toBe(true)
  expect(
    view.getByText('Required by this server for every environment')
  ).toBeTruthy()
  api.restore()
})

test('a refused change says why and shows what is stored', async () => {
  let reads = 0
  const api = mockApi({
    [`GET ${POLICY}`]: () => {
      reads += 1
      return jsonResponse(policy(reads > 1, false, reads))
    },
    [`PUT ${POLICY}`]: () =>
      jsonResponse(
        { title: 'Conflict', status: 409, detail: 'It changed since' },
        409
      ),
  })
  const view = renderCard()

  await act(async () => {
    fireEvent.click(await view.findByRole('switch'))
  })

  expect(await view.findByText('It changed since')).toBeTruthy()
  expect(
    await view.findByText(/Required: an image deploys only as/)
  ).toBeTruthy()
  api.restore()
})
