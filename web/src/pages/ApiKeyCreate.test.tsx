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
import { MemoryRouter, useLocation } from 'react-router'
import type { UserResponse } from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import ApiKeyCreate from './ApiKeyCreate'

installBrowserWindow()
afterEach(cleanup)

const CATALOGUE = {
  permissions: [
    { category: 'Projects', name: 'projects:read', description: 'Read' },
    { category: 'Projects', name: 'projects:write', description: 'Change' },
    { category: 'Domains', name: 'domains:read', description: 'Read' },
    { category: 'Domains', name: 'domains:delete', description: 'Remove' },
    { category: 'System', name: 'system:admin', description: 'Administer' },
  ],
  roles: [
    {
      name: 'admin',
      description: 'Full access',
      permissions: [
        'projects:read',
        'projects:write',
        'domains:read',
        'domains:delete',
        'system:admin',
      ],
    },
    {
      name: 'user',
      description: 'Standard access',
      permissions: [
        'projects:read',
        'projects:write',
        'domains:read',
        'domains:delete',
      ],
    },
    {
      name: 'reader',
      description: 'Read only',
      permissions: ['projects:read', 'domains:read'],
    },
  ],
}

function Location() {
  const location = useLocation()
  return (
    <output data-testid="location">
      {location.pathname}
      {location.search}
      {location.hash}
    </output>
  )
}

function renderPage(role: string | undefined, entry: string) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={
          role === undefined
            ? undefined
            : {
                user: { id: 1, role } as unknown as UserResponse,
                isLoading: false,
                error: null,
                logout: async () => {},
                refetch: () => {},
              }
        }
      >
        <MemoryRouter initialEntries={[entry]}>
          <ApiKeyCreate />
          <Location />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

/** What a server without a longest lifetime answers. */
const NO_LIMITS = {
  max_lifetime_days: null,
  require_expiry: false,
  unused_warning_days: 90,
}

function mockCatalogue(onCreate?: (body: Record<string, unknown>) => void) {
  return mockApi({
    'GET /api-keys/permissions': () => jsonResponse(CATALOGUE),
    'GET /api-keys/limits': () => jsonResponse(NO_LIMITS),
    'GET /projects': () =>
      jsonResponse({
        projects: [{ id: 7, name: 'App', slug: 'app' }],
        total: 1,
      }),
    'GET /projects/7/environments': () =>
      jsonResponse([{ id: 9, name: 'Preview' }]),
    'POST /api-keys': async (request) => {
      const body = (await request.json()) as Record<string, unknown>
      onCreate?.(body)
      return jsonResponse({
        ...body,
        id: 42,
        api_key: 'tk_example_secret',
        key_prefix: 'tk_example',
        created_at: '2026-01-01T00:00:00Z',
      })
    },
  })
}

type View = ReturnType<typeof renderPage>

const createButton = (view: View) =>
  view.getByRole('button', { name: 'Create key' })

/** Create, once the server's limits are read and nothing else blocks it. */
async function readyToCreate(view: View) {
  await waitFor(() =>
    expect(createButton(view).getAttribute('aria-disabled')).toBe('false')
  )
  return createButton(view)
}

/** The permission checkbox labelled `name` (its label holds the description too). */
function permissionBox(view: View, name: string): HTMLElement | null {
  const label = view.queryByText(name, { selector: 'span.font-mono' })
  const id = label?.closest('label')?.getAttribute('for')
  return id ? document.getElementById(id) : null
}

function isChecked(view: View, name: string) {
  return permissionBox(view, name)?.getAttribute('data-state') === 'checked'
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 50))

test('a link prefills every field and never creates a key by itself', async () => {
  let created = 0
  const api = mockCatalogue(() => created++)
  const view = renderPage(
    'admin',
    '/settings/keys/new?name=ci-runner-1&expires_in=30d&access=custom&permissions=projects:read,domains:read'
  )
  const name = (await view.findByLabelText('Name')) as HTMLInputElement
  expect(name.value).toBe('ci-runner-1')
  expect(view.getByRole('combobox', { name: 'Expires in' }).textContent).toBe(
    '30 days'
  )
  expect(
    view.getByRole('radio', { name: /^custom/ }).getAttribute('aria-checked')
  ).toBe('true')
  expect(view.getByTestId('permission-summary').textContent).toContain(
    '2 of 5 selected'
  )
  expect(isChecked(view, 'projects:read')).toBe(true)
  expect(isChecked(view, 'domains:read')).toBe(true)
  // Read-only access from a link needs no confirmation, but still a click.
  expect(view.queryByText('This link asks for high-risk access')).toBeNull()

  await settle()
  expect(created).toBe(0)
  expect(api.called('POST', '/api-keys')).toBe(false)
  api.restore()
})

test('unknown permissions and permissions the user lacks are dropped and listed', async () => {
  const api = mockCatalogue()
  const view = renderPage(
    'reader',
    `/settings/keys/new?permissions=projects:read,projects:write,billing:${encodeURIComponent('<b>steal</b>')}`
  )
  const notice = await view.findByText('Part of this link was not applied')
  const box = notice.closest('[role="status"]') as HTMLElement
  // Rendered as text: the markup in the link is not turned into elements.
  expect(box.textContent).toContain('billing:<b>steal</b>')
  expect(box.querySelector('b')).toBeNull()
  expect(box.textContent).toContain('projects:write')
  // A reader can only pick what a reader holds.
  expect(permissionBox(view, 'projects:write')).toBeNull()
  expect(isChecked(view, 'projects:read')).toBe(true)
  api.restore()
})

test('a link asking for admin access is named before Create can be used', async () => {
  let submitted: Record<string, unknown> | undefined
  const api = mockCatalogue((body) => (submitted = body))
  const view = renderPage('admin', '/settings/keys/new?name=ci&access=full')
  const banner = await view.findByText('This link asks for high-risk access')
  const box = banner.closest('[role="alert"]') as HTMLElement
  expect(box.textContent).toContain('admin')
  expect(box.textContent).toContain('domains:delete')
  expect(box.textContent).toContain('projects:write')

  expect(createButton(view).getAttribute('aria-disabled')).toBe('true')
  fireEvent.click(createButton(view))
  await settle()
  expect(submitted).toBeUndefined()

  fireEvent.click(view.getByLabelText('I have reviewed this access'))
  expect(createButton(view).getAttribute('aria-disabled')).toBe('false')
  fireEvent.click(createButton(view))
  await waitFor(() => expect(submitted?.role_type).toBe('admin'))
  api.restore()
})

test('adding a write permission after confirming asks again', async () => {
  const api = mockCatalogue()
  const view = renderPage(
    'admin',
    '/settings/keys/new?name=ci&permissions=projects:write'
  )
  fireEvent.click(await view.findByLabelText('I have reviewed this access'))
  expect(createButton(view).getAttribute('aria-disabled')).toBe('false')
  fireEvent.click(view.getByRole('button', { name: /^Domains/ }))
  fireEvent.click(permissionBox(view, 'domains:delete')!)
  expect(createButton(view).getAttribute('aria-disabled')).toBe('true')
  api.restore()
})

test('creating clears the link from history and shows the key only on the page', async () => {
  const api = mockCatalogue()
  const view = renderPage(
    'admin',
    '/settings/keys/new?name=ci-runner-1&access=reader&expires_in=7d'
  )
  await view.findByLabelText('Name')
  expect(view.getByTestId('location').textContent).toContain('?name=')
  fireEvent.click(await readyToCreate(view))

  const secret = (await view.findByLabelText(
    'Your API key'
  )) as HTMLInputElement
  expect(secret.value).toBe('tk_example_secret')
  expect(
    view.getByText("You won't see this key again once you leave this page.")
  ).toBeTruthy()
  await waitFor(() =>
    expect(view.getByTestId('location').textContent).toBe('/settings/keys/new')
  )
  expect(view.getByTestId('location').textContent).not.toContain(
    'tk_example_secret'
  )
  // The key is still on screen after the query is gone.
  expect((view.getByLabelText('Your API key') as HTMLInputElement).value).toBe(
    'tk_example_secret'
  )
  api.restore()
})

test('a new key defaults to the 90-day expiry the server applies', async () => {
  let created: Record<string, unknown> | null = null
  const api = mockCatalogue((body) => {
    created = body
  })
  const view = renderPage('admin', '/settings/keys/new?name=ci&access=reader')
  await view.findByLabelText('Name')
  expect(
    view.getByRole('combobox', { name: 'Expires in' }).textContent
  ).toContain('90 days')
  const before = Date.now()
  fireEvent.click(await readyToCreate(view))
  await view.findByLabelText('Your API key')

  const days =
    (new Date(created!.expires_at as string).getTime() - before) / 86_400_000
  expect(Math.round(days)).toBe(90)
  // No networks typed: the field is left out, so the key works anywhere.
  expect(created).not.toHaveProperty('allowed_cidrs')
  api.restore()
})

test('allowed networks are sent as a list and shown on the created key', async () => {
  let created: Record<string, unknown> | null = null
  const api = mockCatalogue((body) => {
    created = body
  })
  const view = renderPage('admin', '/settings/keys/new?name=ci&access=reader')
  await view.findByLabelText('Name')
  await act(async () => {
    fireEvent.change(view.getByLabelText('Allowed networks'), {
      target: { value: '203.0.113.0/24\n2001:db8::/32' },
    })
  })
  fireEvent.click(createButton(view))
  await view.findByLabelText('Your API key')

  expect(created!.allowed_cidrs).toEqual(['203.0.113.0/24', '2001:db8::/32'])
  expect(view.getByText('203.0.113.0/24, 2001:db8::/32')).toBeTruthy()
  api.restore()
})

test('a network that is not an address or CIDR blocks Create and says which', async () => {
  let created = false
  const api = mockCatalogue(() => {
    created = true
  })
  const view = renderPage('admin', '/settings/keys/new?name=ci&access=reader')
  await view.findByLabelText('Name')
  await act(async () => {
    fireEvent.change(view.getByLabelText('Allowed networks'), {
      target: { value: 'the-office' },
    })
  })

  expect(view.getByRole('alert').textContent).toBe(
    'Not an IP address or CIDR: the-office'
  )
  expect(createButton(view).getAttribute('aria-disabled')).toBe('true')
  expect(view.getByText('Fix the allowed networks')).toBeTruthy()
  fireEvent.click(createButton(view))
  await settle()
  expect(created).toBe(false)
  api.restore()
})

for (const entry of [
  `/settings/keys/new?name=x&permissions=${'projects:read,'.repeat(1000)}`,
  '/settings/keys/new?name=%E0%A4%A&scope=%ZZ&access=%',
]) {
  test(`a malformed or oversized link opens the empty form: ${entry.slice(0, 50)}`, async () => {
    const api = mockCatalogue()
    const view = renderPage('admin', entry)
    expect(
      await view.findByText('Part of this link was not applied')
    ).toBeTruthy()
    expect(createButton(view)).toBeTruthy()
    expect(view.getByTestId('permission-summary').textContent).toContain(
      '0 of 5 selected'
    )
    api.restore()
  })
}

test('a role above the user is not selectable, with the reason', async () => {
  const api = mockCatalogue()
  const view = renderPage('user', '/settings/keys/new')
  const admin = await view.findByRole('radio', { name: /^admin/ })
  expect(admin.getAttribute('aria-disabled')).toBe('true')
  expect(admin.textContent).toContain('above your own role')
  fireEvent.click(admin)
  expect(admin.getAttribute('aria-checked')).toBe('false')
  expect(view.getByTestId('permission-summary').textContent).toContain(
    '1 above your role hidden'
  )
  api.restore()
})

test('Copy link copies the current configuration, without the empty name', async () => {
  const copied: string[] = []
  Object.defineProperty(navigator, 'clipboard', {
    value: { writeText: async (text: string) => void copied.push(text) },
    configurable: true,
  })
  const api = mockCatalogue()
  const view = renderPage('admin', '/settings/keys/new?access=reader')
  await view.findByLabelText('Name')
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Copy link' }))
  })
  await waitFor(() => expect(copied).toHaveLength(1))
  expect(copied[0]).toEndWith(
    '/settings/keys/new?expires_in=90d&scope=account&access=reader'
  )
  api.restore()
})

test('Copy link keeps the allowed networks, and the link fills them back in', async () => {
  const copied: string[] = []
  Object.defineProperty(navigator, 'clipboard', {
    value: { writeText: async (text: string) => void copied.push(text) },
    configurable: true,
  })
  const api = mockCatalogue()
  const view = renderPage('admin', '/settings/keys/new?access=reader')
  await view.findByLabelText('Name')
  fireEvent.change(view.getByLabelText('Allowed networks'), {
    target: { value: '203.0.113.0/24' },
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Copy link' }))
  })
  await waitFor(() => expect(copied).toHaveLength(1))
  expect(copied[0]).toEndWith('&networks=203.0.113.0%2F24')
  view.unmount()

  const reopened = renderPage(
    'admin',
    copied[0].slice(copied[0].indexOf('/settings/'))
  )
  const field = (await reopened.findByLabelText(
    'Allowed networks'
  )) as HTMLTextAreaElement
  expect(field.value).toBe('203.0.113.0/24')
  api.restore()
})

test('a link with an invalid network blocks Create until the list is fixed or cleared', async () => {
  let created: Record<string, unknown> | null = null
  const api = mockCatalogue((body) => {
    created = body
  })
  const view = renderPage(
    'admin',
    '/settings/keys/new?name=ci&access=reader&networks=203.0.113.0%2F24,office'
  )
  const field = (await view.findByLabelText(
    'Allowed networks'
  )) as HTMLTextAreaElement
  // The link's list is in the field, not dropped for an unrestricted key.
  expect(field.value).toBe('203.0.113.0/24\noffice')
  expect(createButton(view).getAttribute('aria-disabled')).toBe('true')
  fireEvent.click(createButton(view))
  await settle()
  expect(created).toBeNull()

  await act(async () => {
    fireEvent.change(field, { target: { value: '203.0.113.0/24' } })
  })
  expect(createButton(view).getAttribute('aria-disabled')).toBe('false')
  await act(async () => {
    fireEvent.click(createButton(view))
  })
  await waitFor(() => expect(created).not.toBeNull())
  // Assigned in the mock's callback, which the compiler cannot see: without
  // the annotation it narrows `created` to the `null` it started as.
  const sent = created as Record<string, unknown> | null
  expect(sent?.['allowed_cidrs']).toEqual(['203.0.113.0/24'])
  api.restore()
})

test('Copy link is disabled with the reason while a custom date is chosen', async () => {
  const api = mockCatalogue()
  const view = renderPage('admin', '/settings/keys/new?access=reader')
  await view.findByLabelText('Name')
  const copy = view.getByRole('button', { name: 'Copy link' })
  expect(copy.hasAttribute('disabled')).toBe(false)

  await act(async () => {
    fireEvent.keyDown(view.getByRole('combobox', { name: 'Expires in' }), {
      key: 'ArrowDown',
    })
  })
  await act(async () => {
    fireEvent.click(await view.findByRole('option', { name: 'Custom date' }))
  })
  // A link cannot carry the date, so it is not copied as another expiry.
  expect(
    view.getByRole('button', { name: 'Copy link' }).hasAttribute('disabled')
  ).toBe(true)
  expect(view.getByText('Links carry a preset expiry, not a date')).toBeTruthy()
  api.restore()
})

for (const environmentId of [null, 9]) {
  test(`creates a project key with environment ${environmentId} and returns to the setup that asked`, async () => {
    let submitted: Record<string, unknown> | undefined
    const api = mockCatalogue((body) => (submitted = body))
    try {
      const view = renderPage(
        'admin',
        '/settings/keys/new?name=ci-key&access=user&scope=project:7' +
          (environmentId ? `&environment=${environmentId}` : '') +
          '&returnTo=/setup/ai'
      )
      // `user` includes write and delete permissions, so the link is confirmed.
      fireEvent.click(await view.findByLabelText('I have reviewed this access'))
      fireEvent.click(createButton(view))
      await waitFor(() => expect(submitted?.project_id).toBe(7))
      expect(submitted?.environment_id).toBe(environmentId)
      expect(submitted?.role_type).toBe('user')
      expect(submitted?.permissions).toBeUndefined()
      await view.findByLabelText('Your API key')
      fireEvent.click(
        view.getByRole('button', { name: 'Continue harness setup' })
      )
      expect(view.getByTestId('location').textContent).toBe('/setup/ai')
    } finally {
      api.restore()
    }
  })
}

test('the result shows what the server created, not later form edits', async () => {
  let respond: (() => void) | undefined
  const api = mockApi({
    'GET /api-keys/permissions': () => jsonResponse(CATALOGUE),
    'GET /api-keys/limits': () => jsonResponse(NO_LIMITS),
    'GET /projects': () =>
      jsonResponse({
        projects: [{ id: 7, name: 'App', slug: 'app' }],
        total: 1,
      }),
    'POST /api-keys': async (request) => {
      const body = await request.json()
      await new Promise<void>((resolve) => (respond = resolve))
      return jsonResponse({
        ...body,
        id: 42,
        api_key: 'tk_example_secret',
        key_prefix: 'tk_example',
        created_at: '2026-01-01T00:00:00Z',
      })
    },
  })
  try {
    const view = renderPage('admin', '/settings/keys/new?name=ci&access=reader')
    await view.findByLabelText('Name')
    fireEvent.click(await readyToCreate(view))
    await waitFor(() => expect(respond).toBeDefined())
    fireEvent.change(view.getByLabelText('Name'), {
      target: { value: 'renamed-while-pending' },
    })
    respond!()
    await view.findByLabelText('Your API key')
    expect(view.getByText('ci')).toBeTruthy()
    expect(view.getByText('Account-wide')).toBeTruthy()
    expect(view.queryByText('renamed-while-pending')).toBeNull()
  } finally {
    api.restore()
  }
})

test('verifying a sensitive action retries the create once, without a second submit', async () => {
  let creates = 0
  const api = mockApi({
    'GET /api-keys/permissions': () => jsonResponse(CATALOGUE),
    'GET /api-keys/limits': () => jsonResponse(NO_LIMITS),
    'POST /api-keys': async (request) => {
      creates += 1
      if (creates === 1) {
        return jsonResponse(
          {
            title: 'Verification required',
            status: 403,
            detail: 'Verify this sensitive action',
            error_code: 'STEP_UP_REQUIRED',
          },
          403
        )
      }
      const body = (await request.json()) as Record<string, unknown>
      return jsonResponse({
        ...body,
        id: 42,
        api_key: 'tk_example_secret',
        key_prefix: 'tk_example',
        created_at: '2026-01-01T00:00:00Z',
      })
    },
    'POST /auth/step-up': () => jsonResponse({ verified: true }),
  })
  const view = renderPage(
    'admin',
    '/settings/keys/new?name=ci-runner-1&access=reader&expires_in=7d'
  )
  await view.findByLabelText('Name')
  await act(async () => {
    fireEvent.click(await readyToCreate(view))
  })
  const code = await view.findByLabelText('TOTP or recovery code')
  fireEvent.change(code, { target: { value: '123456' } })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Verify and continue' }))
  })

  expect(await view.findByLabelText('Your API key')).toBeTruthy()
  await settle()
  // The first attempt and the retry after verification; the dialog's submit
  // does not reach the create form as a third.
  expect(creates).toBe(2)
  api.restore()
})

test('the longest lifetime allowed stays a choice after picking a shorter one', async () => {
  let submitted: Record<string, unknown> | undefined
  const api = mockApi({
    'GET /api-keys/permissions': () => jsonResponse(CATALOGUE),
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'GET /api-keys/limits': () =>
      jsonResponse({
        max_lifetime_days: 45,
        require_expiry: false,
        unused_warning_days: 90,
      }),
    'POST /api-keys': async (request) => {
      submitted = (await request.json()) as Record<string, unknown>
      return jsonResponse({
        ...submitted,
        id: 42,
        api_key: 'tk_example_secret',
        key_prefix: 'tk_example',
        created_at: '2026-01-01T00:00:00Z',
      })
    },
  })
  const view = renderPage(
    'admin',
    '/settings/keys/new?name=ci-runner-1&access=reader'
  )
  await view.findByLabelText('Name')
  const select = () => view.getByRole('combobox', { name: 'Expires in' })
  // The form starts on 90 days, which this server does not allow.
  await waitFor(() =>
    expect(select().textContent).toContain('45 days (longest allowed)')
  )
  const choose = async (name: string) => {
    await act(async () => {
      fireEvent.keyDown(select(), { key: 'ArrowDown' })
    })
    await act(async () => {
      fireEvent.click(await view.findByRole('option', { name }))
    })
  }
  await choose('7 days')
  expect(select().textContent).toContain('7 days')

  // Without this the option was gone until the page was reloaded.
  await act(async () => {
    fireEvent.keyDown(select(), { key: 'ArrowDown' })
  })
  expect(view.queryByRole('option', { name: '1 year' })).toBeNull()
  await act(async () => {
    fireEvent.click(
      await view.findByRole('option', { name: '45 days (longest allowed)' })
    )
  })
  expect(select().textContent).toContain('45 days (longest allowed)')

  await act(async () => {
    fireEvent.click(createButton(view))
  })
  await waitFor(() => expect(submitted).toBeDefined())
  // The server picks the longest expiry it allows.
  expect(submitted?.expires_at).toBeUndefined()
  api.restore()
})

test('Create waits for the limits of the server', async () => {
  let answer: (() => void) | undefined
  let creates = 0
  const api = mockApi({
    'GET /api-keys/permissions': () => jsonResponse(CATALOGUE),
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'GET /api-keys/limits': async () => {
      await new Promise<void>((resolve) => (answer = resolve))
      return jsonResponse({ ...NO_LIMITS, max_lifetime_days: 45 })
    },
    'POST /api-keys': () => {
      creates += 1
      return jsonResponse({}, 500)
    },
  })
  try {
    const view = renderPage(
      'admin',
      '/settings/keys/new?name=ci-runner-1&access=reader'
    )
    await view.findByLabelText('Name')
    // Unread limits look like none: 90 days would be sent and refused.
    expect(createButton(view).getAttribute('aria-disabled')).toBe('true')
    expect(
      view.getByText('Checking the longest lifetime this server allows')
    ).toBeTruthy()
    fireEvent.click(createButton(view))
    await settle()
    expect(creates).toBe(0)

    await waitFor(() => expect(answer).toBeDefined())
    await act(async () => answer!())
    await readyToCreate(view)
    expect(
      view.getByRole('combobox', { name: 'Expires in' }).textContent
    ).toContain('45 days (longest allowed)')
  } finally {
    api.restore()
  }
})

test('the default lifetime is left to the server when its limits cannot be read', async () => {
  let created: Record<string, unknown> | undefined
  const api = mockApi({
    'GET /api-keys/permissions': () => jsonResponse(CATALOGUE),
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'GET /api-keys/limits': () => jsonResponse({ title: 'Failed' }, 500),
    'POST /api-keys': async (request) => {
      created = (await request.json()) as Record<string, unknown>
      return jsonResponse({
        ...created,
        id: 42,
        api_key: 'tk_example_secret',
        key_prefix: 'tk_example',
        created_at: '2026-01-01T00:00:00Z',
      })
    },
  })
  try {
    const view = renderPage('admin', '/settings/keys/new?name=ci&access=reader')
    await view.findByLabelText('Name')
    fireEvent.click(await readyToCreate(view))
    await view.findByLabelText('Your API key')
    expect(created).toBeDefined()
    expect(created).not.toHaveProperty('expires_at')
  } finally {
    api.restore()
  }
})
