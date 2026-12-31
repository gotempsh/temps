// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  onlineManager,
  QueryClient,
  QueryClientProvider,
  QueryObserver,
} from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/react'
import { Link, MemoryRouter, Route, Routes, useLocation } from 'react-router'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import {
  BreadcrumbProvider,
  useBreadcrumbs,
} from '@/contexts/BreadcrumbContext'
import { pluginAiToolsOptions } from '@/hooks/usePluginAiTools'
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

/** The trail the console's header shows, which every page shares. */
function Trail() {
  const { breadcrumbs } = useBreadcrumbs()
  return (
    <output data-testid="trail">
      {breadcrumbs.map((crumb) => crumb.label).join(' / ')}
    </output>
  )
}

const queries = () =>
  new QueryClient({ defaultOptions: { queries: { retry: false } } })

function page(
  routes: Parameters<typeof mockApi>[0] = {},
  { role = 'admin', at = 'reports', loading = false, client = queries() } = {}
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
  const tree = (plugins: PluginManifest[]) => (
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
        <PluginsContext.Provider
          value={{
            plugins,
            isLoading: loading,
            platformNavEntries: [],
            settingsNavEntries: [],
            projectNavEntries: [],
            getPlugin: (name) => plugins.find((plugin) => plugin.name === name),
          }}
        >
          <BreadcrumbProvider>
            <MemoryRouter initialEntries={[`/settings/plugins/${at}/connect`]}>
              <Routes>
                <Route
                  path="/settings/plugins/:name/connect"
                  element={<PluginConnectPage />}
                />
                {/* Anywhere else in the console. */}
                <Route path="*" element={null} />
              </Routes>
              <Where />
              <Trail />
              {/* As the console's own navigation leads from one to another. */}
              {plugins.map((plugin) => (
                <Link
                  key={plugin.name}
                  to={`/settings/plugins/${plugin.name}/connect`}
                >
                  {`Open ${plugin.display_name}`}
                </Link>
              ))}
            </MemoryRouter>
          </BreadcrumbProvider>
        </PluginsContext.Provider>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  const view = render(tree(PLUGINS))
  return Object.assign(api, {
    unmount: view.unmount,
    /** The plugins the console lists from now on. */
    list: (plugins: PluginManifest[]) => view.rerender(tree(plugins)),
  })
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

test('AI access that is off is allowed from here, and the choice made stays', async () => {
  let saved: unknown
  let reads = 0
  page({
    'GET /x/plugins/reports/ai-tools': () => {
      reads++
      return jsonResponse({ ...AI_TOOLS, enabled: false })
    },
    'PUT /x/plugins/reports/ai-tools': async (request) => {
      saved = await request.json()
      return jsonResponse(AI_TOOLS)
    },
  })
  await prompt()
  // The plugin's own endpoint does not need it.
  expect(screen.queryByText('AI access is off for this plugin')).toBeNull()
  expect(screen.queryByRole('dialog')).toBeNull()
  fireEvent.click(screen.getByRole('radio', { name: 'Look only' }))
  const off = screen.getByText('AI access is off for this plugin')
  const alert = off.closest('[role="alert"]') as HTMLElement
  fireEvent.click(within(alert).getByRole('button', { name: 'AI access' }))
  // Allowed in a dialog on this page: the reader is not sent to the
  // plugin's page, from where they would return to the starting choice.
  const dialog = await screen.findByRole('dialog')
  expect(screen.getByTestId('where').textContent).toBe(
    '/settings/plugins/reports/connect'
  )
  fireEvent.click(
    within(dialog).getByRole('checkbox', {
      name: 'Allow AI to use these tools',
    })
  )
  fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(saved).toMatchObject({ enabled: true }))
  await waitFor(() =>
    expect(screen.queryByText('AI access is off for this plugin')).toBeNull()
  )
  // Still only looking, and no agent acting on its own in the prompt.
  expect(
    screen
      .getByRole('radio', { name: 'Look only', hidden: true })
      .getAttribute('aria-checked')
  ).toBe('true')
  expect(await prompt()).not.toContain('--write')
  expect(await prompt()).not.toContain('--plugin reports')
  // The dialog shares the page's read of the setting: none of its own.
  expect(reads).toBe(1)
})

test('a choice made is kept while the list of plugins cannot be read', async () => {
  const api = page()
  expect(await prompt()).toContain('--write')
  expect(chosen('Act on its own')).toBe('true')
  fireEvent.click(screen.getByRole('radio', { name: 'Look only' }))
  expect(await prompt()).not.toContain('--write')
  // A read of the list that fails leaves the console with none for a while.
  api.list([])
  expect(screen.getByText("Plugin isn't loaded")).toBeTruthy()
  api.list(PLUGINS)
  // Listed again, the plugin is asked again and the page is back on what
  // the reader chose: not on an agent that acts on its own.
  expect(await screen.findByRole('radio', { name: 'Look only' })).toBeTruthy()
  expect(chosen('Look only')).toBe('true')
  expect(chosen('Act on its own')).toBe('false')
  expect(await prompt()).not.toContain('--write')
  expect(await prompt()).not.toContain('--plugin reports')
})

test('a choice made for one plugin is not carried to another', async () => {
  const OTHER = { ...REPORTS, name: 'ledger', display_name: 'Ledger' }
  const api = page({
    'GET /x/plugins/ledger/ai-tools': () => jsonResponse(AI_TOOLS),
    'POST /x/ledger/mcp': () => jsonResponse(INITIALIZED),
  })
  await prompt()
  fireEvent.click(screen.getByRole('radio', { name: 'Look only' }))
  api.list([...PLUGINS, OTHER])
  fireEvent.click(screen.getByRole('link', { name: 'Open Ledger' }))
  expect(await prompt()).toContain('--plugin ledger')
  expect(chosen('Act on its own')).toBe('true')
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
  // Said whatever is chosen: where the page starts depends on that read.
  expect(chosen('Act on its own')).toBe('true')
  expect(screen.getByText("This plugin's AI access unavailable")).toBeTruthy()
  fireEvent.click(screen.getByRole('radio', { name: 'Look only' }))
  const retry = await screen.findByRole('button', { name: /retry/i })
  broken = false
  fireEvent.click(retry)
  // Until the answer is in, the page says that it reads again.
  expect(
    await screen.findByRole('status', {
      name: "Reading the plugin's AI access again",
    })
  ).toBeTruthy()
  expect(
    await screen.findByText('AI access is off for this plugin')
  ).toBeTruthy()
  expect(
    screen.queryByRole('status', {
      name: "Reading the plugin's AI access again",
    })
  ).toBeNull()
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

test('a choice made while the plugin could not be asked survives asking again', async () => {
  let down = true
  page({
    'POST /x/reports/mcp': async () => {
      if (down) return jsonResponse({ title: 'Bad gateway' }, 502)
      await new Promise((resolve) => setTimeout(resolve, 30))
      return jsonResponse(INITIALIZED)
    },
  })
  await prompt()
  fireEvent.click(screen.getByRole('radio', { name: 'Ask before each change' }))
  down = false
  fireEvent.click(await screen.findByRole('button', { name: /retry/i }))
  // Until the plugin answers, the page says that it asks again.
  expect(
    await screen.findByRole('status', { name: 'Asking the plugin again' })
  ).toBeTruthy()
  // Its own tools are offered now, and not chosen for the reader.
  expect(
    await screen.findByRole('radio', { name: 'Act on its own' })
  ).toBeTruthy()
  expect(
    screen.queryByRole('status', { name: 'Asking the plugin again' })
  ).toBeNull()
  expect(chosen('Ask before each change')).toBe('true')
  expect(await prompt()).not.toContain('--plugin reports')
})

test('a reader the plugin refuses is told, and its tools are not said to be missing', async () => {
  page({
    'POST /x/reports/mcp': () => jsonResponse({ title: 'Slow down' }, 429),
  })
  await prompt()
  expect(screen.queryByRole('radio', { name: 'Act on its own' })).toBeNull()
  expect(await screen.findByRole('button', { name: /retry/i })).toBeTruthy()
})

test('what the plugin answered is not kept for the next visit', async () => {
  const client = queries()
  let serves = false
  const routes = {
    'POST /x/reports/mcp': () =>
      serves ? jsonResponse(INITIALIZED) : jsonResponse({ title: 'No' }, 404),
  }
  const first = page(routes, { client })
  await prompt()
  expect(screen.queryByRole('radio', { name: 'Act on its own' })).toBeNull()
  first.unmount()
  restoreAllMockApis()
  // An update under the same name starts serving MCP.
  serves = true
  page(routes, { client })
  expect(await prompt()).toContain('--plugin reports')
  expect(chosen('Act on its own')).toBe('true')
})

test("the tools are read for this visit, whatever the plugin's page left of them", async () => {
  const client = queries()
  // The control in the plugin's header reads the same list, and failed.
  mockApi({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ title: 'Broken' }, 500),
  })
  await client.prefetchQuery(pluginAiToolsOptions('reports'))
  restoreAllMockApis()
  let answer: (response: Response) => void = () => {}
  page(
    {
      'GET /x/plugins/reports/ai-tools': () =>
        new Promise<Response>((resolve) => {
          answer = resolve
        }),
    },
    { client }
  )
  expect(
    await screen.findByRole('status', { name: "Loading the plugin's tools" })
  ).toBeTruthy()
  await new Promise((resolve) => setTimeout(resolve, 30))
  // The plugin answered meanwhile; nothing is offered on half of what it takes.
  expect(screen.queryByRole('radio')).toBeNull()
  answer(
    jsonResponse({
      ...AI_TOOLS,
      tools: AI_TOOLS.tools.filter((tool) => tool.access === 'read'),
    })
  )
  expect(await prompt()).not.toContain('--write')
  expect(chosen('Look only')).toBe('true')
})

test('a list the console still holds as fresh is read again, and the page does not wait on it forever', async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: 60_000 } },
  })
  // What the plugin's header read a moment ago, before an update.
  client.setQueryData(
    pluginAiToolsOptions('reports').queryKey,
    AI_TOOLS as never
  )
  page(
    {
      'GET /x/plugins/reports/ai-tools': () =>
        jsonResponse({
          ...AI_TOOLS,
          tools: AI_TOOLS.tools.filter((tool) => tool.access === 'read'),
        }),
    },
    { client }
  )
  expect(await prompt()).not.toContain('--write')
  expect(chosen('Look only')).toBe('true')
  expect(screen.getByText(/Every tool of this plugin only reads/)).toBeTruthy()
})

test('a list kept from before a read that failed is not shown as what the plugin has', async () => {
  const client = queries()
  // What the plugin's header read, before an update reset its access.
  client.setQueryData(
    pluginAiToolsOptions('reports').queryKey,
    AI_TOOLS as never
  )
  let down = true
  page(
    {
      'GET /x/plugins/reports/ai-tools': () =>
        down
          ? jsonResponse({ title: 'Unavailable' }, 503)
          : jsonResponse({ ...AI_TOOLS, enabled: false }),
    },
    { client }
  )
  await prompt()
  // The failure is said, with a way to read again, whatever is chosen.
  expect(screen.getByText("This plugin's AI access unavailable")).toBeTruthy()
  fireEvent.click(screen.getByRole('radio', { name: 'Look only' }))
  expect(screen.getByText("This plugin's AI access unavailable")).toBeTruthy()
  // Nothing is said of tools that were not read for this visit.
  expect(screen.queryByText(/of its 3 tools/)).toBeNull()
  down = false
  fireEvent.click(screen.getByRole('button', { name: /retry/i }))
  expect(
    await screen.findByText('AI access is off for this plugin')
  ).toBeTruthy()
  expect(screen.getByText(/1 of its 3 tools/)).toBeTruthy()
  expect(screen.queryByText("This plugin's AI access unavailable")).toBeNull()
})

test('a read that got no answer does not keep the page waiting', async () => {
  page({
    // As a read that ran out of time ends.
    'GET /x/plugins/reports/ai-tools': () => {
      throw new DOMException('The operation timed out', 'TimeoutError')
    },
  })
  // The plugin answered for itself, so its own tools are offered.
  expect(await prompt()).toContain('--plugin reports')
  expect(screen.getByText("This plugin's AI access unavailable")).toBeTruthy()
  expect(screen.getByRole('button', { name: /retry/i })).toBeTruthy()
})

test('a browser that reports no connection does not keep the page waiting', async () => {
  onlineManager.setOnline(false)
  try {
    // The instance answers all the same: it is on this machine.
    page()
    expect(
      await screen.findByRole('radio', { name: 'Act on its own' })
    ).toBeTruthy()
    expect(chosen('Act on its own')).toBe('true')
    expect(screen.getByText(/1 of its 3 tools/)).toBeTruthy()
  } finally {
    onlineManager.setOnline(true)
  }
})

test('a read the plugin page left held back does not hold this page', async () => {
  onlineManager.setOnline(false)
  try {
    const client = queries()
    client.setQueryData(
      pluginAiToolsOptions('reports').queryKey,
      AI_TOOLS as never
    )
    // The plugin's header shows first and reads its tools again. That read
    // is still under way when the reader goes on to connect an agent, and
    // what it brings is not what the console held: two tools read now.
    let answer: (response: Response) => void = () => {}
    const header = mockApi({
      'GET /x/plugins/reports/ai-tools': () =>
        new Promise<Response>((resolve) => {
          answer = resolve
        }),
    })
    const observer = new QueryObserver(client, pluginAiToolsOptions('reports'))
    const leaveHeader = observer.subscribe(() => {})
    await waitFor(() =>
      expect(header.called('GET', '/x/plugins/reports/ai-tools')).toBe(true)
    )
    const api = page({}, { client })
    leaveHeader()
    // The plugin has answered by now; the page still waits for the tools.
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(screen.queryByRole('radio')).toBeNull()
    answer(
      jsonResponse({
        ...AI_TOOLS,
        tools: [
          AI_TOOLS.tools[0],
          { name: 'plugin.reports.show', access: 'read', description: 'Show' },
          AI_TOOLS.tools[1],
        ],
      })
    )
    expect(
      await screen.findByRole('radio', { name: 'Act on its own' })
    ).toBeTruthy()
    // It was the header's read that this page waited for and shows, with
    // none of its own sent beside it.
    expect(screen.getByText(/2 of its 3 tools/)).toBeTruthy()
    expect(api.called('GET', '/x/plugins/reports/ai-tools')).toBe(false)
    expect(api.called('POST', '/x/reports/mcp')).toBe(true)
  } finally {
    onlineManager.setOnline(true)
  }
})

test('with no connection the reads fail, and are said with a retry', async () => {
  onlineManager.setOnline(false)
  try {
    const unreachable = () => {
      throw new TypeError('Failed to fetch')
    }
    page({
      'GET /x/plugins/reports/ai-tools': unreachable,
      'POST /x/reports/mcp': unreachable,
    })
    expect(
      await screen.findByText("This plugin's own tools unavailable")
    ).toBeTruthy()
    expect(screen.getByText("This plugin's AI access unavailable")).toBeTruthy()
    // The choices through Temps are there all the same.
    expect(chosen('Look only')).toBe('true')
    expect(screen.queryByRole('radio', { name: 'Act on its own' })).toBeNull()
    expect(screen.getAllByRole('button', { name: /retry/i })).toHaveLength(2)
  } finally {
    onlineManager.setOnline(true)
  }
})

test('nothing is read again behind the reader while the page is open', async () => {
  let read = 0
  const api = page({
    'GET /x/plugins/reports/ai-tools': () => {
      read++
      // After the first read the plugin gained a tool that changes something.
      return jsonResponse(
        read === 1
          ? {
              ...AI_TOOLS,
              tools: AI_TOOLS.tools.filter((tool) => tool.access === 'read'),
            }
          : AI_TOOLS
      )
    },
  })
  expect(await prompt()).not.toContain('--write')
  expect(chosen('Look only')).toBe('true')
  try {
    onlineManager.setOnline(false)
    onlineManager.setOnline(true)
    await new Promise((resolve) => setTimeout(resolve, 30))
  } finally {
    onlineManager.setOnline(true)
  }
  expect(read).toBe(1)
  expect(
    api.calls.filter((call) => call.path === '/x/reports/mcp')
  ).toHaveLength(1)
  expect(chosen('Look only')).toBe('true')
  expect(await prompt()).not.toContain('--write')
})

test('what an administrator read before is not shown to who signed in after', async () => {
  const client = queries()
  client.setQueryData(pluginAiToolsOptions('reports').queryKey, {
    ...AI_TOOLS,
    enabled: false,
    tools: AI_TOOLS.tools.filter((tool) => tool.access === 'read'),
  } as never)
  page({}, { client, role: 'user' })
  expect(await prompt()).toContain('--plugin reports')
  expect(chosen('Act on its own')).toBe('true')
  expect(screen.queryByText(/only reads/)).toBeNull()
  fireEvent.click(screen.getByRole('radio', { name: 'Look only' }))
  expect(screen.queryByText('AI access is off for this plugin')).toBeNull()
})

test('the trail names this page while it is open, and no longer after', async () => {
  page({
    'GET /x/plugins/reports/ai-tools': () =>
      jsonResponse({ ...AI_TOOLS, enabled: false }),
  })
  await prompt()
  expect(screen.getByTestId('trail').textContent).toBe(
    'Plugins / Reports / Connect agent'
  )
  fireEvent.click(screen.getByRole('link', { name: 'API keys' }))
  expect(screen.getByTestId('where').textContent).toBe('/settings/keys')
  expect(screen.getByTestId('trail').textContent).toBe('')
})
