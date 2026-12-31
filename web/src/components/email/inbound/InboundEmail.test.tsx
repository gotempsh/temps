// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { SignedIn } from '@/test/signed-in'
import { InboundEmail } from './InboundEmail'
import { receivableDomains } from './inbound-format'

installBrowserWindow()
afterEach(cleanup)

const SES = {
  id: 5,
  name: 'Primary relay',
  provider_type: 'ses',
  region: 'us-east-1',
  is_active: true,
  credentials: {},
  created_at: '2026-12-01T00:00:00Z',
  updated_at: '2026-12-01T00:00:00Z',
}
const VERIFIED = {
  id: 7,
  domain: 'in.example.com',
  status: 'verified',
  provider_id: 5,
  created_at: '2026-12-01T00:00:00Z',
  updated_at: '2026-12-01T00:00:00Z',
}

function receivingDomain(overrides: Record<string, unknown> = {}) {
  return {
    id: 3,
    email_domain_id: 7,
    provider_id: 5,
    domain: 'in.example.com',
    region: 'us-east-1',
    status: 'active',
    last_error: null,
    rule_problem: null,
    rule_set_name: 'temps-inbound',
    rule_name: 'temps-inbound-7',
    rule_set_owned_by_temps: true,
    bucket: 'temps-inbound-000000000000-us-east-1-7',
    topic_arn: 'arn:aws:sns:us-east-1:000000000000:temps-email-inbound-7',
    subscription_confirmed_at: null,
    retention_days: 30,
    last_received_at: null,
    mx_record: {
      name: 'in.example.com',
      record_type: 'MX',
      value: 'inbound-smtp.us-east-1.amazonaws.com',
      priority: 10,
    },
    manual_rule: null,
    created_at: '2026-12-01T00:00:00Z',
    updated_at: '2026-12-01T00:00:00Z',
    ...overrides,
  }
}

const emptyPage = { data: [], page: 1, page_size: 20, total: 0, total_pages: 0 }

function stats(overrides: Record<string, unknown> = {}) {
  return {
    since: '2026-11-17T00:00:00Z',
    days: 30,
    totals: {
      received: 0,
      suspicious: 0,
      spam: 0,
      virus: 0,
      dmarc_fail: 0,
      spf_fail: 0,
      dkim_fail: 0,
    },
    daily: [],
    senders: [],
    unrouted: null,
    ...overrides,
  }
}

const BUSY = stats({
  totals: {
    received: 120,
    suspicious: 6,
    spam: 4,
    virus: 0,
    dmarc_fail: 2,
    spf_fail: 3,
    dkim_fail: 1,
  },
  daily: [
    { day: '2026-12-15T00:00:00Z', received: 100, suspicious: 2 },
    { day: '2026-12-16T00:00:00Z', received: 20, suspicious: 4 },
  ],
  senders: [
    {
      domain: 'sender.example.net',
      received: 80,
      suspicious: 5,
      spf_fail: 3,
      dkim_fail: 1,
      dmarc_fail: 2,
    },
  ],
  unrouted: 7,
})

const SPF_ONLY = {
  id: 'm1',
  inbound_domain_id: 3,
  address_id: 4,
  project_id: 5,
  recipient: 'support@in.example.com',
  plus_tag: null,
  from_address: 'someone@sender.example.net',
  from_name: null,
  subject: 'Invoice',
  size_bytes: 120,
  spam_verdict: 'PASS',
  virus_verdict: 'PASS',
  dmarc_verdict: 'PASS',
  spf_verdict: 'FAIL',
  dkim_verdict: 'PASS',
  received_at: '2026-12-16T00:00:00Z',
}

function renderInbound(
  routes: Record<string, (request: Request) => Response>,
  role = 'admin'
) {
  const api = mockApi({
    'GET /email-providers': () => jsonResponse([SES]),
    'GET /email-domains': () => jsonResponse([VERIFIED]),
    'GET /email-domains/7/projects': () => jsonResponse([]),
    'GET /email-inbound/addresses': () => jsonResponse(emptyPage),
    'GET /email-inbound/messages': () => jsonResponse(emptyPage),
    'GET /email-inbound/stats': () => jsonResponse(stats()),
    'GET /email-inbound/domains/3/unrouted': () =>
      jsonResponse({ ...emptyPage, page_size: 10 }),
    'GET /projects': () =>
      jsonResponse({ projects: [], page: 1, per_page: 100, total: 0 }),
    ...routes,
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <SignedIn role={role}>
        <MemoryRouter>
          <InboundEmail />
        </MemoryRouter>
      </SignedIn>
    </QueryClientProvider>
  )
  return { api, view }
}

test('only verified domains on an SES provider that do not receive yet are offered', () => {
  const domains = [
    VERIFIED,
    { ...VERIFIED, id: 8, domain: 'pending.example.com', status: 'pending' },
    { ...VERIFIED, id: 9, domain: 'smtp.example.com', provider_id: 6 },
    { ...VERIFIED, id: 10, domain: 'taken.example.com' },
  ]
  const offered = receivableDomains(domains as never, new Set([5]), [
    receivingDomain({ email_domain_id: 10 }),
  ] as never)
  expect(offered.map((d) => d.domain)).toEqual(['in.example.com'])
})

test('unconfigured: says what receiving does and offers the verified domain', async () => {
  const { view } = renderInbound({
    'GET /email-inbound/domains': () => jsonResponse({ data: [] }),
  })
  await waitFor(() => expect(view.getByText('Receive email')).toBeTruthy())
  expect(
    view.getByText(/support@in\.example\.com is stored for a project/)
  ).toBeTruthy()
  expect(view.getByRole('button', { name: 'Receive mail' })).toBeTruthy()
})

test('someone who is not an administrator sees who can set receiving up', async () => {
  const { view } = renderInbound(
    { 'GET /email-inbound/domains': () => jsonResponse({ data: [] }) },
    'user'
  )
  await waitFor(() => expect(view.getByText('in.example.com')).toBeTruthy())
  expect(
    view.getByText('An instance administrator can set this up')
  ).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Receive mail' })).toBeNull()
})

test('only an administrator is offered what changes receiving', async () => {
  const OTHER = { ...VERIFIED, id: 8, domain: 'more.example.com' }
  const routes = {
    'GET /email-domains': () => jsonResponse([VERIFIED, OTHER]),
    'GET /email-inbound/domains': () =>
      jsonResponse({ data: [receivingDomain()] }),
    'GET /email-inbound/domains/3/health': () =>
      jsonResponse({ overall: 'ok', sections: [] }),
  }
  for (const [role, allowed] of [
    ['admin', true],
    ['platform_admin', true],
    ['user', false],
  ] as const) {
    const { view } = renderInbound(routes, role)
    const days = await view.findByLabelText('Keep mail for (days)')
    expect((days as HTMLInputElement).disabled).toBe(!allowed)
    expect(view.queryByRole('button', { name: 'Save' }) !== null).toBe(allowed)
    await waitFor(() =>
      expect(
        view.queryByTitle('Receive mail on another verified domain') !== null
      ).toBe(allowed)
    )

    fireEvent.pointerDown(
      view.getByLabelText('More actions for in.example.com'),
      { button: 0, ctrlKey: false }
    )
    await view.findByText('Stop receiving')
    expect(view.queryByText('Run setup again') !== null).toBe(allowed)
    fireEvent.keyDown(view.getByText('Stop receiving'), { key: 'Escape' })

    fireEvent.click(view.getByText('Health'))
    const test = await view.findByText('Send test')
    expect((test.closest('button') as HTMLButtonElement).disabled).toBe(
      !allowed
    )
    cleanup()
  }
})

const SHOP = { id: 5, name: 'Shop', slug: 'shop' }
const BLOG = { id: 6, name: 'Blog', slug: 'blog' }

/** Two receiving domains with stray mail; only `more.example.com` is linked. */
const TWO_DOMAINS = {
  'GET /email-inbound/domains': () =>
    jsonResponse({
      data: [
        receivingDomain(),
        receivingDomain({
          id: 4,
          email_domain_id: 8,
          domain: 'more.example.com',
        }),
      ],
    }),
  'GET /email-domains/8/projects': () => jsonResponse([SHOP]),
  'GET /projects': () =>
    jsonResponse({ projects: [SHOP, BLOG], page: 1, per_page: 100, total: 2 }),
  'GET /email-inbound/domains/3/unrouted': () => jsonResponse(strayMail(3)),
  'GET /email-inbound/domains/4/unrouted': () => jsonResponse(strayMail(4)),
}

function strayMail(domain: number) {
  return {
    data: [
      {
        id: domain,
        recipient: `sales@d${domain}.example.com`,
        from_address: 'someone@sender.example.net',
        subject: null,
        received_at: '2026-12-16T00:00:00Z',
      },
    ],
    page: 1,
    page_size: 10,
    total: 1,
    total_pages: 1,
  }
}

test('someone who is not an administrator is told a domain must be linked first', async () => {
  const { view } = renderInbound(
    {
      ...TWO_DOMAINS,
      'GET /email-domains/8/projects': () => jsonResponse([]),
    },
    'user'
  )
  await view.findByText(/ask an administrator to link a receiving domain/)
  const add = view.getByRole('button', { name: 'Add address' })
  expect((add as HTMLButtonElement).disabled).toBe(true)
  await view.findByText('sales@d3.example.com')
  expect(view.queryByRole('button', { name: 'Create address' })).toBeNull()
})

test('only linked domains and their services are offered for an address', async () => {
  let created: unknown
  const { view } = renderInbound(
    {
      ...TWO_DOMAINS,
      'POST /email-inbound/domains/4/addresses': () => {
        created = true
        return jsonResponse(
          { id: 1, local_part: 'support', project_id: 5 },
          201
        )
      },
    },
    'user'
  )
  await view.findByText('sales@d3.example.com')
  // Stray mail offers an address on the linked domain only.
  const create = await view.findAllByRole('button', { name: 'Create address' })
  expect(create.map((button) => button.title)).toEqual([
    'Create sales@d4.example.com so its mail is kept',
  ])

  fireEvent.click(view.getByRole('button', { name: 'Add address' }))
  const dialog = await view.findByRole('dialog')
  expect(dialog.textContent).toContain('more.example.com')
  expect(dialog.textContent).not.toContain('in.example.com')

  fireEvent.click(view.getByLabelText('Project that owns this mail'))
  fireEvent.click(await view.findByRole('option', { name: /Shop/ }))
  fireEvent.click(view.getByLabelText('Project that owns this mail'))
  await view.findByRole('option', { name: /Shop/ })
  expect(view.queryByRole('option', { name: /Blog/ })).toBeNull()

  fireEvent.change(view.getByPlaceholderText('support'), {
    target: { value: 'support' },
  })
  fireEvent.submit(dialog.querySelector('form')!)
  await waitFor(() => expect(created).toBe(true))
})

test('an administrator is offered every receiving domain and service', async () => {
  const { api, view } = renderInbound(TWO_DOMAINS)
  await waitFor(() =>
    expect(
      view.getAllByRole('button', { name: 'Create address' })
    ).toHaveLength(2)
  )
  fireEvent.click(view.getByRole('button', { name: 'Add address' }))
  fireEvent.click(await view.findByLabelText('Project that owns this mail'))
  await view.findByRole('option', { name: /Shop/ })
  expect(view.getByRole('option', { name: /Blog/ })).toBeTruthy()
  expect(api.called('GET', '/email-domains/8/projects')).toBe(false)
})

test('without an SES provider the onboarding names what is missing and links to fix it', async () => {
  const { view } = renderInbound({
    'GET /email-providers': () => jsonResponse([]),
    'GET /email-domains': () => jsonResponse([]),
    'GET /email-inbound/domains': () => jsonResponse({ data: [] }),
  })
  await waitFor(() =>
    expect(view.getByText('No AWS SES provider is configured')).toBeTruthy()
  )
  const link = view.getByRole('link', { name: /Add provider/ })
  expect(link.getAttribute('href')).toBe('/email/providers/new')
})

test('setup previews the AWS changes before making any', async () => {
  let applied = false
  const { view, api } = renderInbound({
    'GET /email-inbound/domains': () => jsonResponse({ data: [] }),
    'POST /email-inbound/setup/plan': () =>
      jsonResponse({
        email_domain_id: 7,
        domain: 'in.example.com',
        provider_id: 5,
        region: 'us-east-1',
        webhook_url: 'https://temps.example.com/api/t/webhook/ses-inbound',
        bucket: 'temps-inbound-000000000000-us-east-1-7',
        topic_name: 'temps-email-inbound-7',
        rule_name: 'temps-inbound-7',
        rule_set: {
          kind: 'create_and_activate',
          name: 'temps-inbound',
          existing_rules: [],
          rule_present: false,
        },
        changes: [
          {
            resource: 'S3 bucket',
            name: 'temps-inbound-000000000000-us-east-1-7',
            action: 'Create it',
          },
        ],
        mx_record: {
          name: 'in.example.com',
          record_type: 'MX',
          value: 'inbound-smtp.us-east-1.amazonaws.com',
          priority: 10,
        },
        current_mx: [],
        blockers: [],
        warnings: [],
        iam_policy: '{}',
        existing: null,
      }),
    'POST /email-inbound/domains': () => {
      applied = true
      return jsonResponse(receivingDomain())
    },
  })
  await waitFor(() => view.getByRole('button', { name: 'Receive mail' }))
  fireEvent.click(view.getByRole('button', { name: 'Receive mail' }))
  await waitFor(() => expect(view.getByText('S3 bucket')).toBeTruthy())
  expect(applied).toBe(false)
  expect(api.called('POST', '/email-inbound/domains')).toBe(false)

  fireEvent.click(view.getByRole('button', { name: 'Set up receiving' }))
  await waitFor(() => expect(applied).toBe(true))
})

test('a domain waiting for the user’s rule shows the command and checks again', async () => {
  let rechecked = false
  const { view } = renderInbound({
    'GET /email-inbound/domains': () =>
      jsonResponse({
        data: [
          receivingDomain({
            status: 'awaiting_rule',
            rule_set_name: 'my-rules',
            rule_set_owned_by_temps: false,
            manual_rule: {
              rule_set_name: 'my-rules',
              rule_name: 'temps-inbound-7',
              recipient: 'in.example.com',
              bucket: 'temps-inbound-000000000000-us-east-1-7',
              object_key_prefix: 'mail/',
              topic_arn:
                'arn:aws:sns:us-east-1:000000000000:temps-email-inbound-7',
              cli_command:
                'aws ses create-receipt-rule --rule-set-name my-rules',
            },
          }),
        ],
      }),
    'POST /email-inbound/domains/3/recheck': () => {
      rechecked = true
      return jsonResponse(receivingDomain())
    },
  })
  await waitFor(() =>
    expect(view.getByText(/Add one rule to your rule set/)).toBeTruthy()
  )
  expect(view.getByText('Rule needed')).toBeTruthy()
  expect(view.getByText(/aws ses create-receipt-rule/)).toBeTruthy()
  fireEvent.click(view.getByRole('button', { name: 'Check again' }))
  await waitFor(() => expect(rechecked).toBe(true))
})

test('a domain whose rule is blocked shows which rule and no create command', async () => {
  const { view } = renderInbound({
    'GET /email-inbound/domains': () =>
      jsonResponse({
        data: [
          receivingDomain({
            status: 'rule_blocked',
            rule_set_name: 'my-rules',
            rule_set_owned_by_temps: false,
            last_error: null,
            rule_problem:
              "Rule 'quarantine' in rule set 'my-rules' stops rule evaluation for in.example.com before rule 'temps-inbound-7' stores the mail",
            manual_rule: null,
          }),
        ],
      }),
  })
  await waitFor(() => expect(view.getByText('Rule blocked')).toBeTruthy())
  expect(
    view.getByText('Another rule stops this mail before it reaches Temps')
  ).toBeTruthy()
  expect(view.getByText(/'quarantine'/)).toBeTruthy()
  expect(view.queryByText(/aws ses create-receipt-rule/)).toBeNull()
})

test('an active domain names the addresses an earlier rule stops', async () => {
  const { view } = renderInbound({
    'GET /email-inbound/domains': () =>
      jsonResponse({
        data: [
          receivingDomain({
            status: 'active',
            rule_problem:
              "Mail to legal@in.example.com (rule 'legal-hold') stops at that rule in rule set 'my-rules' before Temps' rule",
          }),
        ],
      }),
  })
  await waitFor(() =>
    expect(view.getByText('Some addresses do not receive mail')).toBeTruthy()
  )
  expect(view.getByText(/legal@in\.example\.com/)).toBeTruthy()
  expect(view.queryByText('Last setup step failed')).toBeNull()
})

/** Query strings the console sent to `path`, in order. */
function queries(requests: URL[], path: string): URLSearchParams[] {
  return requests
    .filter((url) => url.pathname === `/api${path}`)
    .map((url) => url.searchParams)
}

function lastQuery(requests: URL[], path: string): URLSearchParams | undefined {
  const all = queries(requests, path)
  return all[all.length - 1]
}

function renderWithMail(
  overrides: Record<string, (request: Request) => Response> = {}
) {
  const requests: URL[] = []
  const record =
    (body: unknown, status = 200) =>
    (request: Request) => {
      requests.push(new URL(request.url))
      return jsonResponse(body, status)
    }
  const rendered = renderInbound({
    'GET /email-inbound/domains': () =>
      jsonResponse({ data: [receivingDomain()] }),
    'GET /email-inbound/stats': record(BUSY),
    'GET /email-inbound/messages': record({
      ...emptyPage,
      data: [SPF_ONLY],
      total: 1,
      total_pages: 1,
    }),
    ...overrides,
  })
  return { ...rendered, requests, record }
}

test('the summary shows totals, failed checks, unrouted mail and senders', async () => {
  const { view } = renderWithMail()
  await waitFor(() => expect(view.getByText('Top sender domains')).toBeTruthy())
  expect(view.getByText('120')).toBeTruthy()
  expect(view.getByText('5%')).toBeTruthy()
  expect(
    view.getByText(
      'Last 30 days · 3 failed SPF · 1 failed DKIM · 7 to addresses nobody created (last 7 days)'
    )
  ).toBeTruthy()
  // A row that failed only SPF says why, without being called suspicious.
  expect(view.getByText('Failed SPF')).toBeTruthy()
})

test('tiles, the verdict menu and sender domains filter the list', async () => {
  const { view, requests } = renderWithMail()
  await waitFor(() => expect(view.getByText('Top sender domains')).toBeTruthy())
  const suspicious = view.getByRole('button', { name: /Suspicious/ })
  fireEvent.click(suspicious)
  await waitFor(() =>
    expect(lastQuery(requests, '/email-inbound/messages')?.get('verdict')).toBe(
      'suspicious'
    )
  )
  expect(suspicious.getAttribute('aria-pressed')).toBe('true')
  expect(lastQuery(requests, '/email-inbound/messages')?.get('page')).toBe('1')

  // A second click clears it; the stats never take the verdict.
  fireEvent.click(view.getByRole('button', { name: /Suspicious/ }))
  await waitFor(() =>
    expect(lastQuery(requests, '/email-inbound/messages')?.has('verdict')).toBe(
      false
    )
  )
  expect(
    queries(requests, '/email-inbound/stats').every((q) => !q.has('verdict'))
  ).toBe(true)
  // A zero count is not a button.
  expect(view.queryByRole('button', { name: /Virus/ })).toBeNull()

  fireEvent.click(view.getByRole('button', { name: 'sender.example.net' }))
  await waitFor(() =>
    expect(lastQuery(requests, '/email-inbound/messages')?.get('from')).toBe(
      '@sender.example.net'
    )
  )
})

test('before any mail arrives the summary stays out of the way', async () => {
  const { view } = renderInbound({
    'GET /email-inbound/domains': () =>
      jsonResponse({ data: [receivingDomain()] }),
  })
  await waitFor(() =>
    expect(view.getByText('No mail received yet')).toBeTruthy()
  )
  expect(view.queryByText('Top sender domains')).toBeNull()
  expect(view.queryByText(/Last 30 days/)).toBeNull()
})

test('mail only to unknown addresses points at the unrouted log', async () => {
  const { view } = renderInbound({
    'GET /email-inbound/domains': () =>
      jsonResponse({ data: [receivingDomain()] }),
    'GET /email-inbound/stats': () => jsonResponse(stats({ unrouted: 7 })),
  })
  await waitFor(() =>
    expect(
      view.getByText(/7 messages went to addresses nobody created/)
    ).toBeTruthy()
  )
})

test('a stats failure leaves the list working and can be retried', async () => {
  let fail = true
  const { view } = renderWithMail({
    'GET /email-inbound/stats': () =>
      fail
        ? jsonResponse({ title: 'Database Error', detail: 'boom' }, 500)
        : jsonResponse(BUSY),
  })
  await waitFor(() =>
    expect(view.getByText("Couldn't load received-mail stats")).toBeTruthy()
  )
  expect(view.getByText('Invoice')).toBeTruthy()
  fail = false
  fireEvent.click(view.getByRole('button', { name: 'Retry' }))
  await waitFor(() => expect(view.getByText('Top sender domains')).toBeTruthy())
})
