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
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EnvironmentReachabilityList } from './EnvironmentReachabilityList'

installBrowserWindow()
afterEach(cleanup)

const address = (host: string, state: string, wayIn: string | null) => ({
  address: host,
  audience: 'public',
  source: 'custom_domain',
  custom_domain_id: 1 as number | null,
  way_in: wayIn,
  state,
  reason:
    state === 'reachable'
      ? ''
      : `${host} points at an address Temps does not know.`,
  action: null,
  network: null,
  nothing_set_up: false,
  findings: [],
  private_dns: null as { ranges: string[] } | null,
})

const domain = (id: number, host: string, environmentId: number | null) => ({
  id,
  domain: host,
  project_id: 7,
  status: 'active',
  created_at: 0,
  updated_at: 0,
  environment:
    environmentId === null ? null : { id: environmentId, slug: 'production' },
  redirect_to: id === 1 ? 'https://www.example.test' : null,
  status_code: id === 1 ? 301 : null,
})

/** What is asked of the page from an environment's onboarding line. */
const added: number[] = []
afterEach(() => {
  added.length = 0
})

function renderList(
  addresses: ReturnType<typeof address>[],
  runs: { id: number; state: string; address: string }[] = [],
  domains?: ReturnType<typeof domain>[],
  environmentsDown = false,
  environmentState = 'reachable'
) {
  mockApi({
    'GET /projects/7/environments': () =>
      environmentsDown
        ? jsonResponse(
            { title: 'Unavailable', detail: 'Database is down' },
            503
          )
        : jsonResponse([{ id: 3, name: 'production', slug: 'production' }]),
    'GET /projects/7/environments/3/reachability': () =>
      jsonResponse({
        state: environmentState,
        summary: 'Public at app.example.test',
        addresses,
      }),
    'GET /projects/7/environments/3/reachability/runs': () =>
      jsonResponse(runs),
  })
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <EnvironmentReachabilityList
          projectId={7}
          projectSlug="example"
          domains={domains as never}
          domainMenu={(d) => (
            <button type="button">Actions for {d.domain}</button>
          )}
          onAddDomain={(environmentId) => added.push(environmentId)}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('every address is one row under its environment, without a summary', async () => {
  const view = renderList([
    address('app.example.test', 'reachable', 'cdn:cloudflare'),
    address('example.temps.test', 'reachable', 'direct:control-plane'),
  ])

  await view.findByRole('link', { name: 'Make another address reachable' })
  expect(view.getByRole('heading', { name: 'production' })).toBeTruthy()
  expect(view.getByRole('link', { name: 'app.example.test' })).toBeTruthy()
  expect(view.getByRole('link', { name: 'example.temps.test' })).toBeTruthy()
  expect(view.getAllByRole('listitem')).toHaveLength(2)
  // The rows say it; the environment does not repeat it.
  expect(view.queryByText('Public at app.example.test')).toBeNull()
})

test('a custom domain appears once, on its address, with its actions and redirect', async () => {
  const view = renderList(
    [address('app.example.test', 'reachable', 'cdn:cloudflare')],
    [],
    [domain(1, 'app.example.test', 3), domain(2, 'old.example.test', null)]
  )

  await view.findByText('Redirects to https://www.example.test (301)')
  expect(view.getAllByText('app.example.test')).toHaveLength(1)
  expect(
    view.getByRole('button', { name: 'Actions for app.example.test' })
  ).toBeTruthy()
  // A domain on no environment of this project still appears, once.
  const other = view.getByRole('region', { name: 'Other domains' })
  expect(other.textContent).toContain('old.example.test')
  expect(view.getAllByText('old.example.test')).toHaveLength(1)
})

test('an address that needs attention shows its reason', async () => {
  const view = renderList([
    address('app.example.test', 'unknown', null),
    address('example.temps.test', 'reachable', 'direct:control-plane'),
  ])

  await view.findByText('Unknown')
  expect(
    view.getByText('app.example.test points at an address Temps does not know.')
  ).toBeTruthy()
  // Nothing on record is not the same as no way in.
  expect(view.queryByText(/No way in yet/)).toBeNull()
  expect(view.getByText('Anyone · This server')).toBeTruthy()
})

/** A domain whose DNS answers only a private address, on purpose. */
const internal = (host: string) => ({
  ...address(host, 'unknown', null),
  reason: `${host} is internal: it resolves only to 10.0.0.5, in the private network 10.0.0.0/8, so only clients that can route there, on that network or over a VPN, can open it. Temps can't check it from here.`,
  action: { kind: 'make_reachable', label: 'Make it public' } as never,
  private_dns: { ranges: ['10.0.0.0/8'] },
})

test('a domain that resolves only privately reads as internal, not "Unknown · Anyone"', async () => {
  const view = renderList(
    [internal('app.internal.example.com')],
    [],
    undefined,
    false,
    'unknown'
  )

  await view.findByText('Private network')
  expect(view.queryByText('Unknown')).toBeNull()
  expect(view.getByText('Private: 10.0.0.0/8 only')).toBeTruthy()
  expect(view.queryByText(/Anyone/)).toBeNull()
  expect(view.getByText(/only clients that can route there/)).toBeTruthy()
  // Making it public is offered, quietly, to someone who wanted that.
  const makePublic = view.getByRole('link', { name: 'Make it public' })
  expect(makePublic.getAttribute('href')).toContain('audience=public')
  expect(makePublic.getAttribute('href')).toContain(
    'address=app.internal.example.com'
  )
  // The environment has an address: "Make it reachable" is not its fix, and
  // nothing claims an address is verified reachable.
  expect(view.queryByRole('link', { name: 'Make it reachable' })).toBeNull()
  expect(
    view.queryByRole('link', { name: 'Make another address reachable' })
  ).toBeNull()
  // It asks for a public address, not the internal one again.
  expect(
    view.getByRole('link', { name: 'Add public address' }).getAttribute('href')
  ).toContain('audience=public')
})

test('an internal domain beside a local-only address still offers a public one', async () => {
  const view = renderList(
    [internal('app.internal.example.com'), localAddress('app.localho.st')],
    [],
    undefined,
    false,
    'unknown'
  )

  await view.findByText('Private network')
  expect(view.getByRole('link', { name: 'Add public address' })).toBeTruthy()
})

test('a public address that needs fixing keeps "Make it reachable" beside an internal one', async () => {
  const view = renderList(
    [
      internal('app.internal.example.com'),
      address('app.example.test', 'not_reachable', null),
    ],
    [],
    undefined,
    false,
    'unknown'
  )

  await view.findByText('Private network')
  expect(view.getByText('Not reachable')).toBeTruthy()
  expect(view.getByRole('link', { name: 'Make it reachable' })).toBeTruthy()
  expect(view.queryByRole('link', { name: 'Add public address' })).toBeNull()
})

test('an unknown address without private DNS still reads as unknown', async () => {
  const view = renderList(
    [address('app.example.test', 'unknown', null)],
    [],
    undefined,
    false,
    'unknown'
  )

  await view.findByText('Unknown')
  expect(view.queryByText('Private network')).toBeNull()
  expect(view.getByText('Anyone')).toBeTruthy()
  expect(view.getByRole('link', { name: 'Make it reachable' })).toBeTruthy()
})

test('a certificate that broke an address shows why, and where to fix it', async () => {
  const view = renderList([
    {
      ...address('app.example.test', 'not_reachable', 'direct:control-plane'),
      reason:
        'The certificate for app.example.test expired on 30 November 2026.',
      action: {
        kind: 'open_ingress',
        label: 'Open certificates',
        href: '/domains',
        command: null,
      } as never,
    },
  ])

  await view.findByText(
    'The certificate for app.example.test expired on 30 November 2026.'
  )
  expect(
    view.getByRole('link', { name: 'Open certificates' }).getAttribute('href')
  ).toBe('/domains')
})

test('a reachable address whose certificate is about to expire says so', async () => {
  const message =
    'The certificate for app.example.test expires on 9 December 2026 and its last renewal failed.'
  const view = renderList([
    {
      ...address('app.example.test', 'reachable', 'direct:control-plane'),
      findings: [
        {
          kind: 'certificate_expiring',
          level: 'warning',
          message,
          action: {
            kind: 'open_ingress',
            label: 'Open certificates',
            href: '/domains',
            command: null,
          },
        },
        // A note is not a problem and is not shown here.
        {
          kind: 'plain_http_allowed',
          level: 'info',
          message: 'Plain HTTP is served, as you chose.',
          action: null,
        },
      ] as never,
    },
  ])

  await view.findByText(message)
  expect(view.getByText('Reachable')).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Open certificates' }).getAttribute('href')
  ).toBe('/domains')
  expect(view.queryByText('Plain HTTP is served, as you chose.')).toBeNull()
})

test('only a setup that did not end well is mentioned', async () => {
  const failed = renderList(
    [address('app.example.test', 'reachable', 'direct:control-plane')],
    [{ id: 9, state: 'failed', address: 'other.example.test' }]
  )
  await waitFor(() =>
    expect(failed.getByText(/Setup for other.example.test/)).toBeTruthy()
  )
  expect(failed.getByRole('link', { name: 'Open it' })).toBeTruthy()
  cleanup()

  const done = renderList(
    [address('app.example.test', 'reachable', 'direct:control-plane')],
    [{ id: 8, state: 'succeeded', address: 'app.example.test' }]
  )
  await done.findByRole('link', { name: 'app.example.test' })
  expect(done.queryByText(/Setup/)).toBeNull()
})

test('a failed refresh of the environments keeps the rows and says so', async () => {
  let environmentsDown = false
  mockApi({
    'GET /projects/7/environments': () =>
      environmentsDown
        ? jsonResponse(
            { title: 'Unavailable', detail: 'Database is down' },
            503
          )
        : jsonResponse([{ id: 3, name: 'production', slug: 'production' }]),
    'GET /projects/7/environments/3/reachability': () =>
      jsonResponse({
        state: 'reachable',
        summary: '',
        addresses: [
          address('app.example.test', 'reachable', 'direct:control-plane'),
        ],
      }),
    'GET /projects/7/environments/3/reachability/runs': () => jsonResponse([]),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <EnvironmentReachabilityList projectId={7} projectSlug="example" />
      </MemoryRouter>
    </QueryClientProvider>
  )
  await view.findByRole('link', { name: 'app.example.test' })

  environmentsDown = true
  await act(() => client.refetchQueries())

  await view.findByText(/Database is down/)
  expect(view.getByRole('link', { name: 'app.example.test' })).toBeTruthy()
})

test('environments that cannot load still list every domain with its actions', async () => {
  const view = renderList(
    [],
    [],
    [domain(1, 'app.example.test', 3), domain(2, 'other.example.test', null)],
    true
  )

  await view.findByText(/Database is down/)
  expect(view.getByRole('heading', { name: 'Domains' })).toBeTruthy()
  expect(
    view.getByRole('button', { name: 'Actions for app.example.test' })
  ).toBeTruthy()
  expect(
    view.getByRole('button', { name: 'Actions for other.example.test' })
  ).toBeTruthy()
})

test('a domain that moved to another environment is listed only where it is now', async () => {
  // The check for environment 3 still names domain 1, which is now on an
  // environment this project does not list.
  const view = renderList(
    [address('app.example.test', 'reachable', 'direct:control-plane')],
    [],
    [domain(1, 'app.example.test', 9)]
  )

  await view.findByRole('heading', { name: 'Other domains' })
  await waitFor(() =>
    expect(view.queryByText('No address yet', { exact: false })).toBeTruthy()
  )
  expect(view.getAllByRole('link', { name: 'app.example.test' })).toHaveLength(
    1
  )
})

test('a renamed domain is listed by its new name, not on the check for its old one', async () => {
  // The check still names domain 1 by the hostname it had before the rename.
  const view = renderList(
    [address('old.example.test', 'reachable', 'direct:control-plane')],
    [],
    [domain(1, 'new.example.test', 3)]
  )

  await view.findByRole('link', { name: 'new.example.test' })
  expect(view.queryByRole('link', { name: 'old.example.test' })).toBeNull()
  expect(
    view.getAllByRole('button', { name: 'Actions for new.example.test' })
  ).toHaveLength(1)
})

test('domains still loading show a placeholder, not "No address yet"', async () => {
  const api = mockApi({
    'GET /projects/7/environments': () =>
      jsonResponse([{ id: 3, name: 'production', slug: 'production' }]),
    'GET /projects/7/environments/3/reachability': () =>
      jsonResponse({ state: 'unreachable', summary: '', addresses: [] }),
    'GET /projects/7/environments/3/reachability/runs': () => jsonResponse([]),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const list = (domainsPending: boolean) => (
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <EnvironmentReachabilityList
          projectId={7}
          projectSlug="example"
          domains={domainsPending ? undefined : []}
          domainsPending={domainsPending}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const view = render(list(true))
  await view.findByRole('heading', { name: 'production' })
  await waitFor(() =>
    expect(api.called('GET', '/projects/7/environments/3/reachability')).toBe(
      true
    )
  )
  await act(() => new Promise((resolve) => setTimeout(resolve, 50)))

  expect(view.queryByText(/No address yet/)).toBeNull()
  expect(view.container.querySelector('.animate-pulse')).not.toBeNull()

  view.rerender(list(false))
  await view.findByText(/No address yet/)
})

test('domains that failed to load never make an environment read as empty', async () => {
  const api = mockApi({
    'GET /projects/7/environments': () =>
      jsonResponse([{ id: 3, name: 'production', slug: 'production' }]),
    'GET /projects/7/environments/3/reachability': () =>
      jsonResponse({ state: 'unreachable', summary: '', addresses: [] }),
    'GET /projects/7/environments/3/reachability/runs': () => jsonResponse([]),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  // No `domains`: their request failed, so they are unknown.
  const list = (domains?: ReturnType<typeof domain>[]) => (
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <EnvironmentReachabilityList
          projectId={7}
          projectSlug="example"
          domains={domains as never}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const view = render(list())
  await view.findByRole('link', { name: 'Make it reachable' })
  await waitFor(() =>
    expect(api.called('GET', '/projects/7/environments/3/reachability')).toBe(
      true
    )
  )
  await act(() => new Promise((resolve) => setTimeout(resolve, 50)))
  expect(view.queryByText(/No address yet/)).toBeNull()

  // Known to have none: now it is empty.
  view.rerender(list([]))
  await view.findByText(/No address yet/)
})

/** The address a local install gives an app: it opens on this computer only. */
const localAddress = (host: string) => ({
  ...address(host, 'not_reachable', null),
  source: 'generated',
  custom_domain_id: null,
  reason: `${host} only resolves to this computer.`,
})

test('an app with only a local address and no domain shows what it has, what is missing, and Add domain', async () => {
  const view = renderList([localAddress('shop-production.localho.st')], [], [])

  // The address it has, not as a failure.
  await view.findByText('This computer only')
  expect(
    view.getByRole('link', { name: 'shop-production.localho.st' })
  ).toBeTruthy()
  expect(view.queryByText('Not reachable')).toBeNull()
  // What is missing, in words.
  const onboarding = view.container.querySelector('[data-onboarding="domains"]')
  expect(onboarding?.textContent).toContain(
    'shop-production.localho.st is for this computer only. No domain is set up for anyone else to get in.'
  )
  // The next step, where the gap is said.
  fireEvent.click(
    within(onboarding as HTMLElement).getByRole('button', {
      name: 'Add domain',
    })
  )
  // For the environment whose button it is.
  expect(added).toEqual([3])
})

test('with a custom domain the page is past onboarding, and a local address is still not a failure', async () => {
  const view = renderList(
    [
      address('app.example.test', 'reachable', 'direct:control-plane'),
      localAddress('shop-production.localho.st'),
    ],
    [],
    [domain(1, 'app.example.test', 3)]
  )

  await view.findByText('This computer only')
  expect(view.container.querySelector('[data-onboarding="domains"]')).toBeNull()
  expect(view.queryByText('Not reachable')).toBeNull()
})

test('an address that broke is still a failure, local or not', async () => {
  const view = renderList(
    [address('app.example.test', 'not_reachable', null)],
    [],
    [domain(1, 'app.example.test', 3)]
  )

  await view.findByText('Not reachable')
  expect(view.queryByText('This computer only')).toBeNull()
  expect(view.container.querySelector('[data-onboarding="domains"]')).toBeNull()
})

/** A name on this server's network, which Temps opened from the server. */
const opened = (host: string, extent: 'network' | 'this_computer') => ({
  ...address(host, 'unknown', null),
  reason: `Temps opened http://${host}:8080/ from the server.`,
  action: { kind: 'make_reachable', label: 'Make it public' } as never,
  private_dns: { ranges: ['192.168.0.0/16'] },
  extent,
  internal: {
    state: 'reachable',
    extent,
    url: `http://${host}:8080/`,
    reason: '',
  },
})

test('an address Temps opened on its network is reachable there, and said not to be public', async () => {
  const view = renderList(
    [opened('app.internal.example.com', 'network')],
    [],
    undefined,
    false,
    'unknown'
  )

  await view.findByText('Reachable on your network')
  expect(view.getByText('Not open from the internet')).toBeTruthy()
  // The link is the one that opened, port and scheme included.
  expect(
    view
      .getByRole('link', { name: 'app.internal.example.com' })
      .getAttribute('href')
  ).toBe('http://app.internal.example.com:8080/')
  // Public is an offer: no warning, no primary "Make it reachable".
  expect(view.getByRole('link', { name: 'Make it public' })).toBeTruthy()
  expect(view.queryByText(/Not reachable/)).toBeNull()
  expect(view.queryByRole('link', { name: 'Make it reachable' })).toBeNull()
  expect(view.getByRole('link', { name: 'Add public address' })).toBeTruthy()
})

test('an address that lost the internet says that first, though it opens on the network', async () => {
  const view = renderList(
    [
      {
        ...opened('shop.example.com', 'network'),
        lost_internet_at: '2026-12-01T10:00:00Z',
      } as never,
    ],
    [],
    undefined,
    false,
    'unknown'
  )

  const lost = await view.findByText('Not reachable from the internet')
  const inside = view.getByText('Reachable on your network')
  expect(
    lost.compareDocumentPosition(inside) & Node.DOCUMENT_POSITION_FOLLOWING
  ).toBeTruthy()
  // It is a break: the fix is the main button, not an offer.
  expect(view.getByRole('link', { name: 'Make it reachable' })).toBeTruthy()
  expect(view.queryByRole('link', { name: 'Add public address' })).toBeNull()
})

test('an address that lost the internet is a break even when it opens on the server only', async () => {
  const view = renderList(
    [
      {
        ...opened('shop.example.com', 'this_computer'),
        lost_internet_at: '2026-12-01T10:00:00Z',
      } as never,
      opened('app.internal.example.com', 'network'),
    ],
    [],
    undefined,
    false,
    'unknown'
  )

  await view.findByText('Not reachable from the internet')
  expect(view.getByRole('link', { name: 'Make it reachable' })).toBeTruthy()
  expect(view.queryByRole('link', { name: 'Add public address' })).toBeNull()
})

/** Reads the console from another computer than the one Temps runs on. */
async function fromElsewhere(check: () => Promise<void>) {
  const before = window.location.href
  window.location.href = 'https://console.example.com/'
  try {
    await check()
  } finally {
    window.location.href = before
  }
}

test('an address that opens on the server only is no link from another computer', async () => {
  const addresses = [
    opened('shop.localho.st', 'this_computer'),
    // Known by its name alone, before anything was checked.
    localAddress('old.localho.st'),
  ]
  await fromElsewhere(async () => {
    const view = renderList(addresses)
    await view.findByText('Reachable on the server only')
    expect(view.getByText('shop.localho.st')).toBeTruthy()
    expect(view.queryByRole('link', { name: 'shop.localho.st' })).toBeNull()
    expect(view.queryByRole('link', { name: 'old.localho.st' })).toBeNull()
    cleanup()
  })
  const view = renderList(addresses)
  await view.findByText('Reachable on this computer')
  expect(view.getByRole('link', { name: 'shop.localho.st' })).toBeTruthy()
})

test('an address that does not open on the server itself says so, with what fixes that first', async () => {
  const view = renderList(
    [
      {
        ...localAddress('shop.localho.st'),
        action: { kind: 'make_reachable', label: 'Make it reachable' },
        internal: {
          state: 'not_reachable',
          extent: 'this_computer',
          reason: 'Nothing answers.',
          action: {
            kind: 'open_ingress',
            label: 'Check which address and port the Temps proxy listens on',
            href: '/settings/ingress',
          },
        },
      } as never,
    ],
    [],
    undefined,
    false,
    'not_reachable'
  )
  const row = within(await view.findByRole('listitem'))
  expect(row.getByText('Not reachable')).toBeTruthy()
  expect(row.queryByText('This computer only')).toBeNull()
  const fix = row.getByRole('link', {
    name: 'Check which address and port the Temps proxy listens on',
  })
  expect(fix.getAttribute('href')).toBe('/settings/ingress')
  const other = row.getByRole('link', { name: 'Make it reachable' })
  expect(
    fix.compareDocumentPosition(other) & Node.DOCUMENT_POSITION_FOLLOWING
  ).toBeTruthy()
})
