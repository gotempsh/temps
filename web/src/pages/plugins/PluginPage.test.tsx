// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { Link, MemoryRouter, Route, Routes, useLocation } from 'react-router'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { PluginsContext } from '@/contexts/PluginsContext-shared'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import type { PluginManifest } from '@/types/plugins'
import { PluginPage } from './PluginPage'

afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

const manifest = (name: string): PluginManifest => ({
  name,
  version: '1.0.0',
  nav: [],
  requires_db: false,
  health_path: '/health',
})

const REPORTS_PAGE = '/api/x/reports/~ticket-of-reports/ui/'
const AUDIT_PAGE = '/api/x/audit/~ticket-of-audit/ui/'

const AI_TOOLS = {
  actor_id: '00000000-0000-4000-8000-000000000001',
  installation_revision: 'binary-one',
  enabled: true,
  tools: [{ name: 'plugin.reports.list', access: 'read', description: 'List' }],
}

function page(
  routes: Parameters<typeof mockApi>[0] = {},
  at = '/plugins/reports',
  { role = 'user', hideHeader = false } = {}
) {
  const api = mockApi({
    'GET /x/plugins/reports/ai-tools': () => jsonResponse({ tools: [] }),
    'GET /x/plugins/audit/ai-tools': () => jsonResponse({ tools: [] }),
    'POST /x/plugins/reports/page': () => jsonResponse({ path: REPORTS_PAGE }),
    'POST /x/plugins/audit/page': () => jsonResponse({ path: AUDIT_PAGE }),
    ...routes,
  })
  const plugins = [
    { ...manifest('reports'), hide_header: hideHeader },
    manifest('audit'),
  ]
  const client = new QueryClient()
  const view = render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider value={{ user: { role } } as never}>
        <PluginsContext.Provider
          value={{
            plugins,
            isLoading: false,
            platformNavEntries: [],
            settingsNavEntries: [],
            projectNavEntries: [],
            getPlugin: (name) => plugins.find((plugin) => plugin.name === name),
          }}
        >
          <MemoryRouter initialEntries={[at]}>
            <Link to="/plugins/audit">Open audit</Link>
            <Link to="/plugins/reports#setting-plugin-ai-tools">
              Reports AI access
            </Link>
            <Routes>
              <Route
                path="/plugins/:pluginName/*"
                element={
                  <>
                    <PluginPage />
                    <Address />
                  </>
                }
              />
            </Routes>
          </MemoryRouter>
        </PluginsContext.Provider>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  return { ...view, api, client }
}

/** The console's address, as the address bar would show it. */
function Address() {
  return <output data-testid="address">{useLocation().pathname}</output>
}

const frameOf = (container: HTMLElement) =>
  container.querySelector('iframe') as HTMLIFrameElement | null

test("a plugin's page is framed at the address Temps gives, with an origin of its own", async () => {
  const { container, api } = page({}, '/plugins/reports/app/21')

  await waitFor(() => expect(frameOf(container)).toBeTruthy())
  const frame = frameOf(container)
  // Below the ticket, at the route the console was opened at.
  expect(frame?.getAttribute('src')).toBe(`${REPORTS_PAGE}#/app/21`)
  // The page must not run as the console: no same-origin access, so no
  // session cookie and no way into this window.
  const sandbox = frame?.getAttribute('sandbox') ?? ''
  expect(sandbox).toContain('allow-scripts')
  expect(sandbox).not.toContain('allow-same-origin')
  expect(api.called('POST', '/x/plugins/reports/page')).toBe(true)
})

test('a renewed address opens the plugin at the route it was last at', async () => {
  const addresses = [REPORTS_PAGE, '/api/x/reports/~renewed-ticket/ui/']
  const { container, client } = page(
    {
      'POST /x/plugins/reports/page': () =>
        jsonResponse({ path: addresses.shift() }),
    },
    '/plugins/reports/app/21'
  )
  await waitFor(() =>
    expect(frameOf(container)?.getAttribute('src')).toBe(
      `${REPORTS_PAGE}#/app/21`
    )
  )

  // The reader moves on inside the plugin, which tells the console.
  act(() => {
    window.dispatchEvent(
      new MessageEvent('message', {
        data: { type: 'temps:route', path: '/app/34/logs' },
        origin: 'null',
        source: frameOf(container)?.contentWindow ?? null,
      })
    )
  })
  await waitFor(() =>
    expect(screen.getByTestId('address').textContent).toBe(
      '/plugins/reports/app/34/logs'
    )
  )
  // Moving inside the plugin never loads its page again.
  expect(frameOf(container)?.getAttribute('src')).toBe(
    `${REPORTS_PAGE}#/app/21`
  )

  // The ticket is renewed: the page loads again, where the reader was.
  await act(() => client.refetchQueries({ queryKey: ['plugin-page'] }))
  await waitFor(() =>
    expect(frameOf(container)?.getAttribute('src')).toBe(
      '/api/x/reports/~renewed-ticket/ui/#/app/34/logs'
    )
  )
})

test("one plugin's unavailable notice is not shown for the plugin opened next", async () => {
  // Temps answers for the first plugin: it is disabled.
  const { container } = page({
    'POST /x/plugins/reports/page': () =>
      jsonResponse(
        { title: 'Plugin Unavailable', detail: 'Plugin reports is disabled' },
        503
      ),
  })
  const notice = await screen.findByText(/Plugin reports is disabled/)
  // Nothing of the plugin is framed, not even at its plain address.
  expect(frameOf(container)).toBeNull()
  // The content box does not scroll for a plugin page, so what replaces the
  // frame does: an update's Approve button stays reachable on a short screen.
  const scroller = notice.closest('[data-plugin-unavailable]')
  expect(scroller?.className).toContain('overflow-y-auto')
  expect(scroller?.className).toContain('min-h-0')

  fireEvent.click(screen.getByText('Open audit'))

  await waitFor(() =>
    expect(frameOf(container)?.getAttribute('src')).toBe(AUDIT_PAGE)
  )
  expect(screen.queryByText(/Plugin reports is disabled/)).toBeNull()
})

test("only the framed page's own messages move the console's address", async () => {
  const { container } = page()
  await waitFor(() => expect(frameOf(container)).toBeTruthy())
  const route = (source: MessageEventSource | null, origin: string) =>
    act(() => {
      window.dispatchEvent(
        new MessageEvent('message', {
          data: { type: 'temps:route', path: '/app/21' },
          origin,
          source,
        })
      )
    })

  // Another window, even one that claims this origin.
  route(window, window.location.origin)
  expect(screen.getByTestId('address').textContent).toBe('/plugins/reports')

  // The page itself: its origin is its own, so it reports `null`.
  route(frameOf(container)?.contentWindow ?? null, 'null')
  await waitFor(() =>
    expect(screen.getByTestId('address').textContent).toBe(
      '/plugins/reports/app/21'
    )
  )
})

test('AI access is a control in the plugin header, not a row of its own', async () => {
  page(
    { 'GET /x/plugins/reports/ai-tools': () => jsonResponse(AI_TOOLS) },
    '/plugins/reports',
    { role: 'admin' }
  )
  const control = await screen.findByRole('button', { name: /AI access/ })
  expect(await screen.findByText('On')).toBeTruthy()
  // The same row as the plugin's name.
  const header = screen.getByRole('heading', { name: 'reports' }).parentElement
  expect(header?.contains(control)).toBe(true)
  // Closed until asked for.
  expect(screen.queryByRole('dialog')).toBeNull()
})

test('someone who cannot change AI access gets the header without the control', async () => {
  const { container } = page()
  await waitFor(() => expect(frameOf(container)).toBeTruthy())
  expect(screen.getByRole('heading', { name: 'reports' })).toBeTruthy()
  expect(screen.queryByRole('button', { name: /AI access/ })).toBeNull()
})

test('a plugin that draws its own header keeps AI access, and only that', async () => {
  const admin = page(
    { 'GET /x/plugins/reports/ai-tools': () => jsonResponse(AI_TOOLS) },
    '/plugins/reports',
    { role: 'admin', hideHeader: true }
  )
  const control = await screen.findByRole('button', { name: /AI access/ })
  expect(screen.queryByRole('heading')).toBeNull()
  const strip = control.parentElement
  expect(strip?.className).toContain('empty:hidden')
  admin.unmount()
  restoreAllMockApis()

  // Without the control the strip has nothing in it, which is what hides it.
  const { container } = page({}, '/plugins/reports', { hideHeader: true })
  await waitFor(() => expect(frameOf(container)).toBeTruthy())
  expect(screen.queryByRole('heading')).toBeNull()
  expect(container.querySelector('.empty\\:hidden')?.childElementCount).toBe(0)
})

test('a link to the AI access setting opens its dialog', async () => {
  page(
    { 'GET /x/plugins/reports/ai-tools': () => jsonResponse(AI_TOOLS) },
    '/plugins/reports#setting-plugin-ai-tools',
    { role: 'admin' }
  )
  expect(await screen.findByRole('dialog')).toBeTruthy()
  expect(await screen.findByText('plugin.reports.list')).toBeTruthy()
})

test('the same link opens the dialog from the plugin page it points at', async () => {
  // The command palette on an open plugin: the address gains the setting,
  // and the control that is already in the header opens its dialog.
  page(
    { 'GET /x/plugins/reports/ai-tools': () => jsonResponse(AI_TOOLS) },
    '/plugins/reports',
    { role: 'admin' }
  )
  await screen.findByRole('button', { name: /AI access/ })
  expect(screen.queryByRole('dialog')).toBeNull()

  fireEvent.click(screen.getByText('Reports AI access'))

  expect(await screen.findByRole('dialog')).toBeTruthy()

  // Closed, the address still names the setting; choosing the command again
  // is a new navigation to the same address and opens the dialog again.
  fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' })
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())

  fireEvent.click(screen.getByText('Reports AI access'))

  expect(await screen.findByRole('dialog')).toBeTruthy()
})

test('a plugin that is not added says so in a box that scrolls at any height', async () => {
  page({}, '/plugins/removed')
  const heading = await screen.findByText(/Plugin isn.t loaded/)
  const scroller = heading.closest('[data-plugin-missing]')
  // The content box clips a plugin page: a minimum height here would put the
  // buttons below a short screen with nothing to scroll to them.
  expect(scroller?.className).toContain('overflow-y-auto')
  expect(scroller?.className).toContain('h-full')
  expect(scroller?.className).not.toContain('min-h-')
  expect(screen.getByRole('button', { name: 'Manage plugins' })).toBeTruthy()
})
