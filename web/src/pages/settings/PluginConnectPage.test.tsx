// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  within,
} from '@testing-library/react'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { PluginsContext } from '@/contexts/PluginsContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import type { PluginManifest } from '@/types/plugins'
import { PluginConnectPage } from './PluginConnectPage'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

const REPORTS: PluginManifest = {
  name: 'reports',
  display_name: 'Reports',
  version: '1.0.0',
  nav: [],
  requires_db: false,
  health_path: '/health',
}

/** Two that are loaded; the second has a name Temps uses for itself. */
const PLUGINS = [REPORTS, { ...REPORTS, name: 'temps', display_name: 'Temps' }]

const AI_TOOLS = {
  actor_id: '00000000-0000-4000-8000-000000000001',
  installation_revision: 'binary-one',
  enabled: true,
  tools: [
    { name: 'plugin.reports.list', access: 'read', description: 'List' },
    { name: 'plugin.reports.send', access: 'write', description: 'Send' },
    { name: 'plugin.reports.drop', access: 'write', description: 'Drop' },
  ],
}

/** What a plugin that serves MCP answers an app's first message with. */
const INITIALIZED = {
  jsonrpc: '2.0',
  id: 1,
  result: { protocolVersion: '2025-03-26', capabilities: { tools: {} } },
}

function Where() {
  const { pathname, hash } = useLocation()
  return <output data-testid="where">{`${pathname}${hash}`}</output>
}

function page(
  routes: Parameters<typeof mockApi>[0] = {},
  { role = 'admin', at = 'reports', loading = false } = {}
) {
  const api = mockApi({
    'GET /settings': () =>
      jsonResponse({
        external_url: 'https://temps.example.com',
        preview_domain: 'example.com',
        mcp_server: { enabled: true },
      }),
    'GET /x/plugins/reports/ai-tools': () => jsonResponse(AI_TOOLS),
    'POST /x/reports/mcp': () => jsonResponse(INITIALIZED),
    ...routes,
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
        <PluginsContext.Provider
          value={{
            plugins: PLUGINS,
            isLoading: loading,
            platformNavEntries: [],
            settingsNavEntries: [],
            projectNavEntries: [],
            getPlugin: (name) => PLUGINS.find((plugin) => plugin.name === name),
          }}
        >
          <BreadcrumbProvider>
            <MemoryRouter initialEntries={[`/settings/plugins/${at}/connect`]}>
              <Routes>
                <Route
                  path="/settings/plugins/:name/connect"
                  element={<PluginConnectPage />}
                />
              </Routes>
              <Where />
            </MemoryRouter>
          </BreadcrumbProvider>
        </PluginsContext.Provider>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  return api
}

const prompt = async () =>
  (await screen.findByTestId('connect-agent-prompt')).textContent ?? ''
const chosen = (name: string) =>
  screen.getByRole('radio', { name }).getAttribute('aria-checked')

test('names the plugin and starts on its own tools, with the prompt whole', async () => {
  page()
  expect(
    screen.getByRole('heading', { name: 'Connect an agent to Reports' })
  ).toBeTruthy()
  expect(await prompt()).toContain('--plugin reports')
  expect(chosen('Act on its own')).toBe('true')
  // What looking only would leave, from the plugin's own list.
  expect(screen.getByText(/1 of its 3 tools/)).toBeTruthy()
  expect(screen.getByTestId('connect-agent-prompt').className).not.toMatch(
    /max-h-/
  )
})

test('the choice waits for the tools it starts from', async () => {
  let answer: (response: Response) => void = () => {}
  page({
    'GET /x/plugins/reports/ai-tools': () =>
      new Promise<Response>((resolve) => {
        answer = resolve
      }),
  })
  expect(
    await screen.findByRole('status', { name: "Loading the plugin's tools" })
  ).toBeTruthy()
  expect(screen.queryByRole('radio')).toBeNull()
  // Nothing in it changes anything: the reader is not started on a key that can.
  answer(
    jsonResponse({
      ...AI_TOOLS,
      tools: AI_TOOLS.tools.filter((tool) => tool.access === 'read'),
    })
  )
  expect(await prompt()).not.toContain('--write')
  expect(chosen('Look only')).toBe('true')
})

test('a plugin that does not serve its own tools is not offered them', async () => {
  page({ 'POST /x/reports/mcp': () => jsonResponse({ title: 'No' }, 404) })
  expect(await prompt()).not.toContain('--plugin reports')
  expect(screen.queryByRole('radio', { name: 'Act on its own' })).toBeNull()
  expect(chosen('Look only')).toBe('true')
  // It answered, so nothing failed.
  expect(screen.queryByRole('button', { name: /retry/i })).toBeNull()
})

test('a plugin that could not be asked is asked again from here', async () => {
  let down = true
  page({
    'POST /x/reports/mcp': () =>
      down
        ? jsonResponse({ title: 'Bad gateway' }, 502)
        : jsonResponse(INITIALIZED),
  })
  // Not known is not offered, and is not said to be a no either.
  expect(await prompt()).not.toContain('--plugin reports')
  expect(screen.queryByRole('radio', { name: 'Act on its own' })).toBeNull()
  down = false
  fireEvent.click(await screen.findByRole('button', { name: /retry/i }))
  expect(
    await screen.findByRole('radio', { name: 'Act on its own' })
  ).toBeTruthy()
  expect(chosen('Act on its own')).toBe('true')
  expect(await prompt()).toContain('--plugin reports')
  expect(screen.queryByRole('button', { name: /retry/i })).toBeNull()
})

test('the choice waits for the plugin to say whether it serves its tools', async () => {
  let answer: (response: Response) => void = () => {}
  page({
    'POST /x/reports/mcp': () =>
      new Promise<Response>((resolve) => {
        answer = resolve
      }),
  })
  expect(
    await screen.findByRole('status', { name: "Loading the plugin's tools" })
  ).toBeTruthy()
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(screen.queryByRole('radio')).toBeNull()
  answer(jsonResponse(INITIALIZED))
  expect(await prompt()).toContain('--plugin reports')
})

test('a plugin with a name Temps uses for itself is not asked, and is told why', async () => {
  const api = page({}, { at: 'temps', role: 'user' })
  expect(await prompt()).toContain('plugin.temps --help')
  expect(screen.getByText(/has no connection of its own/)).toBeTruthy()
  expect(screen.queryByRole('radio', { name: 'Act on its own' })).toBeNull()
  expect(api.called('POST', '/x/temps/mcp')).toBe(false)
})

test('someone who is not an administrator is not asked for the tools', async () => {
  let asked = 0
  page(
    {
      'GET /x/plugins/reports/ai-tools': () => {
        asked++
        return jsonResponse(AI_TOOLS)
      },
    },
    { role: 'user' }
  )
  expect(await prompt()).toContain('--plugin reports')
  expect(screen.queryByText(/of its 3 tools/)).toBeNull()
  expect(asked).toBe(0)
})

test('AI access that is off leads to where it is allowed', async () => {
  page({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ ...AI_TOOLS, enabled: false }),
  })
  await prompt()
  // The plugin's own endpoint does not need it.
  expect(screen.queryByText('AI access is off for this plugin')).toBeNull()
  fireEvent.click(screen.getByRole('radio', { name: 'Look only' }))
  const off = screen.getByText('AI access is off for this plugin')
  const alert = off.closest('[role="alert"]') as HTMLElement
  fireEvent.click(within(alert).getByRole('link', { name: 'AI access' }))
  expect(screen.getByTestId('where').textContent).toBe(
    '/plugins/reports#setting-plugin-ai-tools'
  )
})

test('AI access that could not be read is said, and read again from here', async () => {
  let broken = true
  page({
    'GET /x/plugins/reports/ai-tools': async () => {
      if (broken) return jsonResponse({ title: 'Broken' }, 500)
      // As a server answers: after the page has shown that it asks again.
      await new Promise((resolve) => setTimeout(resolve, 30))
      return jsonResponse({ ...AI_TOOLS, enabled: false })
    },
  })
  // Not known is not allowed, and is no reason to withhold the prompt.
  expect(await prompt()).toContain('--plugin reports')
  fireEvent.click(screen.getByRole('radio', { name: 'Look only' }))
  const retry = await screen.findByRole('button', { name: /retry/i })
  broken = false
  fireEvent.click(retry)
  expect(
    await screen.findByText('AI access is off for this plugin')
  ).toBeTruthy()
  expect(screen.queryByRole('button', { name: /retry/i })).toBeNull()
  // Asking again left the choice where the reader put it.
  expect(chosen('Look only')).toBe('true')
})

test('a plugin that is not loaded gets no prompt', async () => {
  page({}, { at: 'missing' })
  expect(await screen.findByText("Plugin isn't loaded")).toBeTruthy()
  expect(screen.queryByTestId('connect-agent-prompt')).toBeNull()
  expect(
    screen.getByRole('link', { name: 'Manage plugins' }).getAttribute('href')
  ).toBe('/settings/plugins')
})

test('nothing is said about a plugin while the list of plugins loads', async () => {
  page({}, { at: 'missing', loading: true })
  expect(screen.getByRole('status', { name: 'Loading plugin' })).toBeTruthy()
  expect(screen.queryByText("Plugin isn't loaded")).toBeNull()
})
