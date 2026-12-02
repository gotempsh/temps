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
import { ConnectAgentPanel } from './ConnectAgentPanel'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

function mount(
  props: {
    plugin?: string
    aiAccessOff?: ReactNode
    aiAccessUnread?: ReactNode
  } = {},
  { enabled = true, role = 'admin' } = {}
) {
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
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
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
          <ConnectAgentPanel {...props} />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  return written
}
const text = async () =>
  (await screen.findByTestId('connect-agent-prompt')).textContent ?? ''

test('starts read only, through Temps, at the public address', async () => {
  mount({ plugin: 'reports' })
  expect(await text()).toContain('Instance: https://temps.example.com')
  expect(await text()).not.toContain('--write')
  fireEvent.click(screen.getByRole('radio', { name: 'Read and write' }))
  expect(await text()).toContain('--write')
})

test('a plugin can be connected directly; the instance has no such choice', async () => {
  mount({ plugin: 'reports' })
  fireEvent.click(await screen.findByRole('radio', { name: 'Plugin endpoint' }))
  expect(await text()).toContain('--plugin reports')
  cleanup()
  restoreAllMockApis()
  mount()
  await text()
  expect(screen.queryByRole('radio', { name: 'Plugin endpoint' })).toBeNull()
})

test('a server that is off is turned on from here', async () => {
  const written = mount({ plugin: 'reports' }, { enabled: false })
  expect(await screen.findByText('The MCP server is off')).toBeTruthy()
  // The plugin's own endpoint does not need it.
  fireEvent.click(screen.getByRole('radio', { name: 'Plugin endpoint' }))
  expect(screen.queryByText('The MCP server is off')).toBeNull()
  fireEvent.click(screen.getByRole('radio', { name: 'Through Temps' }))
  fireEvent.click(screen.getByRole('button', { name: 'Turn on' }))
  await waitFor(() => expect(written).toHaveLength(1))
  expect(written[0]).toMatchObject({ mcp_server: { enabled: true } })
})

test('AI access that is off is said for the route that needs it', async () => {
  mount({ plugin: 'reports', aiAccessOff: 'allow it' })
  await text()
  expect(screen.getByText('AI access is off for this plugin')).toBeTruthy()
  fireEvent.click(screen.getByRole('radio', { name: 'Plugin endpoint' }))
  expect(screen.queryByText('AI access is off for this plugin')).toBeNull()
})

test('AI access that could not be read is said for the route that needs it', async () => {
  mount({ plugin: 'reports', aiAccessUnread: 'not read' })
  await text()
  expect(screen.getByText('not read')).toBeTruthy()
  fireEvent.click(screen.getByRole('radio', { name: 'Plugin endpoint' }))
  expect(screen.queryByText('not read')).toBeNull()
})

test('someone who cannot read settings gets a prompt all the same', async () => {
  mount({ plugin: 'reports' }, { role: 'user', enabled: false })
  expect(await text()).toContain('plugin.reports --help')
  expect(screen.queryByText('The MCP server is off')).toBeNull()
})

test('a role that cannot create a key is told so, and gets nothing to copy', async () => {
  mount({ plugin: 'reports' }, { role: 'reader' })
  await text()
  expect(screen.getByText('Your role cannot create API keys')).toBeTruthy()
  const copy = screen.getByRole('button', { name: 'Copy prompt' })
  expect((copy as HTMLButtonElement).disabled).toBe(true)
  cleanup()
  restoreAllMockApis()
  mount({ plugin: 'reports' }, { role: 'user' })
  await text()
  expect(screen.queryByText('Your role cannot create API keys')).toBeNull()
})

test('a platform administrator can connect read only, and is told why not more', async () => {
  mount({ plugin: 'reports' }, { role: 'platform_admin' })
  await text()
  const copy = () =>
    screen.getByRole('button', { name: 'Copy prompt' }) as HTMLButtonElement
  expect(copy().disabled).toBe(false)
  for (const route of ['Through Temps', 'Plugin endpoint']) {
    fireEvent.click(screen.getByRole('radio', { name: route }))
    fireEvent.click(screen.getByRole('radio', { name: 'Read and write' }))
    expect(copy().disabled).toBe(true)
    expect(screen.getByText('Your role cannot change projects')).toBeTruthy()
    fireEvent.click(screen.getByRole('radio', { name: 'Read only' }))
    expect(copy().disabled).toBe(false)
  }
})

test('a plugin named temps offers no endpoint of its own, and says why', async () => {
  mount({ plugin: 'temps' })
  expect(await text()).toContain('plugin.temps --help')
  expect(screen.queryByRole('radio', { name: 'Plugin endpoint' })).toBeNull()
  expect(screen.getByText(/has no connection of its own/)).toBeTruthy()
})
