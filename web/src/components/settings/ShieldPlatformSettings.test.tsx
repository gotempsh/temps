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

/**
 * The API, holding what is saved, and the bodies it was sent. `put` decides
 * how a save is answered: `store()` saves it and gives the answer to return.
 */
function mockSettings({
  settings = SETTINGS,
  preview = () => jsonResponse(PREVIEW),
  put = (store) => store(),
}: {
  settings?: typeof SETTINGS
  preview?: (request: Request) => Response | Promise<Response>
  put?: (store: () => Response) => Response | Promise<Response>
} = {}) {
  let saved = settings
  const bodies: unknown[] = []
  const api = mockApi({
    'GET /settings/shield': () => jsonResponse(saved),
    'PUT /settings/shield': async (request) => {
      const body = await request.json()
      bodies.push(body)
      return put(() => {
        saved = {
          ...saved,
          ...body,
          auto_ban: { ...saved.auto_ban, ...body.auto_ban },
        }
        return jsonResponse(saved)
      })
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

test('an answer that arrives after a newer save does not undo it', async () => {
  // The first save is stored at once and answered late, with what was stored
  // before the second.
  let release = () => {}
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  let saves = 0
  const { api, bodies } = mockSettings({
    put: (store) => {
      const answer = store()
      return ++saves === 1 ? held.then(() => answer) : answer
    },
  })
  const view = renderSettings()
  const toggle = await view.findByRole('switch', {
    name: 'Ban attackers automatically',
  })
  fireEvent.click(toggle)
  await waitFor(() => expect(bodies).toHaveLength(1))

  const multiplier = view.getByLabelText(
    'Multiply each ban by'
  ) as HTMLInputElement
  fireEvent.change(multiplier, { target: { value: '4' } })
  const save = view.getByRole('button', { name: 'Save' })
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false))
  fireEvent.click(save)
  await waitFor(() => expect(bodies).toHaveLength(2))
  await view.findByText('All changes saved')
  expect(multiplier.value).toBe('4')

  release()
  await waitFor(() => expect(toggle.hasAttribute('disabled')).toBe(false))
  await waitFor(() => expect(multiplier.value).toBe('4'))
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect(
    api.calls.filter(
      (call) => call.method === 'GET' && call.path === '/settings/shield'
    ).length
  ).toBeGreaterThan(1)
  api.restore()
})

test('a refused save says why beside Save and keeps what was typed', async () => {
  const { api, bodies } = mockSettings({
    put: () =>
      jsonResponse(
        {
          title: 'Invalid Configuration',
          detail: 'The longest ban is at most 90 days.',
        },
        400
      ),
  })
  const view = renderSettings()
  const multiplier = (await view.findByLabelText(
    'Multiply each ban by'
  )) as HTMLInputElement
  fireEvent.change(multiplier, { target: { value: '4' } })
  const save = view.getByRole('button', { name: 'Save' })
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false))
  fireEvent.click(save)

  const problem = await view.findByRole('alert')
  expect(problem.textContent).toBe('The longest ban is at most 90 days.')
  expect(bodies).toHaveLength(1)
  // Nothing typed is lost, and it can be saved again.
  expect(multiplier.value).toBe('4')
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false))
  api.restore()
})

test('a count for another threshold is not shown as this one’s', async () => {
  // The count for 9 never arrives.
  const { api } = mockSettings({
    preview: (request) => {
      const threshold = new URL(request.url).searchParams.get('probe_threshold')
      return threshold === '9'
        ? new Promise<Response>(() => {})
        : jsonResponse(PREVIEW)
    },
  })
  const view = renderSettings()
  await view.findByText('12 addresses')
  fireEvent.change(view.getByLabelText('Secret probes to ban'), {
    target: { value: '9' },
  })
  await view.findByText(/^Counting what a threshold of 9 would have banned/)
  expect(view.queryByText('12 addresses')).toBeNull()
  // Back at the counted threshold, its count is shown again.
  fireEvent.change(view.getByLabelText('Secret probes to ban'), {
    target: { value: '5' },
  })
  await view.findByText('12 addresses')
  api.restore()
})

test('no count is shown for a threshold that cannot be saved', async () => {
  const { api } = mockSettings()
  const view = renderSettings()
  await view.findByText('12 addresses')
  // Another field is wrong, and the threshold is changed to one never counted.
  fireEvent.change(view.getByLabelText('Forget after (days)'), {
    target: { value: '' },
  })
  fireEvent.change(view.getByLabelText('Secret probes to ban'), {
    target: { value: '2000' },
  })
  await view.findByText(/^A threshold from 1 to 1,000 shows/)
  expect(view.queryByText('12 addresses')).toBeNull()
  // A threshold that can be saved is counted though the other field is not
  // put right yet.
  fireEvent.change(view.getByLabelText('Secret probes to ban'), {
    target: { value: '5' },
  })
  await view.findByText('12 addresses')
  expect(
    view.getByRole('button', { name: 'Save' }).hasAttribute('disabled')
  ).toBe(true)
  api.restore()
})
