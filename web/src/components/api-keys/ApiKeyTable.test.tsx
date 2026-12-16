// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { getApiKeyPermissionsQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type { ApiKeyResponse, AvailablePermissions } from '@/api/client'
import { ApiKeyTable } from './ApiKeyTable'

function key(overrides: Partial<ApiKeyResponse>): ApiKeyResponse {
  return {
    id: 1,
    name: 'ci-runner-1',
    key_prefix: 'tk_example',
    role_type: 'custom',
    permissions: ['projects:read'],
    is_active: true,
    status: 'active',
    expiring_soon: false,
    expires_at: '2027-12-01T00:00:00Z',
    last_used_at: null,
    created_at: '2026-01-01T00:00:00Z',
    ...overrides,
  }
}

function render(apiKeys: ApiKeyResponse[], total = apiKeys.length) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  const permissions: AvailablePermissions = {
    permissions: [],
    roles: [
      {
        name: 'admin',
        description: 'Full access',
        permissions: ['projects:read', 'projects:write', 'keys:read'],
      },
    ],
  }
  client.setQueryData(getApiKeyPermissionsQueryKey({}), permissions)
  const noop = () => {}
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <ApiKeyTable
        apiKeys={apiKeys}
        total={total}
        expiringSoonDays={30}
        isLoading={false}
        onRetry={noop}
        retrying={false}
        onView={noop}
        onEdit={noop}
        onDelete={noop}
        onActivate={noop}
        onDeactivate={noop}
        onCreateClick={noop}
      />
    </QueryClientProvider>
  )
  client.clear()
  return html
}

/** The markup of the table row that holds `name`. */
function rowOf(html: string, name: string): string {
  const rows = html.split('<tr').filter((row) => row.includes(name))
  expect(rows).toHaveLength(1)
  return rows[0]
}

test('an enabled key past its expiry reads Expired, not Active', () => {
  const html = render([
    key({
      name: 'old-deploy-key',
      status: 'expired',
      is_active: true,
      expires_at: '2026-12-08T00:00:00Z',
    }),
  ])
  const row = rowOf(html, 'old-deploy-key')
  expect(row).toContain('Expired')
  expect(row).not.toContain('>Active<')
  expect(row).toContain('data-expiry-tone="expired"')
  expect(row).toContain('text-destructive')
})

test('a key expiring within the window gets the warning tone, a later one none', () => {
  const html = render([
    key({
      id: 1,
      name: 'soon-key',
      expiring_soon: true,
      expires_at: '2026-12-12T00:00:00Z',
    }),
    key({ id: 2, name: 'later-key', expires_at: '2027-12-01T00:00:00Z' }),
  ])
  const soon = rowOf(html, 'soon-key')
  expect(soon).toContain('data-expiry-tone="expiring-soon"')
  expect(soon).toContain('text-warning-strong')
  expect(soon).toContain('Expires within 30 days')
  expect(soon).toContain('>Active<')

  const later = rowOf(html, 'later-key')
  expect(later).toContain('data-expiry-tone="normal"')
  expect(later).not.toContain('text-warning-strong')
  expect(later).not.toContain('text-destructive')
})

test('the access level names the role and labels the permission count', () => {
  const html = render([
    key({ id: 1, name: 'admin-key', role_type: 'admin', permissions: null }),
    key({
      id: 2,
      name: 'custom-key',
      role_type: 'custom',
      permissions: ['projects:read', 'deployments:read'],
    }),
  ])
  const admin = rowOf(html, 'admin-key')
  expect(admin).toContain('>Admin<')
  expect(admin).toContain('3 permissions')
  expect(admin).not.toContain('(3)')

  const custom = rowOf(html, 'custom-key')
  expect(custom).toContain('>Custom<')
  expect(custom).toContain('2 permissions')
})

test('a page past the end is not the "no keys yet" state', () => {
  const html = render([], 21)
  expect(html).not.toContain('No API keys yet')
})

test('the empty state is compact with a short create label', () => {
  const html = render([], 0)
  expect(html).toContain('No API keys yet')
  expect(html).toContain('>Create API key<')
  expect(html).not.toContain('Create your first API key')
})
