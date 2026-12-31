// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { Toaster, toast } from 'sonner'
import type { UserResponse } from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'
import type { EffectivePolicy } from '@/lib/network-policy'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EnvironmentEgressCard } from './EnvironmentEgressCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

const READ = 'GET /projects/3/environments/8/network-policy'
const WRITE = 'PUT /network-policy/subjects/deployment/8/profile'

const NOT_ENFORCING = {
  configured: false,
  placed: true,
  reason:
    'This environment runs on worker-1 (off), which is not in Enforce mode, so its network policy is stored but not applied there.',
  setup_path: '/settings/network-policy',
  applying: false,
  nodes: [
    {
      node_id: 4,
      name: 'worker-1',
      mode: 'off',
      enforcing: false,
      applying: false,
    },
  ],
  nodes_withheld: false,
}
const ENFORCING = {
  configured: true,
  placed: true,
  reason: null,
  setup_path: null,
  applying: false,
  nodes: [
    {
      node_id: 4,
      name: 'worker-1',
      mode: 'enforce',
      enforcing: true,
      applying: false,
    },
  ],
  nodes_withheld: false,
}

function policy(overrides: Partial<EffectivePolicy> = {}): EffectivePolicy {
  return {
    subject_kind: 'deployment',
    subject_id: 8,
    profile: {
      egress: 'open',
      ingress: 'open',
      egress_source: 'default',
      ingress_source: 'default',
    },
    rules: [],
    inbound_links: [],
    enforcing_nodes: [],
    enforced: false,
    enforcement: NOT_ENFORCING,
    ...overrides,
  }
}

const RESTRICTED = {
  egress: 'restricted',
  ingress: 'open',
  egress_source: 'override',
  ingress_source: 'default',
}

function renderCard(role: string) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: { id: 1, role } as unknown as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter>
          <EnvironmentEgressCard projectId={3} environmentId={8} />
          <Toaster />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('an open environment says so and warns about nothing', async () => {
  const api = mockApi({ [READ]: () => jsonResponse(policy()) })
  const view = renderCard('admin')

  expect(
    await view.findByText(
      'Current profile: open (the default for environments).'
    )
  ).toBeTruthy()
  expect(
    view.getByRole('button', { name: /^Open/ }).getAttribute('aria-pressed')
  ).toBe('true')
  // Nothing is restricted, so a node that is not enforcing changes nothing.
  expect(
    view.queryByText('Not enforced where this environment runs')
  ).toBeNull()
  expect(view.queryByText('Still reachable')).toBeNull()
  api.restore()
})

test('a restricted environment lists what it still reaches and says when the node does not enforce', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(
        policy({
          profile: RESTRICTED,
          rules: [
            {
              id: 11,
              subject_kind: 'deployment',
              subject_id: 8,
              direction: 'egress',
              peer_kind: 'service',
              peer_ref: '12',
              port_start: 5432,
              port_end: null,
              protocol: 'tcp',
              action: 'allow',
              origin: 'link',
              enforceable: true,
              created_at: '2026-01-01T00:00:00Z',
              updated_at: '2026-01-01T00:00:00Z',
            },
          ],
        })
      ),
  })
  const view = renderCard('admin')

  expect(await view.findByText('Current profile: restricted.')).toBeTruthy()
  expect(view.getByText('service 12 on 5432/tcp')).toBeTruthy()
  expect(
    view.getByText('Not enforced where this environment runs')
  ).toBeTruthy()
  expect(view.getByText(NOT_ENFORCING.reason)).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Node modes' }).getAttribute('href')
  ).toBe('/settings/network-policy')
  api.restore()
})

function cidrRule(
  id: number,
  action: 'allow' | 'deny',
  peer: { kind: string; ref: string; enforceable: boolean } = {
    kind: 'cidr',
    ref: '10.20.0.0/16',
    enforceable: true,
  }
) {
  return {
    id,
    subject_kind: 'deployment',
    subject_id: 8,
    direction: 'egress',
    peer_kind: peer.kind,
    peer_ref: peer.ref,
    port_start: 5432,
    port_end: null,
    protocol: 'tcp',
    action,
    origin: 'operator',
    enforceable: peer.enforceable,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
}

test('a deny rule is listed next to the allow it overrides, not hidden behind it', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(
        policy({
          profile: RESTRICTED,
          enforced: true,
          enforcement: ENFORCING,
          rules: [cidrRule(21, 'allow'), cidrRule(22, 'deny')],
        })
      ),
  })
  const view = renderCard('admin')

  expect(await view.findByText(/deny rules are checked first/)).toBeTruthy()
  const blocked = view.getByRole('list', { name: 'Blocked by deny rules' })
  expect(blocked.textContent).toContain('cidr 10.20.0.0/16 on 5432/tcp')
  api.restore()
})

test('a hostname deny is marked as not enforced rather than as blocking', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(
        policy({
          profile: RESTRICTED,
          enforced: true,
          enforcement: ENFORCING,
          rules: [
            cidrRule(31, 'allow'),
            cidrRule(32, 'deny', {
              kind: 'hostname',
              ref: 'example.test',
              enforceable: false,
            }),
          ],
        })
      ),
  })
  const view = renderCard('admin')

  const blocked = await view.findByRole('list', {
    name: 'Blocked by deny rules',
  })
  expect(blocked.textContent).toContain('hostname example.test')
  expect(blocked.textContent).toContain('Not enforced')
  api.restore()
})

test('a hostname allow is marked as opening nothing rather than as reachable', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(
        policy({
          profile: RESTRICTED,
          enforced: true,
          enforcement: ENFORCING,
          rules: [
            cidrRule(41, 'allow'),
            cidrRule(42, 'allow', {
              kind: 'host',
              ref: 'example.test',
              enforceable: false,
            }),
          ],
        })
      ),
  })
  const view = renderCard('admin')

  const allowed = await view.findByRole('list', {
    name: 'Allowed destinations',
  })
  const [address, hostname] = Array.from(allowed.querySelectorAll('li'))
  expect(address.textContent).toContain('cidr 10.20.0.0/16')
  expect(address.textContent).not.toContain('Not reachable')
  expect(hostname.textContent).toContain('host example.test')
  expect(hostname.textContent).toContain('Not reachable through this rule')
  api.restore()
})

test('a saved change whose enforcement could not be read says so, not that it is enforced', async () => {
  let stored = policy({ enforced: true, enforcement: ENFORCING })
  let reads = 0
  const api = mockApi({
    [READ]: () => {
      reads += 1
      // The re-read after the save fails, so the answer to the save is all
      // the card has.
      return reads === 1
        ? jsonResponse(stored)
        : jsonResponse({ title: 'Unavailable', status: 503 }, 503)
    },
    [WRITE]: () => {
      stored = policy({ profile: RESTRICTED })
      return jsonResponse({ ...RESTRICTED, enforcement: null })
    },
  })
  const view = renderCard('admin')
  await view.findByText('Current profile: open (the default for environments).')

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Restricted/ }))
  })

  expect(
    await view.findByText(
      /whether it is enforced where the workload runs could not be checked/
    )
  ).toBeTruthy()
  expect(
    view.queryByText('Not enforced where this environment runs')
  ).toBeNull()
  api.restore()
})

test('an older server without an enforcement report still loads, as not checked', async () => {
  const { enforcement: _absent, ...older } = policy({
    profile: RESTRICTED,
    enforced: true,
  })
  const api = mockApi({
    [READ]: () => jsonResponse(older),
    // Its answer to a change has no report either.
    [WRITE]: () => jsonResponse({ ...RESTRICTED, egress: 'open' }),
  })
  const view = renderCard('admin')

  expect(await view.findByText('Current profile: restricted.')).toBeTruthy()
  expect(
    view.getByText(/does not report whether the policy is enforced/)
  ).toBeTruthy()
  expect(
    view.queryByText('Not enforced where this environment runs')
  ).toBeNull()
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Open/ }))
  })
  expect(await view.findByText('Outbound access set to open')).toBeTruthy()
  api.restore()
})

test('a change the nodes are still applying says so, not that it is unenforced', async () => {
  const applying = {
    ...ENFORCING,
    configured: false,
    applying: true,
    reason: 'worker-1 has not confirmed applying the latest rules yet.',
    setup_path: '/settings/network-policy',
  }
  let stored = policy({ enforced: true, enforcement: ENFORCING })
  const api = mockApi({
    [READ]: () => jsonResponse(stored),
    [WRITE]: () => {
      stored = policy({ profile: RESTRICTED, enforcement: applying })
      return jsonResponse({ ...RESTRICTED, enforcement: applying })
    },
  })
  const view = renderCard('admin')
  await view.findByText('Current profile: open (the default for environments).')
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Restricted/ }))
  })

  expect(
    await view.findByText('Being applied where this environment runs')
  ).toBeTruthy()
  expect(view.getByText(/worker-1 has not confirmed applying/)).toBeTruthy()
  expect(
    await view.findByText('Outbound access set to restricted')
  ).toBeTruthy()
  expect(
    view.queryByText('Not enforced where this environment runs')
  ).toBeNull()
  api.restore()
})

test('a reader without instance settings gets the reason and no link they cannot open', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(
        policy({
          profile: RESTRICTED,
          enforcement: {
            ...NOT_ENFORCING,
            reason:
              'This environment runs on a node where network policy is not enforced. An instance administrator can enforce it.',
            setup_path: null,
            nodes: [],
            nodes_withheld: true,
          },
        })
      ),
  })
  const view = renderCard('user')

  expect(
    await view.findByText('Not enforced where this environment runs')
  ).toBeTruthy()
  expect(
    view.getByText(/An instance administrator can enforce it/)
  ).toBeTruthy()
  expect(view.queryByRole('link', { name: 'Node modes' })).toBeNull()
  api.restore()
})

test('an open environment with a deny rule warns when the node does not enforce it', async () => {
  const api = mockApi({
    [READ]: () => jsonResponse(policy({ rules: [cidrRule(23, 'deny')] })),
  })
  const view = renderCard('admin')

  expect(
    await view.findByText('Not enforced where this environment runs')
  ).toBeTruthy()
  api.restore()
})

test('a restricted environment with no rule says nothing is allowed yet', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(
        policy({ profile: RESTRICTED, enforced: true, enforcement: ENFORCING })
      ),
  })
  const view = renderCard('admin')

  expect(await view.findByText(/Nothing is allowed yet/)).toBeTruthy()
  expect(
    view.queryByText('Not enforced where this environment runs')
  ).toBeNull()
  api.restore()
})

test('an admin switches to restricted and is told when it is not enforced', async () => {
  let sent: unknown
  // The server's state: the re-read after the change sees what was written.
  let stored = policy()
  const api = mockApi({
    [READ]: () => jsonResponse(stored),
    [WRITE]: async (request) => {
      sent = await request.json()
      stored = policy({
        profile: RESTRICTED,
        enforced: false,
        enforcement: NOT_ENFORCING,
      })
      return jsonResponse({ ...RESTRICTED, enforcement: NOT_ENFORCING })
    },
  })
  const view = renderCard('admin')
  await view.findByText('Current profile: open (the default for environments).')

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Restricted/ }))
  })

  await waitFor(() =>
    expect(
      api.called('PUT', '/network-policy/subjects/deployment/8/profile')
    ).toBe(true)
  )
  // Only the egress override is sent; ingress stays on its default.
  expect(sent).toEqual({ egress: 'restricted' })
  expect(await view.findByText('Current profile: restricted.')).toBeTruthy()
  expect(
    await view.findByText('Outbound access set to restricted, not enforced')
  ).toBeTruthy()
  expect(
    view.getByText('Not enforced where this environment runs')
  ).toBeTruthy()
  api.restore()
})

test('a refused change is reported and the profile stays as it was', async () => {
  const api = mockApi({
    [READ]: () => jsonResponse(policy()),
    [WRITE]: () =>
      jsonResponse(
        {
          title: 'Insufficient Permissions',
          status: 403,
          detail: 'This operation requires the system:admin permission',
        },
        403
      ),
  })
  const view = renderCard('admin')
  await view.findByText('Current profile: open (the default for environments).')

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Restricted/ }))
  })

  expect(await view.findByText('Could not change outbound access')).toBeTruthy()
  expect(
    await view.findByText('This operation requires the system:admin permission')
  ).toBeTruthy()
  expect(
    view.getByText('Current profile: open (the default for environments).')
  ).toBeTruthy()
  api.restore()
})

test('a project member reads the profile and cannot switch it', async () => {
  const api = mockApi({
    [READ]: () => jsonResponse(policy({ profile: RESTRICTED })),
  })
  const view = renderCard('user')

  expect(await view.findByText('Current profile: restricted.')).toBeTruthy()
  expect(
    view.getByText(
      'Read-only: only instance admins can change outbound access.'
    )
  ).toBeTruthy()
  const open = view.getByRole('button', { name: /^Open/ }) as HTMLButtonElement
  expect(open.disabled).toBe(true)
  await act(async () => {
    fireEvent.click(open)
  })
  expect(
    api.called('PUT', '/network-policy/subjects/deployment/8/profile')
  ).toBe(false)
  api.restore()
})

test('a failed read says so and offers a retry', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(
        {
          title: 'Environment Not Found',
          status: 404,
          detail: 'Environment 8 not found in project 3',
        },
        404
      ),
  })
  const view = renderCard('admin')

  expect(await view.findByText('Could not load outbound access')).toBeTruthy()
  expect(
    await view.findByText('Environment 8 not found in project 3')
  ).toBeTruthy()
  api.restore()
})
