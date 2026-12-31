// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import {
  onlineManager,
  QueryClient,
  QueryClientProvider,
} from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { toast } from 'sonner'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { announceMutationFailure } from '@/lib/mutation-error-toast'
import { AuthContext } from '@/contexts/AuthContext-shared'
import type { UserResponse } from '@/api/client/types.gen'
import { pluginAiToolsOptions } from '@/hooks/usePluginAiTools'
import { PluginAiTools } from './PluginAiTools'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'success').mockRestore()
  spyOn(toast, 'error').mockRestore()
})
const settings = {
  actor_id: '00000000-0000-4000-8000-000000000001',
  installation_revision: 'binary-one',
  enabled: false,
  tools: [
    {
      name: 'plugin.reports.list',
      access: 'read',
      description: 'List reports',
    },
    {
      name: 'plugin.reports.create',
      access: 'write',
      description: 'Create a report',
    },
  ],
}
const trigger = { name: /AI access/ }
function mount(
  open = true,
  role = 'admin',
  defaultOpen = false,
  connectUrl?: string
) {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: {
        retry: false,
        onError: (error, _variables, _result, context) =>
          announceMutationFailure(
            error as { title?: string; detail?: string },
            context
          ),
      },
    },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: { role } as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter>
          <PluginAiTools
            name="reports"
            openForLink={defaultOpen ? 'entry' : null}
            connectUrl={connectUrl}
          />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  if (open) fireEvent.click(view.getByRole('button', trigger))
  return view
}

test('keeps an always-visible compact entry point without opening optional settings', async () => {
  mockApi({ 'GET /x/plugins/reports/ai-tools': () => jsonResponse(settings) })
  const view = mount(false)
  // The state is read off the control itself; the count is its tooltip.
  expect(await view.findByText('Off')).toBeTruthy()
  expect(view.getByRole('button', trigger).getAttribute('title')).toBe(
    'AI chat and agents connected through Temps cannot use the 2 tools of this plugin'
  )
  expect(view.queryByRole('dialog')).toBeNull()
  expect(view.queryByRole('checkbox')).toBeNull()
  fireEvent.click(view.getByRole('button', trigger))
  expect(await view.findByRole('dialog')).toBeTruthy()
  expect(view.getByText('List reports')).toBeTruthy()
})

test('says when access is on, and how many tools that covers', async () => {
  mockApi({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ ...settings, enabled: true, tools: [settings.tools[0]] }),
  })
  const view = mount(false)
  expect(await view.findByText('On')).toBeTruthy()
  expect(view.getByRole('button', trigger).getAttribute('title')).toBe(
    'AI chat and agents connected through Temps can use 1 tool of this plugin'
  )
})

test('a failed read is shown on the control, not as an empty plugin', async () => {
  mockApi({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ title: 'Unavailable' }, 503),
  })
  const view = mount(false)
  expect(await view.findByText('Unavailable')).toBeTruthy()
  expect(view.queryByText('No tools')).toBeNull()
})

test('a link to the setting opens the access dialog at once', async () => {
  mockApi({ 'GET /x/plugins/reports/ai-tools': () => jsonResponse(settings) })
  const view = mount(false, 'admin', true)
  expect(await view.findByRole('dialog')).toBeTruthy()
  expect(await view.findByText('List reports')).toBeTruthy()
})

test('keeps the empty state discoverable before opening settings', async () => {
  mockApi({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ ...settings, tools: [] }),
  })
  const view = mount(false)
  expect(await view.findByText('No tools')).toBeTruthy()
  expect(view.getByRole('button', trigger).getAttribute('title')).toBe(
    'This plugin declares no AI tools'
  )
  expect(view.getByRole('button', trigger)).toBeTruthy()
})

test('lists read/write tools and saves consent with actor identity and success feedback', async () => {
  const success = spyOn(toast, 'success').mockImplementation(() => 'id')
  let submitted: unknown
  mockApi({
    'GET /x/plugins/reports/ai-tools': () => jsonResponse(settings),
    'PUT /x/plugins/reports/ai-tools': async (request) => {
      submitted = await request.json()
      return jsonResponse({ ...settings, enabled: true })
    },
  })
  const view = mount()
  expect(await view.findByText('List reports')).toBeTruthy()
  expect(view.getByText('write')).toBeTruthy()
  const toggle = view.getByRole('checkbox', {
    name: 'Allow AI to use these tools',
  })
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  // Consent that takes effect with Save is a checkbox, never a switch, which
  // would look like it had already taken effect.
  expect(view.queryByRole('switch')).toBeNull()
  // What is said before consent promises no prompt: in its automatic mode
  // AI chat can run an ordinary write without asking.
  expect(
    view.getByText(/Write tools use the existing approval flow/)
  ).toBeTruthy()
  expect(view.queryByText(/ask for approval first/)).toBeNull()
  fireEvent.click(toggle)
  expect(submitted).toBeUndefined()
  fireEvent.click(view.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(success).toHaveBeenCalledTimes(1))
  expect(submitted).toEqual({
    actor_id: settings.actor_id,
    installation_revision: settings.installation_revision,
    enabled: true,
  })
  expect(success).toHaveBeenCalledTimes(1)
})

test('always renders the AI tools section and empty state', async () => {
  mockApi({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ ...settings, tools: [] }),
  })
  const view = mount()
  expect(
    await view.findByText('This plugin declares no AI tools.')
  ).toBeTruthy()
  // Behind the open dialog, so it is found by its text and not its role.
  expect(view.getByText('AI access')).toBeTruthy()
  expect(view.getByRole('checkbox')).toBeTruthy()
})

test('failed toggle preserves consent and shows an error toast and retry guidance', async () => {
  const error = spyOn(toast, 'error').mockImplementation(() => 'id')
  mockApi({
    'GET /x/plugins/reports/ai-tools': () => jsonResponse(settings),
    'PUT /x/plugins/reports/ai-tools': () =>
      jsonResponse(
        { title: 'Conflict', detail: 'Plugin identity changed' },
        409
      ),
  })
  const view = mount()
  const toggle = await view.findByRole('checkbox')
  fireEvent.click(toggle)
  fireEvent.click(view.getByRole('button', { name: 'Save' }))
  expect(await view.findByRole('alert')).toBeTruthy()
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect(error).toHaveBeenCalledTimes(1)
})

test('failed reads show a retry instead of a misleading empty state', async () => {
  mockApi({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ title: 'Unavailable' }, 503),
  })
  const view = mount()
  expect(await view.findByRole('alert')).toBeTruthy()
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
  expect(view.queryByText('This plugin declares no AI tools.')).toBeNull()
})

test.each(['actor', 'binary'])(
  'reloads a replacement %s and requires a new consent choice after conflict',
  async (kind) => {
    const replacement = {
      ...settings,
      actor_id:
        kind === 'actor'
          ? '00000000-0000-4000-8000-000000000002'
          : settings.actor_id,
      installation_revision:
        kind === 'binary' ? 'binary-two' : settings.installation_revision,
    }
    let replaced = false
    const submitted: unknown[] = []
    mockApi({
      'GET /x/plugins/reports/ai-tools': () =>
        jsonResponse(replaced ? replacement : settings),
      'PUT /x/plugins/reports/ai-tools': async (request) => {
        submitted.push(await request.json())
        if (!replaced) {
          replaced = true
          return jsonResponse(
            { title: 'Conflict', detail: 'Plugin identity changed' },
            409
          )
        }
        return jsonResponse({ ...replacement, enabled: true })
      },
    })
    const view = mount()
    const toggle = await view.findByRole('checkbox')
    await waitFor(() =>
      expect(toggle.getAttribute('aria-checked')).toBe('false')
    )
    fireEvent.click(toggle)
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
    fireEvent.click(
      await view.findByRole('button', { name: 'Reload settings' })
    )
    await waitFor(() =>
      expect(toggle.getAttribute('aria-checked')).toBe('false')
    )
    expect(submitted).toEqual([
      {
        actor_id: settings.actor_id,
        installation_revision: settings.installation_revision,
        enabled: true,
      },
    ])
    expect(
      view.getByRole('button', { name: 'Save' }).hasAttribute('disabled')
    ).toBe(true)
    fireEvent.click(toggle)
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
    await waitFor(() =>
      expect(submitted).toEqual([
        {
          actor_id: settings.actor_id,
          installation_revision: settings.installation_revision,
          enabled: true,
        },
        {
          actor_id: replacement.actor_id,
          installation_revision: replacement.installation_revision,
          enabled: true,
        },
      ])
    )
  }
)

test('does not request or show admin consent settings for non-administrators', async () => {
  let requests = 0
  mockApi({
    'GET /x/plugins/reports/ai-tools': () => {
      requests++
      return jsonResponse(settings)
    },
  })
  const view = mount(false, 'user')
  await new Promise((resolve) => setTimeout(resolve, 10))
  expect(view.queryByRole('button', trigger)).toBeNull()
  expect(requests).toBe(0)
})

test('a change is saved at once when the browser reports no connection', async () => {
  const success = spyOn(toast, 'success').mockImplementation(() => 'id')
  let submitted: unknown
  mockApi({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ ...settings, enabled: true }),
    'PUT /x/plugins/reports/ai-tools': async (request) => {
      submitted = await request.json()
      return jsonResponse(settings)
    },
  })
  onlineManager.setOnline(false)
  try {
    const view = mount()
    // The instance answers all the same: it is on this machine.
    const allow = await view.findByRole('checkbox', {
      name: 'Allow AI to use these tools',
    })
    expect(allow.getAttribute('aria-checked')).toBe('true')
    fireEvent.click(allow)
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
    // Taking access away is not left waiting for the connection to return.
    await waitFor(() => expect(success).toHaveBeenCalledTimes(1))
    expect(submitted).toMatchObject({ enabled: false })
  } finally {
    onlineManager.setOnline(true)
  }
})

test('what changed while there was no connection is read when it returns', async () => {
  let enabled = false
  let reads = 0
  mockApi({
    'GET /x/plugins/reports/ai-tools': () => {
      reads++
      return jsonResponse({ ...settings, enabled })
    },
  })
  const view = mount()
  const allow = await view.findByRole('checkbox', {
    name: 'Allow AI to use these tools',
  })
  expect(allow.getAttribute('aria-checked')).toBe('false')
  try {
    onlineManager.setOnline(false)
    // Someone else allows it meanwhile.
    enabled = true
    onlineManager.setOnline(true)
    await waitFor(() => expect(allow.getAttribute('aria-checked')).toBe('true'))
    expect(reads).toBe(2)
  } finally {
    onlineManager.setOnline(true)
  }
})

test('a read that began before a save does not put back what the save replaced', async () => {
  const success = spyOn(toast, 'success').mockImplementation(() => 'id')
  let reads = 0
  let answer: (response: Response) => void = () => {}
  mockApi({
    'GET /x/plugins/reports/ai-tools': () => {
      reads++
      if (reads === 1) return jsonResponse(settings)
      // The read made when the connection returns is slow, and what it
      // brings was read before the save.
      return new Promise<Response>((resolve) => {
        answer = resolve
      })
    },
    'PUT /x/plugins/reports/ai-tools': () =>
      jsonResponse({ ...settings, enabled: true }),
  })
  const view = mount()
  const allow = await view.findByRole('checkbox', {
    name: 'Allow AI to use these tools',
  })
  try {
    onlineManager.setOnline(false)
    fireEvent.click(allow)
    onlineManager.setOnline(true)
    await waitFor(() => expect(reads).toBe(2))
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(success).toHaveBeenCalledTimes(1))
    answer(jsonResponse(settings))
    await new Promise((resolve) => setTimeout(resolve, 20))
    // Access is on, and both the dialog and the control still say so.
    expect(allow.getAttribute('aria-checked')).toBe('true')
    expect(
      view.getByRole('button', { ...trigger, hidden: true }).textContent
    ).toContain('On')
    expect(reads).toBe(2)
  } finally {
    onlineManager.setOnline(true)
  }
})

test('as a dialog alone it shows no control and reads nothing beside the page it is on', async () => {
  let reads = 0
  mockApi({
    'GET /x/plugins/reports/ai-tools': () => {
      reads++
      return jsonResponse(settings)
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  // The page it is on has read the setting already.
  await client.fetchQuery(pluginAiToolsOptions('reports'))
  const tree = (asked: string | null) => (
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: { role: 'admin' } as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter>
          <PluginAiTools name="reports" dialogOnly openForLink={asked} />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  const view = render(tree(null))
  expect(view.queryByRole('button', trigger)).toBeNull()
  expect(view.queryByRole('dialog')).toBeNull()
  // The page opens it.
  view.rerender(tree('asked-1'))
  expect(await view.findByRole('dialog')).toBeTruthy()
  expect(view.getByText('List reports')).toBeTruthy()
  try {
    onlineManager.setOnline(false)
    onlineManager.setOnline(true)
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(reads).toBe(1)
  } finally {
    onlineManager.setOnline(true)
  }
})

test('says coding agents use the tools too, and leads to connecting one', async () => {
  mockApi({ 'GET /x/plugins/reports/ai-tools': () => jsonResponse(settings) })
  const view = mount(true, 'admin', false, '/connect/reports')
  const said = view.getByText(/coding agents connected through Temps/)
  // Turning it off does not reach an agent connected to the plugin itself.
  expect(said.textContent).toContain(
    'keeps access until its API key is deleted'
  )
  // A link: it can be opened in another tab, or its address copied.
  const connect = await view.findByRole('link', { name: 'Connect agent' })
  expect(connect.getAttribute('href')).toBe('/connect/reports')
  // Opened in another tab, this page and its dialog stay as they are.
  fireEvent.click(connect, { metaKey: true })
  fireEvent.click(connect, { ctrlKey: true })
  expect(view.getByRole('dialog')).toBeTruthy()
})

test('a choice that is not saved yet is not left behind for connecting an agent', async () => {
  mockApi({ 'GET /x/plugins/reports/ai-tools': () => jsonResponse(settings) })
  const view = mount(true, 'admin', false, '/connect/reports')
  await view.findByRole('link', { name: 'Connect agent' })
  const allow = view.getByRole('checkbox', {
    name: /Allow AI to use these tools/,
  })
  fireEvent.click(allow)
  // Nothing leads away while the choice is pending.
  expect(view.queryByRole('link', { name: 'Connect agent' })).toBeNull()
  const held = view.getByRole('button', {
    name: 'Connect agent',
  }) as HTMLButtonElement
  expect(held.disabled).toBe(true)
  expect(held.title).toBe('Save the change first')
  fireEvent.click(held)
  expect(view.getByRole('dialog')).toBeTruthy()
  // Put back as it was saved, nothing is pending.
  fireEvent.click(allow)
  expect(view.getByRole('link', { name: 'Connect agent' })).toBeTruthy()
})

test('a plugin without tools offers no agent to connect', async () => {
  mockApi({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ ...settings, tools: [] }),
  })
  const view = mount(true, 'admin', false, '/connect/reports')
  await view.findByText('This plugin declares no AI tools.')
  expect(view.queryByRole('link', { name: 'Connect agent' })).toBeNull()
  expect(view.queryByRole('button', { name: 'Connect agent' })).toBeNull()
})
