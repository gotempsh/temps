// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { toast } from 'sonner'
import type {
  GetProjectsResponse,
  SetupDnsResponse,
  UserResponse,
} from '@/api/client'
import { getProjectsOptions } from '@/api/client/@tanstack/react-query.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import {
  CONSOLE_MAX_SCROLL,
  ConsoleShell,
  NEAR_THE_END,
  expectOnlyConsoleScrolled,
} from '@/test/console-shell'
import { installBrowserWindow } from '@/test/dom'
import { installFakeScrollLayout } from '@/test/fake-scroll-layout'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EmailDomainDetail } from './EmailDomainDetail'

installBrowserWindow()
const layout = installFakeScrollLayout()
afterEach(cleanup)

const DOMAIN = {
  id: 7,
  domain: 'mail.example.com',
  status: 'verified',
  provider_id: 5,
  created_at: '2026-10-12T00:00:00Z',
  updated_at: '2026-10-12T00:00:00Z',
}
const PROVIDER = {
  id: 5,
  name: 'Primary relay',
  provider_type: 'ses',
  region: 'eu-test-1',
  is_active: true,
  credentials: {},
  created_at: '2026-10-12T00:00:00Z',
  updated_at: '2026-10-12T00:00:00Z',
}

function renderDomain({
  domain = DOMAIN,
  dnsProviders = [] as unknown[],
  provider = PROVIDER,
  otherProviders = [] as unknown[],
  storedDomain = DOMAIN as Record<string, unknown>,
  role = 'admin',
  routes = {} as Parameters<typeof mockApi>[0],
} = {}) {
  mockApi(routes)
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(['email-domain', 7], { domain, dns_records: [] })
  client.setQueryData(['email-stats', 7], {
    total: 0,
    sent: 0,
    failed: 0,
    captured: 0,
    queued: 0,
    sending: 0,
    delivery_unknown: 0,
  })
  client.setQueryData(['email-providers'], [provider, ...otherProviders])
  client.setQueryData(['email-domains'], [storedDomain])
  client.setQueryData(['dns-providers'], dnsProviders)
  client.setQueryData(['email-domain-projects', 7], [])
  client.setQueryData(
    getProjectsOptions({ query: { page: 1, per_page: 100 } }).queryKey,
    {
      projects: [{ id: 1, slug: 'my-app', name: 'my-app' }],
      total: 1,
      page: 1,
      per_page: 100,
    } as unknown as GetProjectsResponse
  )
  const user = { id: 1, role } as unknown as UserResponse
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter initialEntries={['/email/domains/7']}>
          <BreadcrumbProvider>
            <ConsoleShell>
              <Routes>
                <Route
                  path="/email/domains/:id"
                  element={<EmailDomainDetail />}
                />
              </Routes>
            </ConsoleShell>
          </BreadcrumbProvider>
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('"Authorize a project" scrolls the page to the authorized projects, not the shell', async () => {
  // On a phone the panel sits below the main column, at the end of the page.
  layout.place('#authorized-projects', NEAR_THE_END)
  const view = renderDomain()
  fireEvent.click(
    await view.findByRole('button', { name: 'Authorize a project' })
  )
  expectOnlyConsoleScrolled(layout, CONSOLE_MAX_SCROLL)
})

/**
 * Runs automatic DNS setup with the server answering `answer`, and returns the
 * page with how often it asked for verification.
 */
async function setupDnsAnswering(
  answer: SetupDnsResponse,
  statusOnceVerified = 'pending',
  recordsOnceVerified: unknown[] = []
) {
  const pending = { ...DOMAIN, status: 'pending' }
  let verifications = 0
  const view = renderDomain({
    domain: pending,
    dnsProviders: [{ id: 3, name: 'Example DNS', provider_type: 'cloudflare' }],
    routes: {
      'POST /email-domains/7/setup-dns': () => jsonResponse(answer),
      'POST /email-domains/7/verify': () => {
        verifications += 1
        return jsonResponse({
          domain: { ...DOMAIN, status: statusOnceVerified },
          dns_records: recordsOnceVerified,
        })
      },
    },
  })
  fireEvent.keyDown(
    (await view.findByText('Select DNS provider')).closest('button')!,
    { key: 'ArrowDown' }
  )
  fireEvent.click(
    await within(document.body).findByRole('option', { name: /Example DNS/ })
  )
  fireEvent.click(view.getByRole('button', { name: 'Setup automatically' }))
  return { view, verifications: () => verifications }
}

const REFUSED_MX =
  "Not created: DNS record conflict for MX 'send' in zone example.com: 10 feedback.example.net is already there, but so are other MX values (5 mx.example.org)"

/** One setup result per `[type, name, success]`; what fails says why. */
function results(...records: [string, string, boolean][]) {
  return records.map(([record_type, name, success]) => ({
    record_type,
    name,
    success,
    automatic: success,
    message: success ? `${record_type} record already in place` : REFUSED_MX,
  }))
}

test('DNS setup that found every record in place is not announced as creating them', async () => {
  const success = spyOn(toast, 'success').mockImplementation(() => 'id')
  try {
    const message =
      'All 2 DNS records for mail.example.com were already in place; nothing was changed'
    await setupDnsAnswering({
      success: true,
      records_created: 0,
      total_records: 2,
      results: [],
      message,
    })
    await waitFor(() =>
      expect(success).toHaveBeenCalledWith('DNS records are in place', {
        description: message,
      })
    )
  } finally {
    success.mockRestore()
  }
})

test('DNS setup that created only some records says what happened to the others', async () => {
  const warning = spyOn(toast, 'warning').mockImplementation(() => 'id')
  try {
    const message =
      'Created 1 of 3 DNS records for mail.example.com; 1 already in place; 1 not created.'
    await setupDnsAnswering({
      success: false,
      records_created: 1,
      total_records: 3,
      results: results(
        ['TXT', 'send.mail.example.com', false],
        ['MX', 'send.mail.example.com', true],
        ['CNAME', 'sel1._domainkey.mail.example.com', true]
      ),
      message,
    })
    await waitFor(() =>
      expect(warning).toHaveBeenCalledWith('Some DNS records created', {
        description: message,
      })
    )
  } finally {
    warning.mockRestore()
  }
})

test('a refused MX is shown and does not keep the domain from being verified', async () => {
  const warning = spyOn(toast, 'warning').mockImplementation(() => 'id')
  try {
    const message =
      'Created 2 of 3 DNS records for mail.example.com; 1 not created.'
    const { view, verifications } = await setupDnsAnswering(
      {
        success: false,
        records_created: 2,
        total_records: 3,
        results: results(
          ['TXT', 'mail.example.com', true],
          ['TXT', 'sel1._domainkey.mail.example.com', true],
          ['MX', 'mail.example.com', false]
        ),
        message,
      },
      'verified',
      // The MX is there, and so are the others it was refused for.
      [
        {
          record_type: 'MX',
          name: 'mail.example.com',
          value: 'feedback.example.net',
          priority: 10,
          status: 'verified',
        },
      ]
    )
    await waitFor(() => expect(verifications()).toBe(1))
    await waitFor(() =>
      expect(view.queryByText('Manual DNS configuration')).toBeNull()
    )
    expect(warning).toHaveBeenCalledWith('Some DNS records created', {
      description: message,
    })
    // The domain is verified, and the whole reason is still on the page, on a line of its own that wraps.
    const reason = view.getByText(REFUSED_MX)
    expect(reason.className).toContain('w-full')
    expect(reason.className).toContain('[overflow-wrap:anywhere]')
  } finally {
    warning.mockRestore()
  }
})

test('a refused required record is not followed by a verification that cannot pass', async () => {
  const { view, verifications } = await setupDnsAnswering({
    success: false,
    records_created: 2,
    total_records: 3,
    results: results(
      ['TXT', 'mail.example.com', false],
      ['TXT', 'sel1._domainkey.mail.example.com', true],
      ['MX', 'mail.example.com', true]
    ),
    message: 'Created 2 of 3 DNS records for mail.example.com; 1 not created.',
  })
  await view.findByText(REFUSED_MX)
  expect(verifications()).toBe(0)
  // The manual steps must not send the reader into the conflict just avoided.
  view.getByText(/follow its message above instead of adding it as shown/)
})

test('a refused record the operator fixed is not reported once the domain is verified', async () => {
  const { view, verifications } = await setupDnsAnswering(
    {
      success: false,
      records_created: 1,
      total_records: 2,
      results: results(
        ['TXT', 'mail.example.com', false],
        ['TXT', 'sel1._domainkey.mail.example.com', true]
      ),
      message:
        'Created 1 of 2 DNS records for mail.example.com; 1 not created.',
    },
    'verified'
  )
  await view.findByText('DNS setup incomplete')
  expect(verifications()).toBe(0)

  fireEvent.click(view.getByRole('button', { name: 'Verify DNS' }))
  await waitFor(() =>
    expect(view.queryByText('DNS setup incomplete')).toBeNull()
  )
  expect(view.queryByText(REFUSED_MX)).toBeNull()
})

test('the manual steps say to merge an existing SPF record, not to add a second one', async () => {
  const view = renderDomain({ domain: { ...DOMAIN, status: 'pending' } })
  const step = await view.findByText(/If a name already has an SPF record/)
  expect(step.textContent).toContain(
    'Merge the value above into the existing record'
  )
  expect(view.queryByText(/automatic setup could not add/)).toBeNull()
})

for (const [role, allowed] of [
  ['admin', true],
  ['user', false],
] as const) {
  test(`${role}: enabling and confirming an SMTP domain is ${allowed ? 'offered' : 'left to an administrator'}`, async () => {
    const provider = { ...PROVIDER, provider_type: 'smtp' }
    const paused = renderDomain({
      provider,
      role,
      storedDomain: { ...DOMAIN, status: 'pending', needs_review: false },
    })
    await paused.findByText('Sending is paused')
    expect(
      paused.queryByRole('button', { name: 'Enable sending' }) !== null
    ).toBe(allowed)
    cleanup()

    const unconfirmed = renderDomain({
      provider,
      role,
      storedDomain: { ...DOMAIN, needs_review: true },
    })
    await unconfirmed.findByText('One sender domain needs review')
    expect(unconfirmed.queryByText('Sending is paused')).toBeNull()
    expect(
      unconfirmed.queryByRole('button', { name: 'Confirm' }) !== null
    ).toBe(allowed)
  })
}

const BACKUP = { ...PROVIDER, id: 9, name: 'Backup SES' }
const FALLBACK = {
  domain_id: 7,
  provider_id: 9,
  provider_name: 'Backup SES',
  provider_type: 'ses',
  provider_is_active: true,
  status: 'pending',
  verification_error: null,
  last_verified_at: null,
  dns_records: [
    {
      record_type: 'TXT',
      name: 'send.mail.example.com',
      value: 'v=spf1 include:two.example ~all',
      priority: null,
      status: 'pending',
      note: 'A name can have only one SPF record',
      combined_value: 'v=spf1 include:one.example include:two.example ~all',
    },
  ],
  created_at: '2026-10-12T00:00:00Z',
}
const FALLBACKS = '/email-domains/7/fallback-providers'

test('a domain without another provider says what a fallback needs', async () => {
  const view = renderDomain({
    routes: { [`GET ${FALLBACKS}`]: () => jsonResponse([]) },
  })
  await view.findByText(/No other active email provider is configured/)
  const link = view.getByRole('link', { name: 'Add provider' })
  expect(link.getAttribute('href')).toBe('/email/providers/new')
})

test('a fallback shows the records to publish and is verified in place', async () => {
  let fallback = FALLBACK
  const view = renderDomain({
    otherProviders: [BACKUP],
    routes: {
      [`GET ${FALLBACKS}`]: () => jsonResponse([fallback]),
      [`POST ${FALLBACKS}/9/verify`]: () => {
        fallback = { ...FALLBACK, status: 'verified' }
        return jsonResponse(fallback)
      },
    },
  })
  await view.findByText('Not sending yet')
  view.getByText('A name can have only one SPF record')
  view.getByText('v=spf1 include:one.example include:two.example ~all')
  const row = view.getByText('Not sending yet').closest('li') as HTMLElement
  fireEvent.click(within(row).getByRole('button', { name: 'Verify DNS' }))
  await view.findByText('Ready')
})

test('the order of the fallbacks changes with one click', async () => {
  const second = { ...FALLBACK, provider_id: 11, provider_name: 'Third' }
  let order = [FALLBACK, second]
  const sent: unknown[] = []
  const view = renderDomain({
    routes: {
      [`GET ${FALLBACKS}`]: () => jsonResponse(order),
      [`PUT ${FALLBACKS}`]: async (request) => {
        sent.push(await request.json())
        order = [second, FALLBACK]
        return jsonResponse(order)
      },
    },
  })
  fireEvent.click(
    await view.findByRole('button', { name: 'Try Third earlier' })
  )
  await waitFor(() => expect(sent).toEqual([{ provider_ids: [11, 9] }]))
  await waitFor(() =>
    expect(
      (
        view.getByRole('button', {
          name: 'Try Third earlier',
        }) as HTMLButtonElement
      ).disabled
    ).toBe(true)
  )
})

test('only an administrator enables a fallback on an SMTP relay', async () => {
  const smtp = { ...FALLBACK, provider_type: 'smtp', dns_records: [] }
  const routes = { [`GET ${FALLBACKS}`]: () => jsonResponse([smtp]) }
  const user = renderDomain({ role: 'user', routes })
  await user.findByText(/an instance administrator enables sending/)
  expect(user.queryByRole('button', { name: 'Enable sending' })).toBeNull()
  cleanup()
  const admin = renderDomain({ routes })
  await admin.findByRole('button', { name: 'Enable sending' })
})

test('a domain its fallback sends for is not shown as paused', async () => {
  const smtp = { ...PROVIDER, provider_type: 'smtp' }
  const pending = { ...DOMAIN, status: 'pending' }
  const ready = { ...FALLBACK, status: 'verified' }
  const captured = /are captured, not delivered/
  const show = (fallback: typeof FALLBACK, storedDomain = pending) =>
    renderDomain({
      domain: pending,
      provider: smtp,
      storedDomain,
      routes: { [`GET ${FALLBACKS}`]: () => jsonResponse([fallback]) },
    })

  const sending = show(ready)
  await sending.findByText(/Backup SES sends the emails from mail.example.com/)
  sending.getByText('Primary relay is not sending')
  sending.getByText('Sending by fallback')
  expect(sending.queryByText(captured)).toBeNull()
  // Still enabled from here.
  sending.getByRole('button', { name: 'Enable sending' })
  cleanup()

  const unknown = show(ready, { ...DOMAIN, id: 8 })
  await unknown.findByText(/When Primary relay does not send, Backup SES does/)
  expect(unknown.queryByText(/may be captured/)).toBeNull()
  cleanup()

  for (const fallback of [FALLBACK, { ...ready, provider_is_active: false }]) {
    const paused = show(fallback)
    await paused.findByText(captured)
    paused.getByText('Sending is paused')
    paused.getByText('Sending paused')
    cleanup()
  }
})

test('a list asked for before the order changed does not undo it', async () => {
  const second = { ...FALLBACK, provider_id: 11, provider_name: 'Third' }
  let order = [FALLBACK, second]
  let asked = 0
  let answerLate = () => {}
  const view = renderDomain({
    otherProviders: [BACKUP],
    routes: {
      [`GET ${FALLBACKS}`]: async () => {
        asked += 1
        const before = order
        if (asked === 2) {
          await new Promise<void>((resolve) => {
            answerLate = resolve
          })
        }
        return jsonResponse(before)
      },
      [`POST ${FALLBACKS}/9/verify`]: () => jsonResponse(FALLBACK),
      [`PUT ${FALLBACKS}`]: () => {
        order = [second, FALLBACK]
        return jsonResponse(order)
      },
    },
  })
  const names = () =>
    view
      .getAllByRole('button', { name: /^Try .* earlier$/ })
      .map((button) => button.getAttribute('aria-label'))
  const row = (await view.findByText('Backup SES', { selector: 'a' })).closest(
    'li'
  ) as HTMLElement
  // Asks for the list again, which takes its time.
  fireEvent.click(within(row).getByRole('button', { name: 'Verify DNS' }))
  await waitFor(() => expect(asked).toBe(2))
  fireEvent.click(view.getByRole('button', { name: 'Try Third earlier' }))
  const wanted = ['Try Third earlier', 'Try Backup SES earlier']
  await waitFor(() => expect(names()).toEqual(wanted))
  await waitFor(() => expect(asked).toBe(3))
  answerLate()
  await new Promise((resolve) => setTimeout(resolve, 50))
  expect(names()).toEqual(wanted)
})

test('a provider that is switched off is not said to send once verified', async () => {
  const inactive = { ...FALLBACK, provider_is_active: false }
  const success = spyOn(toast, 'success').mockImplementation(() => 'id')
  const warning = spyOn(toast, 'warning').mockImplementation(() => 'id')
  try {
    const view = renderDomain({
      routes: {
        [`GET ${FALLBACKS}`]: () => jsonResponse([inactive]),
        [`POST ${FALLBACKS}/9/verify`]: () =>
          jsonResponse({ ...inactive, status: 'verified' }),
      },
    })
    const row = (await view.findByText('Provider inactive')).closest('li')
    fireEvent.click(
      within(row as HTMLElement).getByRole('button', { name: 'Verify DNS' })
    )
    await waitFor(() => expect(warning).toHaveBeenCalledTimes(1))
    expect(warning.mock.calls[0]?.[0]).toBe(
      'mail.example.com is verified at Backup SES'
    )
    expect(success).not.toHaveBeenCalled()
  } finally {
    success.mockRestore()
    warning.mockRestore()
  }
})

test('the fallbacks stay when reading them again fails', async () => {
  let reads = 0
  const view = renderDomain({
    routes: {
      [`GET ${FALLBACKS}`]: () => {
        reads += 1
        return reads === 1
          ? jsonResponse([FALLBACK])
          : jsonResponse({ title: 'Down', detail: 'Try later' }, 500)
      },
      [`POST ${FALLBACKS}/9/verify`]: () => jsonResponse(FALLBACK),
    },
  })
  const row = (await view.findByText('Not sending yet')).closest('li')
  fireEvent.click(
    within(row as HTMLElement).getByRole('button', { name: 'Verify DNS' })
  )
  await view.findByText('Couldn’t refresh fallback providers')
  view.getByText('Not sending yet')
  view.getByText('v=spf1 include:one.example include:two.example ~all')
})

test('removing a fallback keeps the form of another one', async () => {
  const scaleway = { ...BACKUP, id: 12, name: 'TEM', provider_type: 'scaleway' }
  let stored = [FALLBACK]
  const view = renderDomain({
    otherProviders: [BACKUP, scaleway],
    routes: {
      [`GET ${FALLBACKS}`]: () => jsonResponse(stored),
      [`DELETE ${FALLBACKS}/9`]: () => {
        stored = []
        return new Response(null, { status: 204 })
      },
    },
  })
  fireEvent.keyDown(
    await view.findByRole('combobox', { name: 'Provider to fall back to' }),
    { key: 'ArrowDown' }
  )
  fireEvent.click(await view.findByRole('option', { name: 'TEM' }))
  fireEvent.click(
    await view.findByLabelText('The domain is already set up at TEM')
  )
  fireEvent.change(await view.findByLabelText('Scaleway domain ID'), {
    target: { value: 'domain-1' },
  })
  const row = view.getByText('Not sending yet').closest('li') as HTMLElement
  fireEvent.click(within(row).getByRole('button', { name: 'Remove' }))
  const dialog = await view.findByRole('alertdialog')
  fireEvent.click(within(dialog).getByRole('button', { name: /^Remove/ }))
  await view.findByText('No fallback provider yet')
  expect(
    (view.getByLabelText('Scaleway domain ID') as HTMLInputElement).value
  ).toBe('domain-1')
})

test('the sent emails keep their filters when a fallback starts sending', async () => {
  let fallback = FALLBACK
  const view = renderDomain({
    domain: { ...DOMAIN, status: 'pending' },
    routes: {
      [`GET ${FALLBACKS}`]: () => jsonResponse([fallback]),
      [`POST ${FALLBACKS}/9/verify`]: () => {
        fallback = { ...FALLBACK, status: 'verified' }
        return jsonResponse(fallback)
      },
    },
  })
  const row = (await view.findByText('Not sending yet')).closest('li')
  const filter = view.getByLabelText('Filter by status')
  const follows = Node.DOCUMENT_POSITION_FOLLOWING
  expect(
    (row as HTMLElement).compareDocumentPosition(filter) & follows
  ).not.toBe(0)
  fireEvent.click(
    within(row as HTMLElement).getByRole('button', { name: 'Verify DNS' })
  )
  const ready = await view.findByText('Ready')
  // It moved up, and is still the same list.
  expect(ready.compareDocumentPosition(filter) & follows).toBe(0)
  expect(view.getByLabelText('Filter by status')).toBe(filter)
})
