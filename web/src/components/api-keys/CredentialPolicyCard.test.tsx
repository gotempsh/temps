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
import {
  getCredentialPolicyQueryKey,
  getCredentialPolicyReportQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  CredentialPolicy,
  CredentialPolicyReport,
  ReportedCredential,
} from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { reportDates } from './api-key-display'
import { CredentialPolicyCard, REPORT_PAGE_SIZE } from './CredentialPolicyCard'

installBrowserWindow()
afterEach(cleanup)

const STORED: CredentialPolicy = {
  max_lifetime_days: 90,
  require_expiry: false,
  unused_warning_days: 60,
}
const NOTHING_REPORTED: CredentialPolicyReport = {
  credentials: [],
  total: 0,
  outside_policy: 0,
  unused: 0,
}
const UNAVAILABLE = {
  title: 'Service unavailable',
  status: 503,
  detail: 'try again',
}

function reported(id: number): ReportedCredential {
  return {
    kind: 'api_key',
    id,
    name: `ci-runner-${id}`,
    prefix: 'tk_examp',
    user_id: 1,
    user_email: 'admin@example.com',
    expires_at: null,
    last_used_at: null,
    created_at: '2026-01-01T00:00:00Z',
    outside_policy: true,
    unused: false,
  }
}

function renderCard() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <CredentialPolicyCard />
    </QueryClientProvider>
  )
  return { client, view }
}

const maxLifetime = (view: ReturnType<typeof render>) =>
  view.getByLabelText('Longest lifetime (days)') as HTMLInputElement
const unusedWarning = (view: ReturnType<typeof render>) =>
  view.getByLabelText('Warn when unused for (days)') as HTMLInputElement
const locked = (view: ReturnType<typeof render>) =>
  maxLifetime(view).closest('fieldset')?.hasAttribute('disabled')

test('an unsaved edit survives a refresh that brings another change', async () => {
  let stored = STORED
  const api = mockApi({
    'GET /api-keys/policy': () => jsonResponse(stored),
    'GET /api-keys/policy/report': () => jsonResponse(NOTHING_REPORTED),
  })
  const { client, view } = renderCard()
  await waitFor(() => expect(maxLifetime(view).value).toBe('90'))

  fireEvent.input(maxLifetime(view), { target: { value: '30' } })
  // Another administrator saves a different warning period meanwhile.
  stored = { ...STORED, max_lifetime_days: 120, unused_warning_days: 45 }
  await act(async () => {
    await client.invalidateQueries({ queryKey: getCredentialPolicyQueryKey() })
  })

  // What was being typed is kept; the field nobody touched follows the server.
  await waitFor(() => expect(unusedWarning(view).value).toBe('45'))
  expect(maxLifetime(view).value).toBe('30')
  expect(
    view.getByRole('button', { name: 'Save limits' }).hasAttribute('disabled')
  ).toBe(false)
  api.restore()
})

const overtaken = (view: ReturnType<typeof render>) =>
  view.queryByText(/Someone else changed the limits while you were editing/)

test('a refresh that brings another change under an edit says so before it is replaced', async () => {
  // Being edited from 90 to 60 days while another administrator stores 30.
  const theirs: CredentialPolicy = { ...STORED, max_lifetime_days: 30 }
  let stored = STORED
  let sent: Record<string, unknown> | undefined
  const api = mockApi({
    'GET /api-keys/policy': () => jsonResponse(stored),
    'GET /api-keys/policy/report': () => jsonResponse(NOTHING_REPORTED),
    'PUT /api-keys/policy': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      stored = { ...STORED, max_lifetime_days: 60 }
      return jsonResponse(stored)
    },
  })
  const { client, view } = renderCard()
  await waitFor(() => expect(maxLifetime(view).value).toBe('90'))
  expect(overtaken(view)).toBeNull()

  fireEvent.input(maxLifetime(view), { target: { value: '60' } })
  const save = view.getByRole('button', { name: 'Save limits' })
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false))
  expect(overtaken(view)).toBeNull()
  stored = theirs
  await act(async () => {
    await client.invalidateQueries({ queryKey: getCredentialPolicyQueryKey() })
  })

  // The field keeps the 60 being typed, so their 30 would never be seen:
  // the form names what is stored now, above the button that replaces it.
  await waitFor(() => expect(overtaken(view)).toBeTruthy())
  expect(overtaken(view)?.textContent).toContain('longest lifetime 30 days')
  expect(maxLifetime(view).value).toBe('60')

  await act(async () => {
    fireEvent.click(save)
  })
  await waitFor(() => expect(sent?.replaces).toEqual(theirs))
  // Saved: nothing is being edited any more, and nothing was overtaken.
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(true))
  expect(overtaken(view)).toBeNull()
  api.restore()
})

test('a refresh with nothing being edited just shows the new limits', async () => {
  let stored = STORED
  const api = mockApi({
    'GET /api-keys/policy': () => jsonResponse(stored),
    'GET /api-keys/policy/report': () => jsonResponse(NOTHING_REPORTED),
  })
  const { client, view } = renderCard()
  await waitFor(() => expect(maxLifetime(view).value).toBe('90'))
  stored = { ...STORED, max_lifetime_days: 30 }
  await act(async () => {
    await client.invalidateQueries({ queryKey: getCredentialPolicyQueryKey() })
  })
  await waitFor(() => expect(maxLifetime(view).value).toBe('30'))
  expect(overtaken(view)).toBeNull()
  api.restore()
})

test('an unsaved edit survives a refresh that fails', async () => {
  let fail = false
  const api = mockApi({
    'GET /api-keys/policy': () =>
      fail ? jsonResponse(UNAVAILABLE, 503) : jsonResponse(STORED),
    'GET /api-keys/policy/report': () => jsonResponse(NOTHING_REPORTED),
  })
  const { client, view } = renderCard()
  await waitFor(() => expect(maxLifetime(view).value).toBe('90'))

  fireEvent.input(maxLifetime(view), { target: { value: '30' } })
  fail = true
  await act(async () => {
    await client.invalidateQueries({ queryKey: getCredentialPolicyQueryKey() })
  })

  expect(await view.findByText('Key limits unavailable')).toBeTruthy()
  expect(maxLifetime(view).value).toBe('30')
  api.restore()
})

test('the fields are locked while a save is on its way, then show what was saved', async () => {
  let release: () => void = () => {}
  const gate = new Promise<void>((resolve) => {
    release = resolve
  })
  let body: unknown
  const api = mockApi({
    'GET /api-keys/policy': () => jsonResponse(STORED),
    'GET /api-keys/policy/report': () => jsonResponse(NOTHING_REPORTED),
    'PUT /api-keys/policy': async (request) => {
      body = await request.json()
      await gate
      return jsonResponse({ ...STORED, max_lifetime_days: 30 })
    },
  })
  const { view } = renderCard()
  await waitFor(() => expect(maxLifetime(view).value).toBe('90'))

  fireEvent.input(maxLifetime(view), { target: { value: '30' } })
  const save = view.getByRole('button', { name: 'Save limits' })
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false))
  await act(async () => {
    fireEvent.click(save)
  })
  // A value typed now would be replaced by the answer, so none can be.
  await waitFor(() => expect(locked(view)).toBe(true))

  await act(async () => {
    release()
  })
  await waitFor(() => expect(locked(view)).toBe(false))
  // The save names the limits it was made from.
  expect(body).toEqual({ ...STORED, max_lifetime_days: 30, replaces: STORED })
  expect(maxLifetime(view).value).toBe('30')
  expect(save.hasAttribute('disabled')).toBe(true)
  api.restore()
})

test('a save over limits someone else changed meanwhile writes nothing and keeps the edit', async () => {
  // Another administrator stored a 30-day limit after this page read 90.
  const theirs: CredentialPolicy = { ...STORED, max_lifetime_days: 30 }
  let stored = STORED
  const sent: Array<Record<string, unknown>> = []
  const api = mockApi({
    'GET /api-keys/policy': () => jsonResponse(stored),
    'GET /api-keys/policy/report': () => jsonResponse(NOTHING_REPORTED),
    'PUT /api-keys/policy': async (request) => {
      const body = (await request.json()) as Record<string, unknown>
      sent.push(body)
      if (JSON.stringify(body.replaces) !== JSON.stringify(stored)) {
        return jsonResponse(
          {
            type: 'https://temps.sh/probs/credential-policy-changed',
            title: 'Credential Policy Changed',
            status: 409,
            detail: 'the credential policy changed since it was read',
          },
          409
        )
      }
      stored = {
        max_lifetime_days: body.max_lifetime_days as number | null,
        require_expiry: body.require_expiry as boolean,
        unused_warning_days: body.unused_warning_days as number | null,
      }
      return jsonResponse(stored)
    },
  })
  const { view } = renderCard()
  await waitFor(() => expect(maxLifetime(view).value).toBe('90'))
  stored = theirs

  fireEvent.input(unusedWarning(view), { target: { value: '45' } })
  const save = view.getByRole('button', { name: 'Save limits' })
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false))
  await act(async () => {
    fireEvent.click(save)
  })

  // Refused: their limit arrives in the field nobody edited here and is
  // named above the button, and the edit is still there to save.
  await waitFor(() => expect(maxLifetime(view).value).toBe('30'))
  expect(unusedWarning(view).value).toBe('45')
  expect(overtaken(view)?.textContent).toContain('longest lifetime 30 days')
  expect(sent[0].replaces).toEqual(STORED)
  expect(stored).toEqual(theirs)

  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false))
  await act(async () => {
    fireEvent.click(save)
  })
  await waitFor(() =>
    expect(stored).toEqual({ ...theirs, unused_warning_days: 45 })
  )
  expect(sent[1].replaces).toEqual(theirs)
  api.restore()
})

test('limits that cannot be read can be replaced without reading them', async () => {
  let saved: CredentialPolicy | undefined
  const api = mockApi({
    'GET /api-keys/policy': () =>
      saved
        ? jsonResponse(saved)
        : jsonResponse(
            {
              type: 'https://temps.sh/probs/credential-policy-unreadable',
              title: 'Credential Policy Unreadable',
              status: 500,
              detail: 'the stored credential policy cannot be read',
            },
            500
          ),
    'GET /api-keys/policy/report': () => jsonResponse(NOTHING_REPORTED),
    'PUT /api-keys/policy': async (request) => {
      saved = (await request.json()) as CredentialPolicy
      return jsonResponse(saved)
    },
  })
  const { view } = renderCard()
  expect(await view.findByText('Key limits unavailable')).toBeTruthy()
  expect(
    view.getByText('Saving replaces the stored limits, which cannot be read.')
  ).toBeTruthy()
  // Nothing was typed, and saving is still offered: it is the repair.
  const save = view.getByRole('button', { name: 'Save limits' })
  expect(save.hasAttribute('disabled')).toBe(false)

  await act(async () => {
    fireEvent.click(save)
  })
  await waitFor(() =>
    expect(saved).toEqual({
      max_lifetime_days: null,
      require_expiry: false,
      unused_warning_days: 90,
    })
  )
  await waitFor(() =>
    expect(view.queryByText('Key limits unavailable')).toBeNull()
  )
  api.restore()
})

test('any other failed read offers no form: saving could undo limits in force', async () => {
  const api = mockApi({
    'GET /api-keys/policy': () => jsonResponse(UNAVAILABLE, 503),
  })
  const { view } = renderCard()
  expect(await view.findByText('Key limits unavailable')).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Save limits' })).toBeNull()
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
  api.restore()
})

test('reported rows stay when a refresh of the report fails', async () => {
  let fail = false
  const api = mockApi({
    'GET /api-keys/policy': () => jsonResponse(STORED),
    'GET /api-keys/policy/report': () =>
      fail
        ? jsonResponse(UNAVAILABLE, 503)
        : jsonResponse({
            credentials: [reported(1)],
            total: 1,
            outside_policy: 1,
            unused: 0,
          } satisfies CredentialPolicyReport),
  })
  const { client, view } = renderCard()
  expect(await view.findByText('ci-runner-1')).toBeTruthy()

  fail = true
  await act(async () => {
    await client.invalidateQueries({
      queryKey: getCredentialPolicyReportQueryKey(),
    })
  })
  expect(await view.findByText('Keys to look at unavailable')).toBeTruthy()
  expect(view.getByText('ci-runner-1')).toBeTruthy()
  expect(
    view.getByText('Showing last-known data. It is stale and may have changed.')
  ).toBeTruthy()
  api.restore()
})

test('a report page that fails to load keeps the last one and the way back', async () => {
  const total = REPORT_PAGE_SIZE + 1
  const api = mockApi({
    'GET /api-keys/policy': () => jsonResponse(STORED),
    'GET /api-keys/policy/report': (request) => {
      const page = Number(new URL(request.url).searchParams.get('page') ?? 1)
      if (page === 2) return jsonResponse(UNAVAILABLE, 503)
      return jsonResponse({
        credentials: Array.from({ length: REPORT_PAGE_SIZE }, (_, i) =>
          reported(total - i)
        ),
        total,
        outside_policy: total,
        unused: 0,
      } satisfies CredentialPolicyReport)
    },
  })
  const { view } = renderCard()
  expect(await view.findByText(`ci-runner-${total}`)).toBeTruthy()

  await act(async () => {
    fireEvent.click(view.getAllByRole('button', { name: /next/i })[0])
  })
  expect(await view.findByText('Keys to look at unavailable')).toBeTruthy()
  // The page that loaded is still there, with its pager.
  expect(view.getByText(`ci-runner-${total}`)).toBeTruthy()
  expect(view.getAllByRole('button', { name: /next/i }).length).toBeGreaterThan(
    0
  )
  api.restore()
})

test('a narrow report still says when a key was used and when it ends', async () => {
  expect(reportDates({ last_used_at: null, expires_at: null })).toBe(
    'Never used · never expires'
  )
  expect(
    reportDates({
      last_used_at: '2026-03-04T10:00:00Z',
      expires_at: '2027-01-02T10:00:00Z',
    })
  ).toBe('Last used Mar 4, 2026 · expires Jan 2, 2027')

  const api = mockApi({
    'GET /api-keys/policy': () => jsonResponse(STORED),
    'GET /api-keys/policy/report': () =>
      jsonResponse({
        credentials: [reported(1)],
        total: 1,
        outside_policy: 1,
        unused: 0,
      } satisfies CredentialPolicyReport),
  })
  const { view } = renderCard()
  // Under the name, shown only where the two date columns are hidden.
  const dates = await view.findByText('Never used · never expires')
  expect(dates.className).toContain('@3xl:hidden')
  api.restore()
})
