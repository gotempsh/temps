// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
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

function renderInbound(routes: Record<string, (request: Request) => Response>) {
  const api = mockApi({
    'GET /email-providers': () => jsonResponse([SES]),
    'GET /email-domains': () => jsonResponse([VERIFIED]),
    'GET /email-inbound/addresses': () => jsonResponse(emptyPage),
    'GET /email-inbound/messages': () => jsonResponse(emptyPage),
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
      <MemoryRouter>
        <InboundEmail />
      </MemoryRouter>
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
