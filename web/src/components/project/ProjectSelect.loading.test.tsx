// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { useState, type ComponentProps } from 'react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ProjectSelect } from './ProjectSelect'

installBrowserWindow()
afterEach(cleanup)

const project = (id: number) => ({
  id,
  slug: `app-${String(id).padStart(4, '0')}`,
  name: `App ${String(id).padStart(4, '0')}`,
  // No icon request: an external project has no deployments to ask about.
  source_type: 'external',
})

/** An account with `count` projects, answered the way the server does. */
function renderPicker(
  count: number,
  props: Partial<ComponentProps<typeof ProjectSelect>> = {},
  beforeAnswer: (search: string, page: number) => Promise<void> = async () => {}
) {
  const lists: string[] = []
  const chosen: (number | null)[] = []
  const all = Array.from({ length: count }, (_, index) =>
    project(count - index)
  )
  const api = mockApi({
    'GET /projects': async (request) => {
      const query = new URL(request.url).searchParams
      const search = query.get('search') ?? ''
      const page = Number(query.get('page'))
      const size = Number(query.get('per_page'))
      lists.push(`${page}:${search}`)
      await beforeAnswer(search, page)
      const found = all.filter((p) =>
        `${p.name}\n${p.slug}`.toLowerCase().includes(search.toLowerCase())
      )
      return jsonResponse({
        projects: found.slice((page - 1) * size, page * size),
        total: found.length,
        page,
        per_page: size,
      })
    },
    ...Object.fromEntries(
      all.map((p) => [
        `GET /projects/${p.id}`,
        () =>
          all.includes(p)
            ? jsonResponse(p)
            : jsonResponse({ title: 'Not found', status: 404 }, 404),
      ])
    ),
  })
  function Picker() {
    const [value, setValue] = useState(props.value ?? null)
    return (
      <ProjectSelect
        ariaLabel="Service"
        {...props}
        value={value}
        onValueChange={(next) => {
          chosen.push(next)
          setValue(next)
        }}
      />
    )
  }
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <Picker />
    </QueryClientProvider>
  )
  const open = () => fireEvent.click(view.getByLabelText('Service'))
  const type = (value: string) =>
    fireEvent.change(view.getByPlaceholderText('Filter by name or slug…'), {
      target: { value },
    })
  const names = () =>
    view.queryAllByText(/^App \d+$/).map((name) => name.textContent)
  /** Enter in the search box takes the highlighted row. */
  const enter = () =>
    fireEvent.keyDown(view.getByPlaceholderText('Filter by name or slug…'), {
      key: 'Enter',
    })
  return { view, api, all, lists, chosen, open, type, enter, names }
}

/** A hundred rows take a while to draw on a busy machine. */
const LARGE_LIST = { timeout: 4000 }

const settle = (ms = 50) => new Promise((resolve) => setTimeout(resolve, ms))

test('a picker nobody opens asks for no projects', async () => {
  const { view, api } = renderPicker(2000)
  await settle()

  expect(view.getByLabelText('Service').textContent).toBe('All services')
  expect(api.calls).toEqual([])
})

test('the selected project shows its name without the list', async () => {
  const { view, api } = renderPicker(2000, { value: 1234 })

  await view.findByText('App 1234')
  expect(api.calls).toEqual([{ method: 'GET', path: '/projects/1234' }])
})

test('a selected project that cannot be read leaves the placeholder', async () => {
  const { view, api } = renderPicker(3, { value: 99 })
  await waitFor(() => expect(api.calls).toHaveLength(1))
  await settle()

  expect(view.getByLabelText('Service').textContent).toBe('Select service…')
})

test('opening it on a large account takes one request', async () => {
  const { view, lists, open, names } = renderPicker(2000)
  open()

  await view.findByText('100 of 2000', {}, LARGE_LIST)
  expect(names()).toHaveLength(100)
  expect(names()[0]).toBe('App 2000')
  expect(lists).toEqual(['1:'])
})

test('reaching for it loads the list before the click', async () => {
  const { view, lists } = renderPicker(2000)
  fireEvent.pointerEnter(view.getByLabelText('Service'))

  await waitFor(() => expect(lists).toEqual(['1:']))
})

test('a search on a large account finds a project that was not loaded', async () => {
  const { view, lists, chosen, open, type, names } = renderPicker(2000)
  open()
  await view.findByText('100 of 2000', {}, LARGE_LIST)

  type('app-00')
  type('app-000')
  type('app-0007')

  await waitFor(() => expect(names()).toEqual(['App 0007']), LARGE_LIST)
  // One request for what was typed, not one per key.
  expect(lists).toEqual(['1:', '1:app-0007'])

  fireEvent.click(view.getByText('App 0007'))
  expect(chosen).toEqual([7])
  expect(view.getByLabelText('Service').textContent).toContain('App 0007')
  expect(lists).toHaveLength(2)
})

test('until the server answers a search, only projects that match it can be chosen', async () => {
  let answer = () => {}
  const held = new Promise<void>((resolve) => {
    answer = resolve
  })
  const { view, open, type, names } = renderPicker(2000, {}, (search) =>
    search ? held : Promise.resolve()
  )
  open()
  await view.findByText('100 of 2000', {}, LARGE_LIST)

  type('app-0007')
  expect(names()).toEqual([])
  expect(view.queryByText('No services found.')).toBeNull()
  type('app-1999')
  expect(names()).toEqual(['App 1999'])

  answer()
  await waitFor(() => expect(names()).toEqual(['App 1999']), LARGE_LIST)
})

test('a search that finds nothing says so', async () => {
  const { view, open, type } = renderPicker(2000)
  open()
  await view.findByText('100 of 2000', {}, LARGE_LIST)

  type('nothing-like-it')
  await view.findByText('No services found.', {}, LARGE_LIST)
})

test('a search with more results than one page can show the rest', async () => {
  const { view, lists, open, type } = renderPicker(2000)
  open()
  await view.findByText('100 of 2000', {}, LARGE_LIST)
  type('app-1')
  await view.findByText('100 of 1000', {}, LARGE_LIST)

  fireEvent.click(view.getByText('Show more'))
  await view.findByText('200 of 1000', {}, LARGE_LIST)
  expect(lists).toEqual(['1:', '1:app-1', '2:app-1'])
})

test('an account that fits in one request is sorted by name and filtered without asking again', async () => {
  const { view, lists, open, type, names } = renderPicker(30)
  open()
  await view.findByText('App 0001')
  expect(names()[0]).toBe('App 0001')
  expect(view.queryByText('Show more')).toBeNull()

  // The browser's filter is fuzzy, so others can follow the exact match.
  type('app-0021')
  await waitFor(() => expect(names()[0]).toBe('App 0021'))
  expect(names().length).toBeLessThan(5)
  await settle(300)
  expect(lists).toEqual(['1:'])
})

test('a picker limited to some projects finds them wherever they are in the list', async () => {
  const { view, lists, open, names } = renderPicker(500, {
    onlyIds: [450, 220],
  })
  await settle()
  expect(lists).toEqual([])

  open()
  await view.findByText('App 0220')
  expect(names()).toEqual(['App 0220', 'App 0450'])
  // It stops at the page that held the last of them.
  expect(lists).toEqual(['1:', '2:', '3:'])
})

test('projects left out are neither listed nor shown as selected', async () => {
  const { view, api, open, names } = renderPicker(3, {
    excludeIds: [2],
    value: 2,
  })
  expect(view.getByLabelText('Service').textContent).toBe('Select service…')
  expect(api.calls).toEqual([])

  open()
  await view.findByText('App 0001')
  expect(names()).toEqual(['App 0001', 'App 0003'])
})

test('a failed load can be tried again', async () => {
  let fail = true
  const { view, open } = renderPicker(3, {}, async () => {
    if (fail) throw new Error('offline')
  })
  open()
  await view.findByText('Failed to load services')

  fail = false
  fireEvent.click(view.getByText('Retry'))
  await view.findByText('App 0001')
})

test('Enter after a server search takes the project, not the row for all of them', async () => {
  const { view, chosen, open, type, enter, names } = renderPicker(2000, {
    allLabel: 'App 0007 and all others',
  })
  open()
  await view.findByText('100 of 2000', {}, LARGE_LIST)

  type('app 0007')
  await waitFor(() => expect(names()).toEqual(['App 0007']), LARGE_LIST)
  enter()
  expect(chosen).toEqual([7])
})

test('the row for all projects can still be searched for on a large account', async () => {
  const { view, chosen, open, type, enter } = renderPicker(2000, { value: 7 })
  open()
  await view.findByText('100 of 2000', {}, LARGE_LIST)

  type('all serv')
  await view.findByText('All services', {}, LARGE_LIST)
  enter()
  expect(chosen).toEqual([null])
})

test('a failed "Show more" keeps the loaded projects and can be tried again', async () => {
  let fail = true
  const { view, open, names } = renderPicker(500, {}, async (_, page) => {
    if (fail && page === 2) throw new Error('offline')
  })
  open()
  await view.findByText('100 of 500', {}, LARGE_LIST)

  fireEvent.click(view.getByText('Show more'))
  await view.findByText('Could not load more. Retry', {}, LARGE_LIST)
  expect(names()).toHaveLength(100)

  fail = false
  fireEvent.click(view.getByText('Could not load more. Retry'))
  await view.findByText('200 of 500', {}, LARGE_LIST)
})

test('a refresh updates the name of the project just picked', async () => {
  const { view, all, open, type, names } = renderPicker(2000)
  const trigger = () => view.getByLabelText('Service').textContent
  open()
  await view.findByText('100 of 2000', {}, LARGE_LIST)
  type('app-0007')
  await waitFor(() => expect(names()).toEqual(['App 0007']), LARGE_LIST)
  fireEvent.click(view.getByText('App 0007'))
  expect(trigger()).toContain('App 0007')

  const renamed = all.find((p) => p.id === 7)
  if (renamed) renamed.name = 'Renamed'
  open()
  fireEvent.click(view.getByTitle('Refresh services'))
  expect(trigger()).toContain('App 0007')
  await waitFor(() => expect(trigger()).toContain('Renamed'), LARGE_LIST)
})

test('a refresh after a failed "Show more" keeps the list up while it loads', async () => {
  let answer = () => {}
  let step: 'open' | 'fail' | 'hold' = 'open'
  const held = new Promise<void>((resolve) => {
    answer = resolve
  })
  const { view, open, names } = renderPicker(500, {}, async () => {
    if (step === 'fail') throw new Error('offline')
    if (step === 'hold') await held
  })
  open()
  await view.findByText('100 of 500', {}, LARGE_LIST)
  step = 'fail'
  fireEvent.click(view.getByText('Show more'))
  await view.findByText('Could not load more. Retry', {}, LARGE_LIST)

  step = 'hold'
  fireEvent.click(view.getByTitle('Refresh services'))
  await view.findByText('Show more', {}, LARGE_LIST)
  expect(view.queryByText('Failed to load services')).toBeNull()
  expect(names()).toHaveLength(100)
  answer()
})

test('a refresh clears the name of a selected project that was deleted', async () => {
  const { view, all, open } = renderPicker(2000, { value: 7 })
  const trigger = () => view.getByLabelText('Service').textContent
  await view.findByText('App 0007')

  all.splice(
    all.findIndex((p) => p.id === 7),
    1
  )
  open()
  await view.findByText('100 of 1999', {}, LARGE_LIST)
  fireEvent.click(view.getByTitle('Refresh services'))
  await waitFor(() => expect(trigger()).toBe('Select service…'), LARGE_LIST)
})
