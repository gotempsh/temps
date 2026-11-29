// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { useGettingStarted } from './useGettingStarted'

function Probe() {
  const { items, totalCount } = useGettingStarted()
  return (
    <p>
      {totalCount}:{items.map((item) => item.key).join(',')}
    </p>
  )
}

function renderAs(role: string, probe = <Probe />) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <AuthContext.Provider
          value={{
            user: {
              id: 1,
              name: 'Example User',
              username: 'example',
              avatar_url: '',
              mfa_enabled: false,
              role,
            },
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          {probe}
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  return html
}

test('an administrator is checked against every step', () => {
  const html = renderAs('admin')
  expect(html).toContain('10:')
  expect(html).toContain('temps-address')
  expect(html).toContain('dns')
  expect(html).toContain('team')
})

test('steps a role cannot read are left out instead of counted as not done', () => {
  const html = renderAs('user')
  expect(html).toContain('7:')
  // Setting the address apps call Temps at is an administrator's step.
  expect(html).not.toContain('temps-address')
  expect(html).not.toContain('dns')
  expect(html).not.toContain('team')
})

function ReachabilityStep() {
  const step = useGettingStarted().items.find((item) => item.key === 'domain')
  return (
    <p>
      {step?.label}|{step?.href}|{String(step?.done)}
    </p>
  )
}

test('the reachability step asks for an address, not a wildcard domain', () => {
  const html = renderAs('admin', <ReachabilityStep />)
  // Nothing has answered yet, so it is not done.
  expect(html).toContain(
    'Make your apps reachable|/settings#preview-domain|false'
  )
})

function DeployStep() {
  const step = useGettingStarted().items.find((item) => item.key === 'deploy')
  return (
    <p>
      {step?.href}|{step?.description}
    </p>
  )
}

test('the deployment checklist reuses template project creation', () => {
  const html = renderAs('admin', <DeployStep />)
  expect(html).toContain('/projects/new?source=templates')
  expect(html).toContain('Choose a starter template')
  expect(html).not.toContain('one click')
})

function TempsAddressStep() {
  const step = useGettingStarted().items.find(
    (item) => item.key === 'temps-address'
  )
  return (
    <p>
      {step?.label}|{step?.href}|{step?.cta}|{String(step?.done)}
    </p>
  )
}

test('the step for the address apps call Temps at links the field that sets it', () => {
  const html = renderAs('admin', <TempsAddressStep />)
  // Nothing has answered yet, so it is not done.
  expect(html).toContain(
    'Let your apps reach Temps|/settings#external-url|Set address|false'
  )
})
