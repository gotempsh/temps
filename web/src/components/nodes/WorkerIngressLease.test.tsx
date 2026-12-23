// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { PublicIngressSettings } from '@/api/client/types.gen'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { WorkerIngressLease } from './WorkerIngressLease'

afterEach(cleanup)

const WEEK = 604_800

function settings(
  overrides: Partial<PublicIngressSettings> = {}
): PublicIngressSettings {
  return {
    node_id: 7,
    agent_reports: true,
    behind_nat: false,
    enabled: true,
    http_port: 80,
    https_port: 443,
    interfaces: [],
    private_on_tailscale: false,
    revision: '9f2c4a1b0d3e5f67',
    lease_secs: null,
    effective_lease_secs: WEEK,
    default_lease_secs: WEEK,
    ...overrides,
  }
}

function show(value: PublicIngressSettings) {
  const client = new QueryClient({
    defaultOptions: { mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <WorkerIngressLease nodeId={value.node_id} settings={value} />
    </QueryClientProvider>
  )
  return { view, client }
}

type View = ReturnType<typeof render>

function nameOf(radio: HTMLElement): string {
  const label = radio.getAttribute('aria-labelledby')
  return (label && document.getElementById(label)?.textContent) || ''
}

function offered(view: View): string[] {
  return view.getAllByRole('radio').map(nameOf)
}

function chosen(view: View): string[] {
  return view
    .getAllByRole('radio')
    .filter((radio) => radio.getAttribute('aria-checked') === 'true')
    .map(nameOf)
}

function pick(view: View, name: string) {
  const radio = view.getAllByRole('radio').find((r) => nameOf(r) === name)
  if (!radio) throw new Error(`no lease named ${name}`)
  fireEvent.click(radio)
}

function saveButton(view: View): HTMLButtonElement {
  return view.getByRole('button', { name: 'Save' }) as HTMLButtonElement
}

/** Records what is saved and answers with the settings that result. */
function leaseApi() {
  const sent: unknown[] = []
  mockApi({
    'PUT /internal/nodes/7/public-ingress/lease': async (request) => {
      const body = (await request.json()) as { lease_secs: number | null }
      sent.push(body)
      return jsonResponse(
        settings({
          lease_secs: body.lease_secs,
          effective_lease_secs: body.lease_secs ?? WEEK,
        })
      )
    },
  })
  return sent
}

test('offers the four leases with the default chosen, and says what a longer one costs', () => {
  const { view, client } = show(settings())
  expect(offered(view)).toEqual([
    '5 minutes',
    '1 day',
    '7 days (default)',
    '30 days',
  ])
  expect(chosen(view)).toEqual(['7 days (default)'])
  expect(
    view.getByText(
      /A worker removed while unreachable keeps serving until its lease ends, or until it reconnects and is refused\./
    )
  ).toBeTruthy()
  // Nothing to save until the choice changes.
  expect(saveButton(view).disabled).toBe(true)
  client.clear()
})

test('saving a lease sends its seconds', async () => {
  const sent = leaseApi()
  const { view, client } = show(settings())

  pick(view, '5 minutes')
  expect(chosen(view)).toEqual(['5 minutes'])
  expect(sent).toEqual([])
  expect(saveButton(view).disabled).toBe(false)
  fireEvent.click(saveButton(view))

  await waitFor(() => expect(sent).toEqual([{ lease_secs: 300 }]))
  client.clear()
})

test('going back to the default is saved as no lease of its own', async () => {
  const sent = leaseApi()
  const { view, client } = show(
    settings({ lease_secs: 300, effective_lease_secs: 300 })
  )
  expect(chosen(view)).toEqual(['5 minutes'])
  expect(saveButton(view).disabled).toBe(true)

  pick(view, '7 days (default)')
  fireEvent.click(saveButton(view))

  await waitFor(() => expect(sent).toEqual([{ lease_secs: null }]))
  client.clear()
})

test('a lease set through the API that is no preset is offered as it is', () => {
  const { view, client } = show(
    settings({ lease_secs: 7_200, effective_lease_secs: 7_200 })
  )
  expect(offered(view)).toEqual([
    '5 minutes',
    '1 day',
    '7 days (default)',
    '30 days',
    '2 hours',
  ])
  expect(chosen(view)).toEqual(['2 hours'])
  expect(
    view.getByText('Set through the API. Pick a preset to replace it.')
  ).toBeTruthy()
  client.clear()
})
