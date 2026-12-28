// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { Toaster } from 'sonner'
import { getEncryptionKeyOptions } from '@/api/client/@tanstack/react-query.gen'
import { client as sdk } from '@/api/client/client.gen'
import type {
  EncryptionKeyResponse,
  EncryptionKeyState,
} from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { EncryptionKeyBanner } from './EncryptionKeyBanner'

installBrowserWindow()
afterEach(cleanup)

const OWN_KEY = 'local:0123456789abcdef'

const answer = (
  state: EncryptionKeyState,
  tried = 4
): EncryptionKeyResponse => ({
  state,
  key: OWN_KEY,
  // Without anything tried, another key is on record.
  can_be_kept: state === 'does_not_fit' && tried > 0,
  refuses_secrets: false,
  started_in_spite_of_the_record: false,
  source: '/data/encryption_key',
  since: '2026-01-15T12:30:00Z',
  secrets_opened: 0,
  secrets_tried: tried,
  unopened: ['webhooks.secret'],
  not_judged: [],
})

function banner(state: EncryptionKeyState, role = 'admin', tried = 4) {
  return bannerOf(answer(state, tried), role)
}

function bannerOf(data: EncryptionKeyResponse, role = 'admin') {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getEncryptionKeyOptions().queryKey, data)
  return show(client, role)
}

function show(client: QueryClient, role: string) {
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider value={{ user: { role } } as never}>
        <MemoryRouter>
          <EncryptionKeyBanner />
          <Toaster />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('says that the key does not fit and which file belongs there', () => {
  const text = bannerOf({
    ...answer('does_not_fit'),
    refuses_secrets: true,
  }).getByRole('alert').textContent
  expect(text).toContain('it opened 0 of 4')
  expect(text).toContain('does not fit the stored secrets')
  expect(text).toContain('Put the original key back at /data/encryption_key')
})

test('a key that opens nearly all may well be the right one', () => {
  const text = bannerOf({
    ...answer('does_not_fit', 123),
    secrets_opened: 122,
  }).getByRole('alert').textContent
  expect(text).toContain('This may not be the right encryption key')
  expect(text).toContain('it opened 122 of 123')
  expect(text).toContain('If another key belongs here, put it back')
  expect(text).toContain('If not, keep this one')
})

test('a key is not kept while another one is on record', () => {
  const view = banner('does_not_fit', 'admin', 0)
  const text = view.getByRole('alert').textContent
  expect(text).toContain('Put the original key back at /data/encryption_key')
  expect(text).not.toContain('keep this one')
  expect(view.queryByRole('button')).toBeNull()
})

test('says whether new secrets are saved', () => {
  const doubted = answer('does_not_fit')
  const text = (data: EncryptionKeyResponse) => {
    const shown = bannerOf(data).getByRole('alert').textContent
    cleanup()
    return shown
  }
  expect(text(doubted)).not.toContain('new secrets are not saved')
  expect(text({ ...doubted, refuses_secrets: true })).toContain(
    'new secrets are not saved'
  )
})

test('says which key file seals new secrets on a server started in spite of the record', () => {
  const text = bannerOf({
    ...answer('does_not_fit', 0),
    started_in_spite_of_the_record: true,
  }).getByRole('alert').textContent
  expect(text).toContain('--start-with-unopened-data-keys')
  expect(text).toContain('encrypted with the key in /data/encryption_key')
})

/** The server's answers to a request to keep the key, one after the other. */
async function withServer(
  answers: Response[],
  work: (sent: unknown[]) => Promise<void>
) {
  const sent: unknown[] = []
  const before = sdk.getConfig()
  sdk.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const request = new Request(input, init)
        const body = request.method === 'POST' ? await request.json() : null
        if (request.url.endsWith('/settings/encryption-key/keep')) {
          sent.push(body)
          return answers.shift() ?? Response.json({}, { status: 500 })
        }
        if (request.method === 'POST') return Response.json({})
        return Response.json(answer('does_not_fit'))
      },
      { preconnect: fetch.preconnect }
    ),
  })
  try {
    await work(sent)
  } finally {
    sdk.setConfig({ baseUrl: before.baseUrl, fetch: before.fetch })
  }
}

const stepUp = (mfaSetup: boolean) =>
  Response.json(
    { error_code: 'STEP_UP_REQUIRED', mfa_setup_required: mfaSetup },
    { status: 428 }
  )

test('keeps the key that was shown, once the person read what is lost', async () => {
  await withServer(
    [stepUp(false), Response.json(answer('confirmed', 0))],
    async (sent) => {
      const view = banner('does_not_fit')
      fireEvent.click(view.getByRole('button', { name: 'Keep this key' }))
      const text = (await view.findByRole('alertdialog')).textContent
      expect(text).toContain(OWN_KEY)
      expect(text).toContain('4 of the 4 stored secrets do not open')
      expect(text).toContain('webhooks.secret')
      expect(text).toContain('refuse to start with any other key file')
      expect(text).toContain('temps encryption-key keep')
      expect(sent).toEqual([])

      fireEvent.click(view.getByRole('button', { name: 'Keep this key' }))
      const code = await view.findByLabelText('TOTP or recovery code')
      expect(sent).toEqual([{ key: OWN_KEY }])
      fireEvent.change(code, { target: { value: '123456' } })
      fireEvent.click(view.getByRole('button', { name: /Verify/ }))
      await waitFor(() => expect(sent).toHaveLength(2))
      expect(sent[1]).toEqual({ key: OWN_KEY })
      await waitFor(() => expect(view.queryByRole('alert')).toBeNull())
    }
  )
})

test('changes nothing when the person cancels', async () => {
  await withServer([], async (sent) => {
    const view = banner('does_not_fit')
    fireEvent.click(view.getByRole('button', { name: 'Keep this key' }))
    await view.findByRole('alertdialog')
    fireEvent.click(view.getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(view.queryByRole('alertdialog')).toBeNull())
    expect(sent).toEqual([])
  })
})

test('names the server command when no second factor can be set up', async () => {
  await withServer([stepUp(true)], async () => {
    const view = bannerOf({ ...answer('does_not_fit'), refuses_secrets: true })
    fireEvent.click(view.getByRole('button', { name: 'Keep this key' }))
    await view.findByRole('alertdialog')
    fireEvent.click(view.getByRole('button', { name: 'Keep this key' }))
    await view.findByText('You have no second factor')
    expect(view.queryByText('Configure MFA')).toBeNull()
  })
})

test('says why the server did not keep the key', async () => {
  const refused = { title: 'Changed', detail: 'This server runs with another' }
  await withServer([Response.json(refused, { status: 409 })], async () => {
    const view = banner('does_not_fit')
    fireEvent.click(view.getByRole('button', { name: 'Keep this key' }))
    await view.findByRole('alertdialog')
    fireEvent.click(view.getByRole('button', { name: 'Keep this key' }))
    await view.findByText('This server runs with another')
  })
})

test('is not there while the key fits or nothing shows that it does not', () => {
  for (const state of ['confirmed', 'not_confirmed'] as const) {
    expect(banner(state).container.textContent).toBe('')
    cleanup()
  }
})

test('is there after a first request that failed', async () => {
  let requests = 0
  const before = sdk.getConfig()
  sdk.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async () => {
        requests += 1
        return requests === 1
          ? Response.json({ title: 'Unavailable' }, { status: 503 })
          : Response.json(answer('does_not_fit'))
      },
      { preconnect: fetch.preconnect }
    ),
  })
  try {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: 1, retryDelay: 0 } },
    })
    const alert = await show(client, 'admin').findByRole('alert')
    expect(alert.textContent).toContain('it opened 0 of 4')
    expect(requests).toBe(2)
  } finally {
    sdk.setConfig({ baseUrl: before.baseUrl, fetch: before.fetch })
  }
})

test('an answer cached for an administrator is not shown to anybody else', () => {
  expect(banner('does_not_fit', 'user').container.textContent).toBe('')
})
