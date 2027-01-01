// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ShieldPlatformSettings } from './ShieldPlatformSettings'

installBrowserWindow()
afterEach(cleanup)

const AUTO_BAN = {
  enabled: false,
  probe_threshold: 5,
  first_ban_minutes: 60,
  backoff_multiplier: 24,
  max_ban_minutes: 10080,
  forget_after_days: 30,
}

const SETTINGS = { share_observations: true, auto_ban: AUTO_BAN }

const PREVIEW = {
  days: 7,
  probe_threshold: 5,
  addresses: 12,
  truncated: false,
  enforcing_environments: 2,
  total_environments: 6,
}

/** The API, holding what is saved, and the bodies it was sent. */
function mockSettings({
  settings = SETTINGS,
  preview = () => jsonResponse(PREVIEW),
}: {
  settings?: typeof SETTINGS
  preview?: (request: Request) => Response
} = {}) {
  let saved = settings
  const bodies: unknown[] = []
  const api = mockApi({
    'GET /settings/shield': () => jsonResponse(saved),
    'PUT /settings/shield': async (request) => {
      const body = await request.json()
      bodies.push(body)
      saved = {
        ...saved,
        ...body,
        auto_ban: { ...saved.auto_ban, ...body.auto_ban },
      }
      return jsonResponse(saved)
    },
    'GET /settings/shield/auto-ban/preview': preview,
    'GET /settings/shield/entries': () => jsonResponse([]),
    'GET /settings/shield/proposals': (request) => {
      const active = new URL(request.url).searchParams.get('state') === 'active'
      return jsonResponse({
        items: [],
        total: active ? 1 : 3,
        page: 1,
        page_size: 1,
      })
    },
  })
  return { api, bodies }
}

function renderSettings() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ShieldPlatformSettings />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('turning fleet learning off saves it at once and holds automatic bans', async () => {
  const { api, bodies } = mockSettings()
  const view = renderSettings()

  const toggle = await view.findByRole('switch', {
    name: 'Learn from attacks across all services',
  })
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  fireEvent.click(toggle)

  await waitFor(() => expect(toggle.getAttribute('aria-checked')).toBe('false'))
  expect(bodies).toEqual([{ share_observations: false }])
  const ban = view.getByRole('switch', { name: 'Ban attackers automatically' })
  expect(ban.hasAttribute('disabled')).toBe(true)
  await view.findByText('No operator entries yet')
  // Bans and proposals are handled on their own page; here only the counts.
  await view.findByText('1 active ban, 3 proposals to review.')
  expect(
    view.getByRole('link', { name: 'View bans' }).getAttribute('href')
  ).toBe('/settings/shield-proposals?state=active')
  expect(
    view.getByRole('link', { name: 'Review proposals' }).getAttribute('href')
  ).toBe('/settings/shield-proposals')
  api.restore()
})

test('automatic bans show what they would have done, then turn on in one click', async () => {
  const { api, bodies } = mockSettings()
  const view = renderSettings()

  await view.findByText('12 addresses')
  view.getByText(/^Bans apply in 2 of 6 environments/)
  const toggle = view.getByRole('switch', {
    name: 'Ban attackers automatically',
  })
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  fireEvent.click(toggle)
  await waitFor(() => expect(toggle.getAttribute('aria-checked')).toBe('true'))
  expect(bodies).toEqual([{ auto_ban: { enabled: true } }])
  api.restore()
})

test('the ban lengths show their schedule while typed and save together', async () => {
  const { api, bodies } = mockSettings()
  const view = renderSettings()
  const schedule = await view.findByTestId('ban-schedule')
  expect(schedule.textContent).toBe('1 hour → 1 day → 7 days')
  const save = view.getByRole('button', { name: 'Save' })
  expect(save.hasAttribute('disabled')).toBe(true)

  fireEvent.change(view.getByLabelText('Multiply each ban by'), {
    target: { value: '4' },
  })
  fireEvent.change(view.getByLabelText('Longest ban'), {
    target: { value: '2' },
  })
  await waitFor(() =>
    expect(schedule.textContent).toBe('1 hour → 4 hours → 16 hours → 2 days')
  )
  fireEvent.click(save)
  await waitFor(() => expect(bodies).toHaveLength(1))
  // The switch is not part of what the form saves.
  expect(bodies[0]).toEqual({
    auto_ban: {
      probe_threshold: 5,
      first_ban_minutes: 60,
      backoff_multiplier: 4,
      max_ban_minutes: 2880,
      forget_after_days: 30,
    },
  })
  await view.findByText('All changes saved')
  api.restore()
})

test('a longest ban shorter than the first is refused beside the field', async () => {
  const { api, bodies } = mockSettings()
  const view = renderSettings()
  fireEvent.change(await view.findByLabelText('First ban'), {
    target: { value: '200' },
  })
  await view.findByText('The longest ban is at least as long as the first.')
  const save = view.getByRole('button', { name: 'Save' })
  expect(save.hasAttribute('disabled')).toBe(true)
  // Putting it right clears the problem.
  fireEvent.change(view.getByLabelText('First ban'), { target: { value: '2' } })
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false))
  expect(
    view.queryByText('The longest ban is at least as long as the first.')
  ).toBeNull()
  expect(bodies).toEqual([])
  api.restore()
})

test('with nothing enforcing Shield, the preview says a ban does nothing yet', async () => {
  const { api } = mockSettings({
    preview: () => jsonResponse({ ...PREVIEW, enforcing_environments: 0 }),
  })
  const view = renderSettings()
  await view.findByText(/^No environment is in selective or attack mode/)
  api.restore()
})

test('a preview that cannot be counted can be tried again', async () => {
  let calls = 0
  const { api } = mockSettings({
    preview: () =>
      ++calls === 1
        ? jsonResponse({ title: 'Preview Unavailable' }, 503)
        : jsonResponse(PREVIEW),
  })
  const view = renderSettings()
  await view.findByText(/^Could not count/)
  fireEvent.click(view.getByRole('button', { name: 'Retry' }))
  await view.findByText('12 addresses')
  api.restore()
})
