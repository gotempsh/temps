// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type { EgressProposal, ProposedDestination } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EgressProposalCard } from './EgressProposalCard'

installBrowserWindow()
afterEach(cleanup)

function destination(
  over: Partial<ProposedDestination> = {}
): ProposedDestination {
  return {
    host: 'api.example.com',
    address: '203.0.113.7',
    port: 443,
    connections: 3,
    first_seen: '2026-01-01T00:00:00Z',
    last_seen: '2026-01-02T00:00:00Z',
    already_allowed: false,
    host_addresses: 1,
    ...over,
  }
}

function proposal(over: Partial<EgressProposal> = {}): EgressProposal {
  return {
    subject_kind: 'deployment',
    subject_id: 5,
    project_id: 7,
    recording: true,
    recording_since: '2026-01-01T00:00:00Z',
    window_start: '2026-01-01T00:00:00Z',
    egress_profile: 'open',
    destinations: [],
    truncated: false,
    warnings: [],
    ...over,
  }
}

function show() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <EgressProposalCard environmentId={5} />
    </QueryClientProvider>
  )
}

const PATH = '/network-policy/subjects/deployment/5/egress-proposal'

test('nothing is picked until the operator picks it, and only that is sent', async () => {
  const sent: unknown[] = []
  const api = mockApi({
    [`POST ${PATH}`]: async (request) => {
      sent.push(await request.json())
      return jsonResponse({ created: [], already_allowed: 0 })
    },
    [`GET ${PATH}`]: () =>
      jsonResponse(
        proposal({
          destinations: [
            destination(),
            destination({ host: null, address: '203.0.113.8' }),
            destination({
              host: 'db.example.com',
              address: '203.0.113.9',
              already_allowed: true,
            }),
          ],
        })
      ),
  })
  try {
    const view = show()
    const first = await view.findByLabelText(
      'Allow api.example.com:443 at 203.0.113.7'
    )
    const allow = view.getByRole('button', { name: 'Allow selected' })
    expect((allow as HTMLButtonElement).disabled).toBe(true)
    expect(view.getByText('Address only')).toBeTruthy()
    expect(
      (
        view.getByLabelText(
          'Allow db.example.com:443 at 203.0.113.9'
        ) as HTMLButtonElement
      ).disabled
    ).toBe(true)

    fireEvent.click(first)
    fireEvent.click(view.getByRole('button', { name: 'Allow 1' }))
    await waitFor(() => expect(sent).toHaveLength(1))
    expect(sent[0]).toEqual({
      destinations: [
        { address: '203.0.113.7', port: 443, host: 'api.example.com' },
      ],
    })
  } finally {
    api.restore()
  }
})

test('a failed refresh keeps the list and what was picked meanwhile', async () => {
  let release = () => {}
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  let reads = 0
  const api = mockApi({
    [`POST ${PATH}`]: async () => {
      await held
      return jsonResponse({ created: [], already_allowed: 0 })
    },
    [`GET ${PATH}`]: () => {
      reads += 1
      return reads > 1
        ? jsonResponse({ title: 'Database Error' }, 500)
        : jsonResponse(
            proposal({
              destinations: [
                destination(),
                destination({ host: null, address: '203.0.113.8' }),
              ],
            })
          )
    },
  })
  try {
    const view = show()
    fireEvent.click(
      await view.findByLabelText('Allow api.example.com:443 at 203.0.113.7')
    )
    fireEvent.click(view.getByRole('button', { name: 'Allow 1' }))
    fireEvent.click(view.getByLabelText('Allow 203.0.113.8:443 at 203.0.113.8'))
    release()
    expect(await view.findByRole('button', { name: /retry/i })).toBeTruthy()
    const checked = (name: string) =>
      view.getByLabelText(name).getAttribute('aria-checked')
    expect(checked('Allow api.example.com:443 at 203.0.113.7')).toBe('false')
    expect(checked('Allow 203.0.113.8:443 at 203.0.113.8')).toBe('true')
  } finally {
    api.restore()
  }
})

test('says what the list may be missing, and how to start one', async () => {
  const api = mockApi({
    [`GET ${PATH}`]: () =>
      jsonResponse(
        proposal({
          recording: false,
          warnings: [{ code: 'recording_off', message: 'Recording is off.' }],
        })
      ),
  })
  try {
    const view = show()
    expect(await view.findByText('Recording is off.')).toBeTruthy()
    expect(view.getByText(/Turn on outbound recording/)).toBeTruthy()
  } finally {
    api.restore()
  }
})
