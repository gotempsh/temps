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
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type {
  AccessServiceResponse,
  AgentKeyResponse,
  UserResponse,
} from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import AgentKeyIssuePage from '@/pages/AgentKeyIssuePage'
import ApiKeyCreate from '@/pages/ApiKeyCreate'

installBrowserWindow()
afterEach(async () => {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 20))
    cleanup()
  })
})

const date = '2026-01-01T00:00:00Z'
const DAY = 24 * 60 * 60 * 1000
const SECRET = 'tkv_fixture_secret_value_0123456789'

const service: AccessServiceResponse = {
  id: 'svc_model',
  name: 'Model API',
  policy: {
    provider: 'anthropic',
    origin: 'https://api.example.com',
    path_prefixes: ['/'],
    methods: ['POST'],
  },
  has_credential: true,
  enabled: true,
  max_ttl_seconds: 3600,
  version: 1,
  created_at: date,
  updated_at: date,
}

const vault = {
  id: 'vault_fixture',
  name: 'Agents',
  service_ids: [service.id],
  version: 1,
  created_at: date,
  updated_at: date,
}

const bundle = {
  id: 'bundle_fixture',
  vault_id: vault.id,
  name: 'Model access',
  service_ids: [service.id],
  ttl_seconds: 3600,
  version: 1,
  created_at: date,
  updated_at: date,
}

function capability(canManage: boolean) {
  return {
    can_manage_services: canManage,
    can_manage_requests: canManage,
    can_save_requests: true,
    can_use_project_github: false,
    reason: 'Available',
    state: 'available',
    configured: true,
  }
}

function issuedKey(name: string, expiresAt: string): AgentKeyResponse {
  return {
    id: 41,
    name,
    key_prefix: 'tkv_fixt',
    vault_id: vault.id,
    bundle_id: bundle.id,
    bundle_name: bundle.name,
    active: true,
    expires_at: expiresAt,
    last_used_at: null,
    live_sessions: 0,
    created_at: date,
  }
}

function Location() {
  const location = useLocation()
  return (
    <output data-testid="location">
      {location.pathname}
      {location.search}
    </output>
  )
}

function routes(options: {
  capabilityFails?: boolean
  github?: boolean
  canManage?: boolean
  vaults?: number
  onIssue?: (body: Record<string, unknown>) => Response
}) {
  return mockApi({
    'GET /service-access/capability': () =>
      options.capabilityFails
        ? jsonResponse(
            { status: 503, title: 'Unavailable', detail: 'Storage is busy' },
            503
          )
        : jsonResponse(capability(options.canManage ?? true)),
    'GET /vault-agent/proxy': () =>
      jsonResponse({
        enabled: false,
        listening: false,
        port: 7443,
        public_host: '',
        effective_host: 'temps.test',
        reason: 'The agent proxy is off, so agent keys cannot start sessions.',
        setup_path: '/settings/vault-agent-proxy',
      }),
    'GET /access-vaults': () =>
      jsonResponse({
        items: options.vaults === 0 ? [] : [{ vault, services: [service] }],
        total: options.vaults ?? 1,
        page: 1,
        page_size: 20,
      }),
    'GET /access-vaults/vault_fixture': () =>
      jsonResponse({
        vault,
        services: [
          options.github
            ? {
                ...service,
                policy: {
                  ...service.policy,
                  github_repository: {
                    connection_id: 1,
                    owner: 'example',
                    repository: 'service',
                    protocol: 'api',
                  },
                },
              }
            : service,
        ],
      }),
    'GET /access-vaults/vault_fixture/bundles': () =>
      jsonResponse({ items: [bundle], total: 1, page: 1, page_size: 20 }),
    'GET /api-keys/permissions': () =>
      jsonResponse({ permissions: [], roles: [] }),
    'POST /access-vaults/vault_fixture/agent-keys': async (request) =>
      options.onIssue
        ? options.onIssue((await request.json()) as Record<string, unknown>)
        : jsonResponse({ title: 'Unexpected' }, 500),
    'POST /auth/step-up': () => jsonResponse({ verified: true }),
  })
}

function mountIssuePage() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter
        initialEntries={['/vault/vaults/vault_fixture/agent-keys/new']}
      >
        <BreadcrumbProvider>
          <Routes>
            <Route
              path="/vault/vaults/:vaultId/agent-keys/new"
              element={<AgentKeyIssuePage />}
            />
          </Routes>
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  return client
}

function mountApiKeyPage(entry: string) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: { id: 1, role: 'admin' } as unknown as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter initialEntries={[entry]}>
          <ApiKeyCreate />
          <Location />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  return client
}

test('issuing from a vault sends the bundle and a bounded expiry, then shows the key once', async () => {
  const bodies: Record<string, unknown>[] = []
  const api = routes({
    onIssue: (body) => {
      bodies.push(body)
      return jsonResponse(
        {
          key: issuedKey(String(body.name), String(body.expires_at)),
          api_key: SECRET,
          command:
            'TEMPS_URL=https://temps.test bunx @temps-sdk/cli vault run -- claude',
        },
        201
      )
    },
  })
  const client = mountIssuePage()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByText('Model access')).toBeTruthy())
    // The proxy is off: the form says so, and still issues.
    await waitFor(() => expect(ui.getByText('Agent proxy is off')).toBeTruthy())
    // The vault is fixed by the page: no vault picker.
    expect(ui.queryByRole('radiogroup', { name: 'Vault' })).toBeNull()
    fireEvent.click(ui.getByRole('button', { name: 'Create key' }))
    await waitFor(() => expect(ui.getByText('Name the key')).toBeTruthy())
    expect(bodies).toHaveLength(0)

    fireEvent.change(ui.getByLabelText('Name'), {
      target: { value: 'laptop-claude' },
    })
    fireEvent.click(ui.getByRole('radio', { name: /Model access/ }))
    const before = Date.now()
    fireEvent.click(ui.getByRole('button', { name: 'Create key' }))
    await waitFor(() => expect(ui.getByText('Agent key created')).toBeTruthy())

    expect(bodies).toHaveLength(1)
    expect(bodies[0].name).toBe('laptop-claude')
    expect(bodies[0].bundle_id).toBe('bundle_fixture')
    const expires = Date.parse(String(bodies[0].expires_at))
    expect(expires).toBeGreaterThan(before + 89 * DAY)
    expect(expires).toBeLessThan(before + 90 * DAY)

    expect((ui.getByLabelText('Agent key') as HTMLInputElement).value).toBe(
      SECRET
    )
    // Highlighting may split the command into tokens; read the whole block.
    const command = document.querySelector('pre')?.textContent ?? ''
    expect(command).toContain('vault run -- claude')
    expect(command).not.toContain(SECRET)
    expect(ui.getByText('Copy it now')).toBeTruthy()
    expect(
      ui.getByRole('link', { name: 'Back to vault' }).getAttribute('href')
    ).toBe('/vault/vaults/vault_fixture?tab=agent-keys')
  } finally {
    client.clear()
    api.restore()
  }
})

test('an administrator with MFA verifies once and the key is issued without a second submit', async () => {
  let issues = 0
  const api = routes({
    onIssue: (body) => {
      issues += 1
      if (issues === 1)
        return jsonResponse(
          {
            status: 428,
            title: 'Verification required',
            detail: 'Verify this sensitive action',
            error_code: 'STEP_UP_REQUIRED',
          },
          428
        )
      return jsonResponse(
        {
          key: issuedKey(String(body.name), String(body.expires_at)),
          api_key: SECRET,
          command:
            'TEMPS_URL=https://temps.test bunx @temps-sdk/cli vault run -- claude',
        },
        201
      )
    },
  })
  const client = mountIssuePage()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByText('Model access')).toBeTruthy())
    fireEvent.change(ui.getByLabelText('Name'), {
      target: { value: 'laptop-claude' },
    })
    fireEvent.click(ui.getByRole('radio', { name: /Model access/ }))
    fireEvent.click(ui.getByRole('button', { name: 'Create key' }))

    const code = await waitFor(() => ui.getByLabelText('TOTP or recovery code'))
    expect(ui.queryByText('Could not create agent key')).toBeNull()
    fireEvent.change(code, { target: { value: '123456' } })
    fireEvent.click(ui.getByRole('button', { name: 'Verify and continue' }))

    await waitFor(() =>
      expect((ui.getByLabelText('Agent key') as HTMLInputElement).value).toBe(
        SECRET
      )
    )
    expect(issues).toBe(2)
  } finally {
    client.clear()
    api.restore()
  }
})

test('a duplicate name is reported on the name field', async () => {
  const api = routes({
    onIssue: () =>
      jsonResponse(
        {
          status: 409,
          title: 'Conflict',
          detail: 'An API key named laptop-claude already exists',
        },
        409
      ),
  })
  const client = mountIssuePage()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByText('Model access')).toBeTruthy())
    fireEvent.change(ui.getByLabelText('Name'), {
      target: { value: 'laptop-claude' },
    })
    fireEvent.click(ui.getByRole('radio', { name: /Model access/ }))
    fireEvent.click(ui.getByRole('button', { name: 'Create key' }))
    await waitFor(() =>
      expect(
        ui.getByText('An API key named laptop-claude already exists')
      ).toBeTruthy()
    )
    expect(ui.getByLabelText('Name').getAttribute('aria-invalid')).toBe('true')
    expect(ui.queryByText('Could not create agent key')).toBeNull()
  } finally {
    client.clear()
    api.restore()
  }
})

test('a non-administrator is told who issues agent keys', async () => {
  const api = routes({ canManage: false })
  const client = mountIssuePage()
  try {
    const ui = within(document.body)
    await waitFor(() =>
      expect(
        ui.getByText('Instance administrator permission is required')
      ).toBeTruthy()
    )
    expect(ui.queryByRole('button', { name: 'Create key' })).toBeNull()
    expect(
      api.calls.some(
        (call) => call.path === '/access-vaults/vault_fixture/bundles'
      )
    ).toBe(false)
  } finally {
    client.clear()
    api.restore()
  }
})

test('the API key page opens on agent access from a link and picks the vault there', async () => {
  const api = routes({})
  const client = mountApiKeyPage('/settings/keys/new?type=agent')
  try {
    const ui = within(document.body)
    const agent = ui.getByRole('radio', { name: /Agent vault access/ })
    expect(agent.getAttribute('aria-checked')).toBe('true')
    await waitFor(() =>
      expect(ui.getByRole('radio', { name: /Agents/ })).toBeTruthy()
    )
    expect(ui.queryByRole('radio', { name: /Model access/ })).toBeNull()
    fireEvent.click(ui.getByRole('radio', { name: /Agents/ }))
    await waitFor(() =>
      expect(ui.getByRole('radio', { name: /Model access/ })).toBeTruthy()
    )
    // No "part of this link was not applied" notice for the agent params.
    expect(ui.queryByText('Part of this link was not applied')).toBeNull()
  } finally {
    client.clear()
    api.restore()
  }
})

test('with no vault the agent option explains itself and links to vault setup', async () => {
  const api = routes({ vaults: 0 })
  const client = mountApiKeyPage('/settings/keys/new')
  try {
    const ui = within(document.body)
    fireEvent.click(ui.getByRole('radio', { name: /Agent vault access/ }))
    await waitFor(() =>
      expect(
        ui.getByText(
          'No vault exists yet. A vault holds the provider key the agent uses.'
        )
      ).toBeTruthy()
    )
    expect(
      ui.getByRole('link', { name: /Set up a vault/ }).getAttribute('href')
    ).toBe('/vault')
  } finally {
    client.clear()
    api.restore()
  }
})

test('a failed permission check says so and can be retried', async () => {
  const api = routes({ capabilityFails: true })
  const client = mountIssuePage()
  try {
    const ui = within(document.body)
    await waitFor(() =>
      expect(
        ui.getByText('Could not check your vault permissions')
      ).toBeTruthy()
    )
    expect(ui.getByText('Storage is busy')).toBeTruthy()
    expect(ui.getByRole('button', { name: 'Retry' })).toBeTruthy()
    expect(
      ui.queryByText('Instance administrator permission is required')
    ).toBeNull()
  } finally {
    client.clear()
    api.restore()
  }
})

test('a bundle with a GitHub repository service is flagged as unusable by agents', async () => {
  const api = routes({ github: true })
  const client = mountIssuePage()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByText('Model access')).toBeTruthy())
    fireEvent.click(ui.getByRole('radio', { name: /Model access/ }))
    await waitFor(() =>
      expect(ui.getByText('Agents cannot use this bundle')).toBeTruthy()
    )
  } finally {
    client.clear()
    api.restore()
  }
})
