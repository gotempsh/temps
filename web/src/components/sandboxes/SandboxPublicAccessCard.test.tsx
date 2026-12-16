// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type { PublicAccessResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { SandboxPublicAccessCard } from './SandboxPublicAccessCard'
import { MAX_PUBLIC_RULES } from './sandbox-public-access'

installBrowserWindow()
afterEach(cleanup)

const ROUTE = '/v1/sandboxes/sbx_1/public-access'

function response(
  overrides: Partial<PublicAccessResponse> = {}
): PublicAccessResponse {
  return {
    id: 'sbx_1',
    preview_access: 'password',
    preview_allowed_cidrs: [],
    declared_ports: [],
    rules: [],
    ...overrides,
  }
}

function rule(port: number) {
  return {
    port,
    paths: ['/api/hook'],
    whole_port: false,
    url: `https://ws-1-${port}.preview.example.com`,
    public_urls: [`https://ws-1-${port}.preview.example.com/api/hook`],
  }
}

function renderCard() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <SandboxPublicAccessCard sandboxId="sbx_1" />
    </QueryClientProvider>
  )
}

function fill(view: ReturnType<typeof renderCard>, port: string, paths = '') {
  fireEvent.change(view.getByLabelText('Port'), { target: { value: port } })
  fireEvent.change(view.getByLabelText('Public paths'), {
    target: { value: paths },
  })
  fireEvent.click(view.getByRole('button', { name: 'Make public' }))
}

test('a failed read is reported with a retry, never as "no public rules"', async () => {
  const api = mockApi({
    [`GET ${ROUTE}`]: () => jsonResponse({ title: 'Server error' }, 500),
  })
  const view = renderCard()
  await waitFor(() =>
    expect(view.getByText(/Public ports and paths unavailable/)).toBeTruthy()
  )
  expect(view.queryByText(/No public rules/)).toBeNull()
  expect(view.getByRole('button', { name: /Retry/ })).toBeTruthy()
  api.restore()
})

test('with public preview access, the card does not claim other paths are private', async () => {
  const api = mockApi({
    [`GET ${ROUTE}`]: () =>
      jsonResponse(response({ preview_access: 'public' })),
  })
  const view = renderCard()
  await waitFor(() => expect(view.getByText(/No public rules/)).toBeTruthy())
  expect(
    view.getByText(/every path follows preview access \(anyone with the link\)/)
  ).toBeTruthy()
  expect(view.queryByText(/private/i)).toBeNull()
  api.restore()
})

test('a port the sandbox did not declare is refused before anything is sent', async () => {
  const api = mockApi({
    [`GET ${ROUTE}`]: () => jsonResponse(response({ declared_ports: [3000] })),
  })
  const view = renderCard()
  await waitFor(() => expect(view.getByText(/Declared: 3000/)).toBeTruthy())
  fill(view, '4000')
  await waitFor(() =>
    expect(
      view.getByText('Port 4000 is not one this sandbox declared (3000)')
    ).toBeTruthy()
  )
  expect(api.called('POST', ROUTE)).toBe(false)
  api.restore()
})

test('a refused save stays explained beside the button and keeps the input', async () => {
  const api = mockApi({
    [`GET ${ROUTE}`]: () => jsonResponse(response()),
    [`POST ${ROUTE}`]: () =>
      jsonResponse(
        { title: 'Validation failed', detail: 'rule 0: port 3000 is in use' },
        400
      ),
  })
  const view = renderCard()
  await waitFor(() => expect(view.getByText(/No public rules/)).toBeTruthy())
  fill(view, '3000', '/api/hook')
  await waitFor(() =>
    expect(view.getByRole('alert').textContent).toContain(
      'rule 0: port 3000 is in use'
    )
  )
  expect((view.getByLabelText('Port') as HTMLInputElement).value).toBe('3000')
  expect(
    (view.getByLabelText('Public paths') as HTMLTextAreaElement).value
  ).toBe('/api/hook')
  api.restore()
})

test('at the rule limit an existing port can still change its paths', async () => {
  const full = Array.from({ length: MAX_PUBLIC_RULES }, (_, i) =>
    rule(3000 + i)
  )
  const api = mockApi({
    [`GET ${ROUTE}`]: () => jsonResponse(response({ rules: full })),
    [`POST ${ROUTE}`]: () => jsonResponse(response({ rules: full })),
  })
  const view = renderCard()
  await waitFor(() =>
    expect(view.getAllByText(/Remove/).length).toBeGreaterThan(0)
  )

  fill(view, '9999')
  await waitFor(() =>
    expect(
      view.getByText(new RegExp(`At most ${MAX_PUBLIC_RULES} ports`))
    ).toBeTruthy()
  )
  expect(api.called('POST', ROUTE)).toBe(false)

  fill(view, '3000', '/api/other')
  await waitFor(() => expect(api.called('POST', ROUTE)).toBe(true))
  api.restore()
})
