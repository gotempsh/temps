// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import type { ReactNode } from 'react'
import { MemoryRouter } from 'react-router'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import {
  ConnectAgentPanel,
  type ConnectWay,
  type PluginToolCounts,
} from './ConnectAgentPanel'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

type Props = {
  plugin?: string
  servesMcp?: boolean
  tools?: PluginToolCounts
  whole?: boolean
  chosen?: ConnectWay | null
  onChoose?: (way: ConnectWay) => void
  aiAccessOff?: ReactNode
}

function mount(props: Props = {}, { enabled = true, role = 'admin' } = {}) {
  const written: unknown[] = []
  mockApi({
    'GET /settings': () =>
      jsonResponse({
        external_url: 'https://temps.example.com',
        preview_domain: 'example.com',
        mcp_server: { enabled },
      }),
    'PUT /settings': async (request: Request) => {
      written.push(await request.json())
      return jsonResponse({})
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const tree = (shown: Props) => (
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
          <ConnectAgentPanel {...shown} />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  const view = render(tree(props))
  // The same panel with what was read since.
  return Object.assign(written, {
    shown: (next: Props) => view.rerender(tree(next)),
  })
}
const text = async () =>
  (await screen.findByTestId('connect-agent-prompt')).textContent ?? ''

const choice = (name: string) => screen.getByRole('radio', { name })
const chosen = (name: string) => choice(name).getAttribute('aria-checked')

test('a plugin that serves its own tools starts on them, at the public address', async () => {
  mount({ plugin: 'reports', servesMcp: true })
  expect(await text()).toContain('Instance: https://temps.example.com')
  expect(chosen('Act on its own')).toBe('true')
  expect(await text()).toContain('--plugin reports')
  expect(await text()).toContain('--write')
})

test('one choice says what the agent may do, and how it connects follows', async () => {
  mount({ plugin: 'reports', servesMcp: true })
  await text()
  fireEvent.click(choice('Ask before each change'))
  expect(await text()).toContain('--write')
  expect(await text()).not.toContain('--plugin reports')
  expect(await text()).toContain('wait for my yes before you call')
  fireEvent.click(choice('Look only'))
  expect(await text()).not.toContain('--write')
  expect(await text()).not.toContain('--plugin reports')
  fireEvent.click(choice('Act on its own'))
  expect(await text()).toContain('change things at once')
})

test('a plugin that does not serve its own tools is not offered them', async () => {
  mount({ plugin: 'reports' })
  expect(await text()).toContain('plugin.reports --help')
  expect(screen.queryByRole('radio', { name: 'Act on its own' })).toBeNull()
  expect(chosen('Look only')).toBe('true')
  expect(
    screen.queryByRole('radio', { name: 'Read with its tools' })
  ).toBeNull()
  // Its name is not why, so nothing is said about the name.
  expect(screen.queryByText(/has no connection of its own/)).toBeNull()
})

test('Temps as a whole starts on looking, and has no tools to act with directly', async () => {
  mount()
  expect(await text()).not.toContain('--write')
  expect(chosen('Look only')).toBe('true')
  expect(screen.queryByRole('radio', { name: 'Act on its own' })).toBeNull()
  expect(
    screen.queryByRole('radio', { name: 'Read with its tools' })
  ).toBeNull()
  fireEvent.click(choice('Ask before each change'))
  expect(await text()).toContain('--write')
})

test('looking only says how many of the tools it leaves', async () => {
  mount({ plugin: 'reports', servesMcp: true, tools: { read: 5, write: 11 } })
  await text()
  expect(screen.getByText(/5 of its 16 tools/)).toBeTruthy()
  // Tools that change something are what the direct choice is for.
  expect(chosen('Act on its own')).toBe('true')
  cleanup()
  restoreAllMockApis()
  mount({ plugin: 'reports', servesMcp: true, tools: { read: 0, write: 2 } })
  await text()
  expect(screen.getByText(/no tool that only reads/)).toBeTruthy()
})

test('a plugin with nothing that changes starts on looking', async () => {
  mount({ plugin: 'reports', servesMcp: true, tools: { read: 3, write: 0 } })
  expect(await text()).not.toContain('--write')
  expect(chosen('Look only')).toBe('true')
  expect(screen.getByText(/Every tool of this plugin only reads/)).toBeTruthy()
})

test('until the reader chooses, the start follows what is read of the plugin', async () => {
  const panel = mount({ plugin: 'reports', servesMcp: true })
  expect(await text()).toContain('--plugin reports')
  panel.shown({
    plugin: 'reports',
    servesMcp: true,
    tools: { read: 3, write: 0 },
  })
  // What is selected and what is said of the plugin agree.
  expect(screen.getByText(/Every tool of this plugin only reads/)).toBeTruthy()
  expect(chosen('Look only')).toBe('true')
  expect(await text()).not.toContain('--write')
})

test('a choice the reader made stays, whatever is read or answered later', async () => {
  // The plugin could not be asked yet, so its own tools are not offered.
  const panel = mount({ plugin: 'reports' })
  await text()
  fireEvent.click(choice('Ask before each change'))
  // It answers, and has tools that change something.
  panel.shown({
    plugin: 'reports',
    servesMcp: true,
    tools: { read: 1, write: 2 },
  })
  expect(choice('Act on its own')).toBeTruthy()
  expect(chosen('Ask before each change')).toBe('true')
  expect(await text()).not.toContain('--plugin reports')
  expect(await text()).toContain('wait for my yes before you call')
})

test('pressing the choice that is selected already is choosing it', async () => {
  const read = { plugin: 'reports', servesMcp: true }
  const panel = mount({ ...read, tools: { read: 3, write: 0 } })
  await text()
  expect(chosen('Look only')).toBe('true')
  // The list reports nothing for it: the selection does not change.
  fireEvent.click(choice('Look only'))
  // The plugin gained a tool that changes something, read while the page is open.
  panel.shown({ ...read, tools: { read: 3, write: 1 } })
  expect(chosen('Look only')).toBe('true')
  expect(await text()).not.toContain('--write')
  expect(await text()).not.toContain('--plugin reports')
})

test('pressing another choice selects that one, not the one it replaced', async () => {
  const read = { plugin: 'reports', servesMcp: true }
  const panel = mount({ ...read, tools: { read: 3, write: 0 } })
  await text()
  fireEvent.click(choice('Ask before each change'))
  expect(chosen('Ask before each change')).toBe('true')
  panel.shown({ ...read, tools: { read: 3, write: 1 } })
  expect(chosen('Ask before each change')).toBe('true')
})

test('a page that keeps the choice is told of it, and its word is what shows', async () => {
  const read = { plugin: 'reports', servesMcp: true }
  const told: string[] = []
  const onChoose = (way: ConnectWay) => told.push(way)
  // Nothing chosen yet: the panel starts where it would by itself.
  const panel = mount({ ...read, chosen: null, onChoose })
  await text()
  expect(chosen('Act on its own')).toBe('true')
  fireEvent.click(choice('Look only'))
  expect(told[told.length - 1]).toBe('look')
  // The page has not taken it up, so nothing moved.
  expect(chosen('Act on its own')).toBe('true')
  panel.shown({ ...read, chosen: 'look', onChoose })
  expect(chosen('Look only')).toBe('true')
  expect(await text()).not.toContain('--write')
  // A choice the page kept that is no longer offered gives way to the start.
  panel.shown({ plugin: 'reports', servesMcp: false, chosen: 'own', onChoose })
  expect(chosen('Look only')).toBe('true')
})

test('its own tools are offered with a key that only reads, too', async () => {
  mount({ plugin: 'reports', servesMcp: true }, { enabled: false })
  await text()
  fireEvent.click(choice('Read with its tools'))
  expect(await text()).toContain('--plugin reports')
  expect(await text()).not.toContain('--write')
  expect(await text()).toContain('can only read projects')
  // Nothing of Temps's own server is needed for it.
  expect(screen.queryByText('The MCP server is off')).toBeNull()
})

test('a server that is off is turned on from here', async () => {
  const written = mount(
    { plugin: 'reports', servesMcp: true },
    { enabled: false }
  )
  await text()
  // The plugin's own endpoint does not need it.
  expect(screen.queryByText('The MCP server is off')).toBeNull()
  fireEvent.click(choice('Look only'))
  expect(await screen.findByText('The MCP server is off')).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: 'Turn on' }))
  await waitFor(() => expect(written).toHaveLength(1))
  expect(written[0]).toMatchObject({ mcp_server: { enabled: true } })
})

test('AI access that is off is said for the choices that need it', async () => {
  mount({ plugin: 'reports', servesMcp: true, aiAccessOff: 'allow it' })
  await text()
  expect(screen.queryByText('AI access is off for this plugin')).toBeNull()
  for (const through of ['Ask before each change', 'Look only']) {
    fireEvent.click(choice(through))
    expect(screen.getByText('AI access is off for this plugin')).toBeTruthy()
  }
  fireEvent.click(choice('Act on its own'))
  expect(screen.queryByText('AI access is off for this plugin')).toBeNull()
})

test('someone who cannot read settings gets a prompt all the same', async () => {
  mount(
    { plugin: 'reports', servesMcp: true },
    { role: 'user', enabled: false }
  )
  await text()
  fireEvent.click(choice('Look only'))
  expect(await text()).toContain('plugin.reports --help')
  expect(screen.queryByText('The MCP server is off')).toBeNull()
})

test('a role that cannot create a key is told so, and gets nothing to copy', async () => {
  mount({ plugin: 'reports', servesMcp: true }, { role: 'reader' })
  await text()
  expect(screen.getByText('Your role cannot create API keys')).toBeTruthy()
  const copy = screen.getByRole('button', { name: 'Copy prompt' })
  expect((copy as HTMLButtonElement).disabled).toBe(true)
  cleanup()
  restoreAllMockApis()
  mount({ plugin: 'reports', servesMcp: true }, { role: 'user' })
  await text()
  expect(screen.queryByText('Your role cannot create API keys')).toBeNull()
})

test('a platform administrator starts on looking, and is told why not more', async () => {
  mount({ plugin: 'reports', servesMcp: true }, { role: 'platform_admin' })
  await text()
  const copy = () =>
    screen.getByRole('button', { name: 'Copy prompt' }) as HTMLButtonElement
  expect(chosen('Look only')).toBe('true')
  expect(copy().disabled).toBe(false)
  for (const changing of ['Act on its own', 'Ask before each change']) {
    fireEvent.click(choice(changing))
    expect(copy().disabled).toBe(true)
    expect(screen.getByText('Your role cannot change projects')).toBeTruthy()
    fireEvent.click(choice('Look only'))
    expect(copy().disabled).toBe(false)
  }
  // The plugin's own tools stay within reach of this role.
  fireEvent.click(choice('Read with its tools'))
  expect(copy().disabled).toBe(false)
  expect(screen.queryByText('Your role cannot change projects')).toBeNull()
})

test('a plugin named temps offers no endpoint of its own, and says why', async () => {
  mount({ plugin: 'temps', servesMcp: true })
  expect(await text()).toContain('plugin.temps --help')
  expect(screen.queryByRole('radio', { name: 'Act on its own' })).toBeNull()
  expect(screen.getByText(/has no connection of its own/)).toBeTruthy()
})

test('the prompt is cut short in a card, and whole on a page of its own', async () => {
  mount({ plugin: 'reports', servesMcp: true })
  expect((await screen.findByTestId('connect-agent-prompt')).className).toMatch(
    /max-h-48/
  )
  cleanup()
  restoreAllMockApis()
  mount({ plugin: 'reports', servesMcp: true, whole: true })
  expect(
    (await screen.findByTestId('connect-agent-prompt')).className
  ).not.toMatch(/max-h-/)
})
