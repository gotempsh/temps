// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { IntegrationResponse, ProjectResponse } from '@/api/client'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ProjectRevenue } from '../ProjectRevenue'

installBrowserWindow()
afterEach(cleanup)

const INTEGRATIONS = '/projects/17/revenue/integrations'
const EVENTS = [
  'charge.succeeded',
  'charge.refunded',
  'customer.created',
  'customer.subscription.created',
  'customer.subscription.updated',
  'customer.subscription.deleted',
  'invoice.paid',
]
const SECRET = 'whsec_console_test'

function integration(
  overrides: Partial<IntegrationResponse> = {}
): IntegrationResponse {
  return {
    id: 5,
    project_id: 17,
    provider: 'stripe',
    status: 'awaiting_secret',
    has_secret: false,
    created_at: '2026-01-01T00:00:00Z',
    last_event_at: null,
    webhook_path_token: 'tok',
    webhook_path: '/webhooks/revenue/stripe/tok',
    config: null,
    ...overrides,
  }
}

/** The server's integrations, and the bodies of the writes it received. */
let stored: IntegrationResponse[]
let created: unknown[]
let secrets: unknown[]

beforeEach(() => {
  stored = []
  created = []
  secrets = []
})

function problem(status: number, title: string, detail: string): Response {
  return jsonResponse({ title, detail }, status)
}

type Routes = Parameters<typeof mockApi>[0]

function renderRevenue(overrides: Routes = {}) {
  mockApi({
    'GET /settings/public-ingress': () =>
      jsonResponse({
        effective_url: 'https://temps.example.com',
        configured: true,
        source: 'external_url',
      }),
    'GET /revenue/providers': () =>
      jsonResponse([
        {
          name: 'stripe',
          display_name: 'Stripe',
          recommended_events: EVENTS,
        },
      ]),
    [`GET ${INTEGRATIONS}`]: () => jsonResponse(stored),
    [`POST ${INTEGRATIONS}`]: async (request) => {
      created.push(await request.json())
      stored = [integration()]
      return jsonResponse(stored[0], 201)
    },
    [`POST ${INTEGRATIONS}/5/update-secret`]: async (request) => {
      secrets.push(await request.json())
      stored = [integration({ status: 'pending', has_secret: true })]
      return jsonResponse(stored[0])
    },
    'GET /projects/17/revenue/events': () => jsonResponse([]),
    'GET /projects/17/revenue/metrics/mrr': () => jsonResponse([]),
    'GET /projects/17/revenue/metrics/customers': () => jsonResponse([]),
    ...overrides,
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <BreadcrumbProvider>
          <ProjectRevenue
            project={{ id: 17, slug: 'demo' } as ProjectResponse}
          />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

async function dialog() {
  return within(await screen.findByRole('dialog'))
}

/** From the empty state to the step that shows the URL. */
async function getWebhookUrl() {
  fireEvent.click(
    await screen.findByRole('button', { name: 'Connect provider' })
  )
  const ui = await dialog()
  const action = ui.getByRole('button', { name: 'Get webhook URL' })
  await waitFor(() =>
    expect((action as HTMLButtonElement).disabled).toBe(false)
  )
  fireEvent.click(action)
  return ui
}

const WEBHOOK_URL = 'https://temps.example.com/api/webhooks/revenue/stripe/tok'

test('the URL and every recommended event are shown before a secret is needed', async () => {
  renderRevenue()
  const ui = await getWebhookUrl()

  expect(await ui.findByText(WEBHOOK_URL)).toBeTruthy()
  expect(ui.getByRole('button', { name: 'Copy webhook URL' })).toBeTruthy()
  const list = within(ui.getByRole('list', { name: 'Recommended events' }))
  expect(list.getAllByRole('listitem').map((li) => li.textContent)).toEqual(
    EVENTS
  )
  expect(ui.getByRole('button', { name: 'Copy all events' })).toBeTruthy()
  // Temps parses the object inside the event, which thin payloads leave out.
  expect(ui.getByText('Snapshot')).toBeTruthy()

  expect(created).toEqual([{ provider: 'stripe' }])
  expect(secrets).toEqual([])
})

test('the secret is saved in the same dialog, without its pasted whitespace', async () => {
  renderRevenue()
  const ui = await getWebhookUrl()

  const input = await ui.findByLabelText('Signing secret')
  fireEvent.change(input, { target: { value: `  ${SECRET}\n` } })
  fireEvent.click(ui.getByRole('button', { name: 'Save secret' }))

  expect(await ui.findByText('Stripe connected')).toBeTruthy()
  expect(secrets).toEqual([{ signing_secret: SECRET }])
  fireEvent.click(ui.getByRole('button', { name: 'Done' }))
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  expect(screen.queryByText('Waiting for signing secret')).toBeNull()
  expect(screen.queryByText(SECRET)).toBeNull()
})

test('an empty or blank secret is explained and never sent', async () => {
  renderRevenue()
  const ui = await getWebhookUrl()

  const input = await ui.findByLabelText('Signing secret')
  fireEvent.change(input, { target: { value: '   ' } })
  fireEvent.click(ui.getByRole('button', { name: 'Save secret' }))

  expect(await ui.findByText('Paste the signing secret')).toBeTruthy()
  expect(secrets).toEqual([])
})

test('a URL the provider cannot reach says so and links to the fix', async () => {
  renderRevenue({
    'GET /settings/public-ingress': () =>
      jsonResponse({
        effective_url: 'http://localho.st',
        configured: false,
        source: 'external_url_fallback',
        reason: 'Third parties cannot reach http://localho.st.',
        setup_path: '/settings#public-ingress',
      }),
  })
  const ui = await getWebhookUrl()
  expect(await ui.findByText(/cannot reach http:\/\/localho\.st/)).toBeTruthy()
  expect(
    ui.getByRole('link', { name: 'Set a public URL' }).getAttribute('href')
  ).toBe('/settings#public-ingress')
})

test('closing half-way keeps the integration, and Finish setup continues it', async () => {
  renderRevenue()
  const ui = await getWebhookUrl()
  fireEvent.click(await ui.findByRole('button', { name: 'Finish later' }))
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())

  expect(await screen.findByText('Waiting for signing secret')).toBeTruthy()
  // A test webhook would be refused, so it is not suggested yet.
  expect(
    await screen.findByText(/recorded once the signing secret is saved/)
  ).toBeTruthy()
  expect(screen.queryByText(/Send a test webhook/)).toBeNull()
  const heading = screen.getByText('Payment providers')
  fireEvent.click(screen.getByRole('button', { name: 'Finish setup' }))
  const resumed = await dialog()
  expect(await resumed.findByText(WEBHOOK_URL)).toBeTruthy()
  expect(
    within(
      await resumed.findByRole('list', { name: 'Recommended events' })
    ).getAllByRole('listitem')
  ).toHaveLength(EVENTS.length)

  fireEvent.change(resumed.getByLabelText('Signing secret'), {
    target: { value: SECRET },
  })
  fireEvent.click(resumed.getByRole('button', { name: 'Save secret' }))
  expect(await resumed.findByText('Stripe connected')).toBeTruthy()
  // The section moves below the metrics without being remounted, so what is
  // being edited in it survives.
  await waitFor(() =>
    expect(screen.queryByText('Waiting for signing secret')).toBeNull()
  )
  expect(screen.getByText('Payment providers')).toBe(heading)
  // Resuming never creates a second integration.
  expect(created).toHaveLength(1)
  expect(secrets).toEqual([{ signing_secret: SECRET }])
})

test('a waiting integration offers Finish setup instead of replacing a secret', async () => {
  stored = [integration()]
  renderRevenue()
  expect(
    await screen.findByRole('button', { name: 'Finish setup' })
  ).toBeTruthy()
  fireEvent.keyDown(screen.getByRole('button', { name: 'Open menu' }), {
    key: 'Enter',
  })
  expect(await screen.findByText('Rotate webhook URL')).toBeTruthy()
  expect(screen.queryByText('Update signing secret')).toBeNull()
})

test('a connected integration offers Update signing secret, not Finish setup', async () => {
  stored = [integration({ status: 'active', has_secret: true })]
  renderRevenue()
  fireEvent.keyDown(await screen.findByRole('button', { name: 'Open menu' }), {
    key: 'Enter',
  })
  expect(await screen.findByText('Update signing secret')).toBeTruthy()
  expect(screen.queryByRole('button', { name: 'Finish setup' })).toBeNull()
})

test('a refused create is explained and leaves the dialog usable', async () => {
  renderRevenue({
    [`POST ${INTEGRATIONS}`]: () =>
      problem(
        409,
        'Integration Already Exists',
        'Project 17 already has an active integration'
      ),
  })
  const ui = await getWebhookUrl()
  expect((await ui.findByRole('alert')).textContent).toContain(
    'already has an active integration'
  )
  expect(ui.getByRole('button', { name: 'Get webhook URL' })).toBeTruthy()
})

test('a failed save keeps the pasted secret for a retry', async () => {
  renderRevenue({
    [`POST ${INTEGRATIONS}/5/update-secret`]: () =>
      problem(500, 'Internal Server Error', 'An internal error occurred'),
  })
  const ui = await getWebhookUrl()
  const input = (await ui.findByLabelText('Signing secret')) as HTMLInputElement
  fireEvent.change(input, { target: { value: SECRET } })
  fireEvent.click(ui.getByRole('button', { name: 'Save secret' }))

  expect((await ui.findByRole('alert')).textContent).toContain(
    'An internal error occurred'
  )
  expect(input.value).toBe(SECRET)
})

test('saving the secret of an integration deleted elsewhere says what to do', async () => {
  renderRevenue({
    [`POST ${INTEGRATIONS}/5/update-secret`]: () => {
      stored = []
      return problem(404, 'Integration Not Found', 'not found')
    },
  })
  const ui = await getWebhookUrl()
  fireEvent.change(await ui.findByLabelText('Signing secret'), {
    target: { value: SECRET },
  })
  fireEvent.click(ui.getByRole('button', { name: 'Save secret' }))
  expect((await ui.findByRole('alert')).textContent).toContain(
    'This integration was deleted'
  )
})

test('a URL rotated while waiting is the one shown when resuming', async () => {
  stored = [
    integration({
      webhook_path_token: 'rotated',
      webhook_path: '/webhooks/revenue/stripe/rotated',
    }),
  ]
  renderRevenue()
  fireEvent.click(await screen.findByRole('button', { name: 'Finish setup' }))
  expect(
    await (
      await dialog()
    ).findByText(
      'https://temps.example.com/api/webhooks/revenue/stripe/rotated'
    )
  ).toBeTruthy()
})

test('when the events cannot be read the URL and the secret still work', async () => {
  stored = [integration()]
  renderRevenue({
    'GET /revenue/providers': () => problem(500, 'Error', 'boom'),
  })
  fireEvent.click(await screen.findByRole('button', { name: 'Finish setup' }))
  const ui = await dialog()
  expect(await ui.findByText('Recommended events unavailable')).toBeTruthy()
  expect(await ui.findByText(WEBHOOK_URL)).toBeTruthy()
  fireEvent.change(ui.getByLabelText('Signing secret'), {
    target: { value: SECRET },
  })
  fireEvent.click(ui.getByRole('button', { name: 'Save secret' }))
  await waitFor(() => expect(secrets).toEqual([{ signing_secret: SECRET }]))
})

test('a provider without a specific guide gets the same three pieces', async () => {
  stored = [
    integration({
      provider: 'other',
      webhook_path: '/webhooks/revenue/other/tok',
    }),
  ]
  renderRevenue({
    'GET /revenue/providers': () =>
      jsonResponse([
        {
          name: 'other',
          display_name: 'Other Pay',
          recommended_events: ['payment.done'],
        },
      ]),
  })
  fireEvent.click(await screen.findByRole('button', { name: 'Finish setup' }))
  const ui = await dialog()
  expect(await ui.findByText('Connect Other Pay')).toBeTruthy()
  expect(ui.getByText('payment.done')).toBeTruthy()
  expect(ui.queryByText(/Stripe/)).toBeNull()
})

test('nothing in the dialog forces a narrow screen to scroll sideways', async () => {
  renderRevenue()
  const ui = await getWebhookUrl()
  await ui.findByText(WEBHOOK_URL)
  const content = screen.getByRole('dialog')
  expect(content.className).toContain('grid-cols-[minmax(0,1fr)]')
  expect(content.className).toContain('overflow-y-auto')
  for (const event of EVENTS) {
    expect(ui.getByText(event).className).toContain('[overflow-wrap:anywhere]')
  }
})
