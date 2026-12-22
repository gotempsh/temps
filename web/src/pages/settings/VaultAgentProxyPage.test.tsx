// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { afterEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { AgentProxyStatus } from '@/api/client'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { VaultAgentProxyPage } from './VaultAgentProxyPage'

installBrowserWindow()
afterEach(async () => {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 20))
    cleanup()
  })
})

const off: AgentProxyStatus = {
  enabled: false,
  listening: false,
  port: 7443,
  bind_address: '0.0.0.0',
  public_host: '',
  effective_host: 'temps.test',
  reason: 'The agent proxy is off, so agent keys cannot start sessions.',
  setup_path: '/settings/vault-agent-proxy',
}

function mount() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/settings/vault-agent-proxy']}>
        <BreadcrumbProvider>
          <VaultAgentProxyPage />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  return client
}

test('off: explains the proxy, and saving turns it on with the fields sent', async () => {
  const bodies: unknown[] = []
  let status = off
  const api = mockApi({
    'GET /vault-agent/proxy': () => jsonResponse(status),
    'PATCH /vault-agent/proxy': async (request) => {
      const body = (await request.json()) as Record<string, unknown>
      bodies.push(body)
      status = {
        enabled: true,
        listening: true,
        port: Number(body.port),
        bind_address: String(body.bind_address),
        public_host: String(body.public_host),
        effective_host: String(body.public_host),
      }
      return jsonResponse(status)
    },
  })
  const client = mount()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByText('What this does')).toBeTruthy())
    // Highlighting may split the command into tokens; read the whole block.
    expect(document.querySelector('pre')?.textContent).toContain(
      'vault run -- claude'
    )
    expect(ui.getByText(/Effective host: temps.test/)).toBeTruthy()
    expect(ui.getByText(/every IPv4 network interface/)).toBeTruthy()

    fireEvent.click(
      ui.getByRole('switch', { name: 'Accept agent connections' })
    )
    fireEvent.change(ui.getByLabelText('Port'), { target: { value: '8443' } })
    fireEvent.change(ui.getByLabelText('Public host'), {
      target: { value: 'agents.example.com' },
    })
    fireEvent.change(ui.getByLabelText('Bind address'), {
      target: { value: '10.0.0.5' },
    })
    expect(ui.getByText(/address 10.0.0.5 only/)).toBeTruthy()
    fireEvent.click(ui.getByRole('button', { name: /Save/ }))
    await waitFor(() => expect(ui.getByText('Listening')).toBeTruthy())
    expect(bodies).toEqual([
      {
        enabled: true,
        port: 8443,
        public_host: 'agents.example.com',
        bind_address: '10.0.0.5',
      },
    ])
    expect(ui.getByText('agents.example.com:8443')).toBeTruthy()
    expect(
      ui.getByRole('link', { name: 'Issue agent key' }).getAttribute('href')
    ).toBe('/settings/keys/new?type=agent')
  } finally {
    client.clear()
    api.restore()
  }
})

test('a host with a scheme is refused before anything is sent', async () => {
  const api = mockApi({
    'GET /vault-agent/proxy': () => jsonResponse(off),
  })
  const client = mount()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByLabelText('Public host')).toBeTruthy())
    fireEvent.change(ui.getByLabelText('Public host'), {
      target: { value: 'https://agents.example.com/' },
    })
    fireEvent.click(ui.getByRole('button', { name: /Save/ }))
    await waitFor(() =>
      expect(
        ui.getByText(
          'Enter a host name or IP address, without a scheme, port or path'
        )
      ).toBeTruthy()
    )
    expect(api.calls.some((call) => call.method === 'PATCH')).toBe(false)
  } finally {
    client.clear()
    api.restore()
  }
})

test('on but not listening shows the reason the server gives', async () => {
  const api = mockApi({
    'GET /vault-agent/proxy': () =>
      jsonResponse({
        ...off,
        enabled: true,
        reason: 'Port 7443 is already in use on this server.',
      }),
  })
  const client = mount()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByText('Not listening')).toBeTruthy())
    expect(
      ui.getByText('Port 7443 is already in use on this server.')
    ).toBeTruthy()
    expect(ui.queryByText('What this does')).toBeNull()
  } finally {
    client.clear()
    api.restore()
  }
})

test('a refused read offers no retry', async () => {
  const api = mockApi({
    'GET /vault-agent/proxy': () =>
      jsonResponse(
        {
          status: 403,
          title: 'Forbidden',
          detail:
            'Agent keys and the agent proxy are managed by an instance administrator',
        },
        403
      ),
  })
  const client = mount()
  try {
    const ui = within(document.body)
    await waitFor(() =>
      expect(
        ui.getByRole('heading', { name: 'Vault agent proxy' })
      ).toBeTruthy()
    )
    await waitFor(() =>
      expect(ui.queryByRole('status', { name: /Loading/ })).toBeNull()
    )
    expect(ui.queryByRole('button', { name: /Retry/ })).toBeNull()
    expect(ui.queryByRole('switch')).toBeNull()
  } finally {
    client.clear()
    api.restore()
  }
})

test('a bind address that is a host name or carries a port is refused before anything is sent', async () => {
  const api = mockApi({
    'GET /vault-agent/proxy': () => jsonResponse(off),
  })
  const client = mount()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByLabelText('Bind address')).toBeTruthy())
    for (const value of ['agents.example.com', '10.0.0.5:7443', '256.1.1.1']) {
      fireEvent.change(ui.getByLabelText('Bind address'), {
        target: { value },
      })
      fireEvent.click(ui.getByRole('button', { name: /Save/ }))
      await waitFor(() =>
        expect(
          ui.getByText('Enter an IP address of this server, without a port')
        ).toBeTruthy()
      )
    }
    expect(api.calls.some((call) => call.method === 'PATCH')).toBe(false)
  } finally {
    client.clear()
    api.restore()
  }
})
