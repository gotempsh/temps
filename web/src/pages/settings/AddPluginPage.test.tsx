// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import { toast } from 'sonner'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { offeredImageState } from '@/lib/add-plugin-navigation'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { AddPluginPage } from './AddPluginPage'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'success').mockRestore()
})

const IMAGE = 'registry.example.com/acme/reports:1.2.0'

function api({ configured = true, failing = false } = {}) {
  let serviceLists = 0
  const pluginReads: string[] = []
  mockApi({
    'GET /x/plugins/services': (request) => {
      pluginReads.push(new URL(request.url).search)
      if (failing) return jsonResponse({ title: 'Broken' }, 500)
      return jsonResponse({
        configured,
        reason: configured ? undefined : 'This process deploys nothing.',
        plugins: [],
        total: 0,
        page: 1,
        page_size: 100,
        retired: [],
      })
    },
    'GET /projects': () => {
      serviceLists++
      return jsonResponse({
        projects: [{ id: 7, name: 'reports', slug: 'reports' }],
        total: 1,
      })
    },
    'GET /projects/7/environments': () =>
      jsonResponse([{ id: 9, name: 'production' }]),
    'POST /x/plugins/services': () =>
      jsonResponse(
        { name: 'reports', version: '1.2.0', project_id: 7, environment_id: 9 },
        201
      ),
  })
  return { serviceLists: () => serviceLists, pluginReads }
}

function Where() {
  const { pathname, search, state } = useLocation()
  return (
    <output data-testid="where">
      {pathname + search} {JSON.stringify(state)}
    </output>
  )
}

function mount(
  entry: { search?: string; state?: unknown } = {},
  role = 'admin'
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: { id: 1, role } as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <BreadcrumbProvider>
          <MemoryRouter
            initialEntries={[{ pathname: '/settings/plugins/new', ...entry }]}
          >
            <Where />
            <Routes>
              <Route path="/settings/plugins/new" element={<AddPluginPage />} />
              <Route path="*" element={null} />
            </Routes>
          </MemoryRouter>
        </BreadcrumbProvider>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('adding a plugin is a page, filled in with the image a listing offers', () => {
  const { serviceLists } = api()
  const view = mount({
    state: offeredImageState({ image: IMAGE, name: 'audit' }),
  })
  expect(view.queryByRole('dialog')).toBeNull()
  expect(view.getByRole('heading', { level: 1 }).textContent).toBe('Add plugin')
  expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe(IMAGE)
  expect((view.getByLabelText('Service name') as HTMLInputElement).value).toBe(
    'audit'
  )
  // The services are only asked for once they are to be chosen from.
  expect(serviceLists()).toBe(0)
})

test('an address cannot fill the form in', () => {
  api()
  const view = mount({ search: `?image=${IMAGE}&name=audit` })
  expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe('')
})

test('switching to a service keeps the image, and adding ends on its permissions', async () => {
  spyOn(toast, 'success').mockImplementation(() => 'id')
  api()
  const view = mount({ state: offeredImageState({ image: IMAGE }) })
  fireEvent.click(view.getByRole('radio', { name: 'From a service' }))
  expect(view.getByTestId('where').textContent).toContain('?from=service')
  expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe(IMAGE)

  fireEvent.click(await view.findByRole('radio', { name: /reports/ }))
  const submit = view
    .getAllByRole('button', { name: 'Add plugin' })
    .find((button) => !button.closest('[hidden]'))!
  await waitFor(() =>
    expect(
      view
        .getByRole('radio', { name: /production/ })
        .getAttribute('aria-checked')
    ).toBe('true')
  )
  fireEvent.click(submit)
  await waitFor(() =>
    expect(view.getByTestId('where').textContent).toBe(
      '/settings/plugins?tab=running {"addedPlugin":"reports"}'
    )
  )
})

test('a reload after switching back still has the image offered', () => {
  api()
  const state = offeredImageState({ image: IMAGE, name: 'audit' })
  const view = mount({ state })
  fireEvent.click(view.getByRole('radio', { name: 'From a service' }))
  expect(view.getByTestId('where').textContent).toContain(JSON.stringify(state))
  // A reload mounts the page again on the same history entry.
  view.unmount()
  const again = mount({ search: '?from=service', state })
  fireEvent.click(again.getByRole('radio', { name: 'From an image' }))
  expect((again.getByLabelText('Image') as HTMLInputElement).value).toBe(IMAGE)
  expect((again.getByLabelText('Service name') as HTMLInputElement).value).toBe(
    'audit'
  )
})

test('whether plugins can run here is asked without reading every plugin', async () => {
  const { pluginReads } = api()
  mount()
  await waitFor(() => expect(pluginReads).toEqual(['?page=1&page_size=1']))
})

test('cancelling goes back to the plugins', () => {
  api()
  const view = mount()
  fireEvent.click(view.getAllByRole('button', { name: 'Cancel' })[0])
  expect(view.getByTestId('where').textContent).toStartWith(
    '/settings/plugins '
  )
})

test('a server that cannot run plugins says why and keeps the form', async () => {
  api({ configured: false })
  const view = mount()
  expect(await view.findByText('This process deploys nothing.')).toBeTruthy()
  expect(view.getByLabelText('Image').closest('fieldset')?.disabled).toBe(true)
})

test('nothing can be added until the server said that it can', async () => {
  api({ failing: true })
  const state = offeredImageState({ image: IMAGE, name: 'audit' })
  const view = mount({ state })
  const submit = () =>
    view.getAllByRole('button', { name: 'Add plugin' })[0] as HTMLButtonElement
  expect(submit().disabled).toBe(true)
  // A read that failed says nothing about it, and is tried again from here.
  expect(await view.findByRole('button', { name: /retry/i })).toBeTruthy()
  expect(submit().disabled).toBe(true)
  cleanup()
  api()
  const able = mount({ state })
  await waitFor(() =>
    expect(
      (
        able.getAllByRole('button', {
          name: 'Add plugin',
        })[0] as HTMLButtonElement
      ).disabled
    ).toBe(false)
  )
})

test('anyone else is told who can add one', () => {
  api()
  const view = mount({}, 'user')
  expect(view.getByText('Only an administrator can add a plugin')).toBeTruthy()
  expect(view.queryByLabelText('Image')).toBeNull()
})
