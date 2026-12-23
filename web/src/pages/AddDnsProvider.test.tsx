// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { client } from '@/api/client/client.gen'
import { installBrowserWindow } from '@/test/dom'
import { AddDnsProvider } from './AddDnsProvider'

installBrowserWindow()
afterEach(cleanup)

function renderWizard(provider: string) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <BreadcrumbProvider>
        <MemoryRouter
          initialEntries={[`/dns-providers/add?provider=${provider}`]}
        >
          <AddDnsProvider />
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
}

test('a record scope that is not a domain stops the wizard at the step it was typed in', async () => {
  const view = renderWizard('cloudflare')
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  fireEvent.change(await view.findByLabelText(/^Name/), {
    target: { value: 'Cloudflare (example)' },
  })
  fireEvent.change(view.getByLabelText(/Only manage records under/), {
    target: { value: 'apps.example.com, not a domain' },
  })
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  expect(
    await view.findByText(/Not a domain like apps\.example\.com/)
  ).toBeTruthy()
  expect(view.queryByLabelText(/API token/i)).toBeNull()

  fireEvent.change(view.getByLabelText(/Only manage records under/), {
    target: { value: 'apps.example.com' },
  })
  fireEvent.click(view.getByRole('button', { name: /Next/ }))
  await waitFor(() => expect(view.queryByLabelText(/API token/i)).toBeTruthy())
})

test('a Namecheap provider says why it cannot be limited to a scope', async () => {
  const view = renderWizard('namecheap')
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  expect(
    await view.findByText(/can only rewrite every record in a zone at once/)
  ).toBeTruthy()
  expect(view.queryByLabelText(/Only manage records under/)).toBeNull()
})

test('a deSEC provider can be limited to a record scope, checked at the step it is typed in', async () => {
  const view = renderWizard('desec')
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  fireEvent.change(await view.findByLabelText(/^Name/), {
    target: { value: 'deSEC (example)' },
  })
  fireEvent.change(view.getByLabelText(/Only manage records under/), {
    target: { value: 'not a domain' },
  })
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  expect(
    await view.findByText(/Not a domain like apps\.example\.com/)
  ).toBeTruthy()
  expect(view.queryByLabelText(/deSEC API token/)).toBeNull()

  fireEvent.change(view.getByLabelText(/Only manage records under/), {
    target: { value: 'apps.example.com' },
  })
  fireEvent.click(view.getByRole('button', { name: /Next/ }))
  await waitFor(() =>
    expect(view.queryByLabelText(/deSEC API token/)).toBeTruthy()
  )
})

test('a deSEC provider is created with its trimmed token and record scope', async () => {
  const realFetch = globalThis.fetch
  const previousBaseUrl = client.getConfig().baseUrl
  client.setConfig({ baseUrl: 'http://console.example.test/api' })
  const requests: { method: string; url: string; body: unknown }[] = []
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const request = input instanceof Request ? input : new Request(input, init)
    requests.push({
      method: request.method,
      url: request.url,
      body: await request.json(),
    })
    // Refused, so the wizard stays where it is.
    return new Response(
      JSON.stringify({ title: 'Refused', status: 422, detail: 'test' }),
      {
        status: 422,
        headers: { 'content-type': 'application/problem+json' },
      }
    )
  }) as typeof fetch

  try {
    const view = renderWizard('desec')
    fireEvent.click(view.getByRole('button', { name: /Next/ }))
    fireEvent.change(await view.findByLabelText(/^Name/), {
      target: { value: 'deSEC (example)' },
    })
    fireEvent.change(view.getByLabelText(/Only manage records under/), {
      target: { value: 'apps.example.com' },
    })
    fireEvent.click(view.getByRole('button', { name: /Next/ }))

    // Without a token nothing is sent.
    fireEvent.click(
      await view.findByRole('button', { name: /Create provider/ })
    )
    expect(await view.findByText('API token is required')).toBeTruthy()
    expect(requests).toHaveLength(0)

    fireEvent.change(view.getByLabelText(/deSEC API token/), {
      target: { value: '  example-token  ' },
    })
    fireEvent.click(view.getByRole('button', { name: /Create provider/ }))

    await waitFor(() => expect(requests).toHaveLength(1))
    expect(requests[0]).toEqual({
      method: 'POST',
      url: 'http://console.example.test/api/dns-providers',
      body: {
        name: 'deSEC (example)',
        provider_type: 'desec',
        description: null,
        record_scope: ['apps.example.com'],
        credentials: { type: 'desec', api_token: 'example-token' },
      },
    })
  } finally {
    globalThis.fetch = realFetch
    client.setConfig({ baseUrl: previousBaseUrl })
  }
})
