// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes } from 'react-router'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import { getApiKeyQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { createAppQueryClient } from '@/test/app-query-client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import ApiKeyEdit from './ApiKeyEdit'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

// Expires mid-afternoon, a year from the test date: a date input shows only
// the day, so saving without touching it must not move the time.
const STORED_EXPIRY = '2027-11-05T15:45:00Z'

const KEY = {
  id: 1,
  name: 'ci-deploy-key',
  key_prefix: 'tk_abc',
  role_type: 'admin',
  permissions: null,
  is_active: true,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
  expires_at: STORED_EXPIRY,
  last_used_at: null,
}

function renderPage(client = createAppQueryClient()) {
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/settings/keys/1/edit']}>
        <Routes>
          <Route path="/settings/keys/:id/edit" element={<ApiKeyEdit />} />
          <Route path="/settings/keys" element={<p>API key list</p>} />
        </Routes>
        <Toaster />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

async function rename(view: ReturnType<typeof render>, name: string) {
  const input = await view.findByLabelText('Name')
  await act(async () => {
    fireEvent.change(input, { target: { value: name } })
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })
}

test('a save is sent as the PATCH the server routes and keeps the stored expiry', async () => {
  let sent: Record<string, unknown> | null = null
  const api = mockApi({
    'GET /api-keys/1': () => jsonResponse(KEY),
    'PATCH /api-keys/1': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ ...KEY, name: 'renamed-key' })
    },
  })
  const view = renderPage()
  await rename(view, 'renamed-key')

  expect(await view.findByText('API key updated successfully')).toBeTruthy()
  expect(api.called('PUT', '/api-keys/1')).toBe(false)
  expect(sent).not.toBeNull()
  expect(sent!.name).toBe('renamed-key')
  expect(sent!.expires_at).toBe(STORED_EXPIRY)
  api.restore()
})

test('a refused save is reported with the reason and stays on the form', async () => {
  const api = mockApi({
    'GET /api-keys/1': () => jsonResponse(KEY),
    'PATCH /api-keys/1': () =>
      jsonResponse(
        {
          title: 'Bad Request',
          status: 400,
          detail: 'API key name ci-deploy-key is already in use',
        },
        400
      ),
  })
  const view = renderPage()
  await rename(view, 'taken-name')

  await waitFor(() => expect(api.called('PATCH', '/api-keys/1')).toBe(true))
  expect(await view.findByText('Failed to update API key')).toBeTruthy()
  expect(
    await view.findByText('API key name ci-deploy-key is already in use')
  ).toBeTruthy()
  expect(view.queryByText('API key updated successfully')).toBeNull()
  expect(view.queryByText('API key list')).toBeNull()
  api.restore()
})

test('clearing a stored expiry is refused instead of reporting a save that changes nothing', async () => {
  const api = mockApi({
    'GET /api-keys/1': () => jsonResponse(KEY),
    'PATCH /api-keys/1': () => jsonResponse(KEY),
  })
  const view = renderPage()
  const expiry = await view.findByLabelText(/Expiration date/)
  expect(expiry.hasAttribute('required')).toBe(true)
  expect(view.getByText(/an expiration date cannot be removed/)).toBeTruthy()

  await act(async () => {
    fireEvent.change(expiry, { target: { value: '' } })
  })
  // Submitted directly: a browser's own `required` check would stop the
  // click first.
  await act(async () => {
    fireEvent.submit(expiry.closest('form')!)
  })

  expect(
    await view.findByText('The expiration date cannot be removed')
  ).toBeTruthy()
  expect(api.called('PATCH', '/api-keys/1')).toBe(false)
  expect(view.queryByText('API key updated successfully')).toBeNull()
  expect(view.queryByText('API key list')).toBeNull()
  api.restore()
})

test('a key that never expires can still be saved without an expiry', async () => {
  let sent: Record<string, unknown> | null = null
  const api = mockApi({
    'GET /api-keys/1': () => jsonResponse({ ...KEY, expires_at: null }),
    'PATCH /api-keys/1': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ ...KEY, expires_at: null, name: 'renamed-key' })
    },
  })
  const view = renderPage()
  const expiry = await view.findByLabelText(/Expiration date/)
  expect(expiry.hasAttribute('required')).toBe(false)
  await rename(view, 'renamed-key')

  expect(await view.findByText('API key updated successfully')).toBeTruthy()
  expect(sent).not.toBeNull()
  expect(sent!.expires_at ?? null).toBeNull()
  api.restore()
})

test('saving without touching the allowed networks does not send them', async () => {
  let sent: Record<string, unknown> | null = null
  const stored = { ...KEY, allowed_cidrs: ['203.0.113.0/24'] }
  const api = mockApi({
    'GET /api-keys/1': () => jsonResponse(stored),
    'PATCH /api-keys/1': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ ...stored, name: 'renamed-key' })
    },
  })
  const view = renderPage()
  const networks = (await view.findByLabelText(
    /Allowed networks/
  )) as HTMLTextAreaElement
  expect(networks.value).toBe('203.0.113.0/24')
  await rename(view, 'renamed-key')

  expect(await view.findByText('API key updated successfully')).toBeTruthy()
  expect(sent).not.toHaveProperty('allowed_cidrs')
  api.restore()
})

test('changed allowed networks are sent, and an emptied field removes them', async () => {
  const sent: Record<string, unknown>[] = []
  const stored = { ...KEY, allowed_cidrs: ['203.0.113.0/24'] }
  for (const [typed, expected] of [
    ['198.51.100.0/24\n2001:db8::/32', ['198.51.100.0/24', '2001:db8::/32']],
    ['', []],
  ] as const) {
    const api = mockApi({
      'GET /api-keys/1': () => jsonResponse(stored),
      'PATCH /api-keys/1': async (request) => {
        sent.push((await request.json()) as Record<string, unknown>)
        return jsonResponse(stored)
      },
    })
    const view = renderPage()
    const networks = await view.findByLabelText(/Allowed networks/)
    await act(async () => {
      fireEvent.change(networks, { target: { value: typed } })
    })
    await act(async () => {
      fireEvent.click(view.getByRole('button', { name: 'Save' }))
    })
    await waitFor(() => expect(api.called('PATCH', '/api-keys/1')).toBe(true))
    expect(sent[sent.length - 1]!.allowed_cidrs).toEqual([...expected])
    api.restore()
    cleanup()
    toast.dismiss()
  }
})

test('allowed networks with a typo are refused before anything is sent', async () => {
  const api = mockApi({
    'GET /api-keys/1': () => jsonResponse(KEY),
    'PATCH /api-keys/1': () => jsonResponse(KEY),
  })
  const view = renderPage()
  const networks = await view.findByLabelText(/Allowed networks/)
  await act(async () => {
    fireEvent.change(networks, { target: { value: '203.0.113.0/40' } })
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })

  expect(
    await view.findByText('The allowed networks are not valid')
  ).toBeTruthy()
  expect(api.called('PATCH', '/api-keys/1')).toBe(false)
  expect(view.queryByText('API key list')).toBeNull()
  api.restore()
})

test('a key already in the cache fills the form, so a rename keeps its networks and state', async () => {
  const restricted = {
    ...KEY,
    is_active: false,
    expires_at: null,
    allowed_cidrs: ['203.0.113.0/24'],
  }
  let sent: Record<string, unknown> | null = null
  const api = mockApi({
    'GET /api-keys/1': () => jsonResponse(restricted),
    'PATCH /api-keys/1': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ ...restricted, name: 'renamed-key' })
    },
  })
  // Opened from the detail page: the key is cached before the form mounts.
  const client = createAppQueryClient()
  client.setQueryData(getApiKeyQueryKey({ path: { id: 1 } }), restricted)
  const view = renderPage(client)
  await rename(view, 'renamed-key')

  expect(await view.findByText('API key updated successfully')).toBeTruthy()
  expect(sent).not.toBeNull()
  expect(sent!.name).toBe('renamed-key')
  expect(sent!.is_active, 'an inactive key stays inactive').toBe(false)
  // An untouched list is not sent, so the stored restriction stays.
  expect(sent!.allowed_cidrs).toBeUndefined()
  api.restore()
})

test('a save that saved nothing keeps the edits even if the key changed meanwhile', async () => {
  let reads = 0
  const api = mockApi({
    // Each read differs, as when the key is used while the form is open.
    'GET /api-keys/1': () =>
      jsonResponse({ ...KEY, last_used_at: `2026-02-0${++reads}T00:00:00Z` }),
    'PATCH /api-keys/1': () =>
      jsonResponse(
        {
          title: 'Bad Request',
          status: 400,
          detail: 'API key name ci-deploy-key is already in use',
        },
        400
      ),
  })
  const view = renderPage()
  await rename(view, 'taken-name')

  expect(await view.findByText('Failed to update API key')).toBeTruthy()
  // Give a refetch, if any were started, the time to land.
  await new Promise((resolve) => setTimeout(resolve, 100))
  expect((view.getByLabelText('Name') as HTMLInputElement).value).toBe(
    'taken-name'
  )
  api.restore()
})

test('the key being used while the form is open keeps an unsaved list of networks', async () => {
  let reads = 0
  const api = mockApi({
    'GET /api-keys/1': () =>
      jsonResponse({ ...KEY, last_used_at: `2026-02-0${++reads}T00:00:00Z` }),
  })
  const client = createAppQueryClient()
  const view = renderPage(client)
  const networks = (await view.findByLabelText(
    /Allowed networks/
  )) as HTMLTextAreaElement
  await act(async () => {
    fireEvent.change(networks, { target: { value: '203.0.113.0/24' } })
  })
  await act(async () => {
    await client.invalidateQueries({
      queryKey: getApiKeyQueryKey({ path: { id: 1 } }),
    })
  })

  expect(reads).toBe(2)
  expect(networks.value).toBe('203.0.113.0/24')
  api.restore()
})

test('a blank name is refused before anything is sent', async () => {
  const api = mockApi({
    'GET /api-keys/1': () => jsonResponse(KEY),
    'PATCH /api-keys/1': () => jsonResponse(KEY),
  })
  const view = renderPage()
  await rename(view, '   ')

  expect(await view.findByText('The key needs a name')).toBeTruthy()
  expect(api.called('PATCH', '/api-keys/1')).toBe(false)
  api.restore()
})

test('an update saved before the agent proxy confirmed its cut shows the stored key', async () => {
  let saved = false
  const api = mockApi({
    'GET /api-keys/1': () =>
      jsonResponse(saved ? { ...KEY, name: 'renamed-key' } : KEY),
    'PATCH /api-keys/1': () => {
      saved = true
      return jsonResponse(
        {
          type: 'https://temps.sh/probs/agent-key-sessions-not-cut',
          title: 'Agent key change saved, sessions not yet cut',
          status: 503,
          detail:
            'API key 1 was updated, and that change is saved. The agent proxy has not confirmed that the sessions it ended are cut.',
          api_key_id: 1,
          change_saved: true,
        },
        503
      )
    },
  })
  const view = renderPage()
  await rename(view, 'renamed-key')

  expect(await view.findByText('Failed to update API key')).toBeTruthy()
  const reads = () =>
    api.calls.filter((c) => c.method === 'GET' && c.path === '/api-keys/1')
      .length
  await waitFor(() => expect(reads()).toBeGreaterThan(1))
  expect((view.getByLabelText('Name') as HTMLInputElement).value).toBe(
    'renamed-key'
  )
  api.restore()
})

test('widening the allowed networks asks for verification, then saves the same change', async () => {
  const sent: Record<string, unknown>[] = []
  let verified = false
  const stored = { ...KEY, allowed_cidrs: ['203.0.113.0/24'] }
  const api = mockApi({
    'GET /api-keys/1': () => jsonResponse(stored),
    'POST /auth/step-up': () => {
      verified = true
      return jsonResponse({ verified: true })
    },
    'PATCH /api-keys/1': async (request) => {
      sent.push((await request.json()) as Record<string, unknown>)
      if (!verified)
        return jsonResponse(
          {
            status: 428,
            title: 'Verification required',
            detail: 'Verify this sensitive action',
            error_code: 'STEP_UP_REQUIRED',
          },
          428
        )
      return jsonResponse({ ...stored, allowed_cidrs: null })
    },
  })
  const view = renderPage()
  const networks = await view.findByLabelText(/Allowed networks/)
  await act(async () => {
    fireEvent.change(networks, { target: { value: '' } })
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })

  const code = await view.findByLabelText('TOTP or recovery code')
  expect(view.queryByText('API key updated successfully')).toBeNull()
  await act(async () => {
    fireEvent.change(code, { target: { value: '123456' } })
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Verify and continue' }))
  })

  expect(await view.findByText('API key updated successfully')).toBeTruthy()
  expect(sent.map((body) => body.allowed_cidrs)).toEqual([[], []])
  api.restore()
})
