// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, useLocation, useNavigate } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { getEnvironmentsQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ProjectEnvironmentSelect } from '@/components/project-frame/ProjectEnvironmentBar'
import { ProjectEnvironmentProvider } from '@/components/project-frame/ProjectEnvironmentProvider'
import { EnvironmentVariablesSettings } from './EnvironmentVariablesSettings'

installBrowserWindow()
afterEach(() => {
  cleanup()
  window.localStorage.clear()
})

/** Each page is fifty full rows, which a busy machine takes seconds to draw. */
const SLOW_MACHINE_MS = 30_000

const production = { id: 3, name: 'production', slug: 'production' }
const staging = { id: 5, name: 'staging', slug: 'staging' }
const link = { id: 3, name: 'production', main_url: '' }

const keyOf = (id: number) => `KEY_${String(id).padStart(3, '0')}`

const variable = (id: number, key = keyOf(id)) => ({
  id,
  key,
  value: '***',
  is_secret: false,
  include_in_preview: false,
  created_at: 1,
  updated_at: 1,
  environments: [link, { ...link, id: 5, name: 'staging' }],
})

const manyVariables = (count: number) =>
  Array.from({ length: count }, (_, index) => variable(index + 1))

function CurrentSearch() {
  const navigate = useNavigate()
  return (
    <>
      <output data-testid="search">{useLocation().search}</output>
      <button type="button" onClick={() => void navigate(-1)}>
        Browser back
      </button>
    </>
  )
}

/** The page over `listed`, which a test may change before it refreshes. */
function renderPage(listed: { current: unknown[] }, search = '') {
  const revealed: string[] = []
  const deleted: number[] = []
  const api = mockApi({
    'GET /projects/7/environments': () => jsonResponse([production, staging]),
    'GET /projects/7/env-vars': () => jsonResponse(listed.current),
    'GET /projects/7/http-checks': () => jsonResponse({ items: [], total: 0 }),
    'GET /projects/7/env-vars/resolved': () => jsonResponse([]),
    ...Object.fromEntries(
      manyVariables(500).flatMap(({ id, key }) => [
        [
          `GET /projects/7/env-vars/${key}/value`,
          () => {
            revealed.push(key)
            return jsonResponse({ value: `value of ${key}` })
          },
        ],
        [
          `DELETE /projects/7/env-vars/${id}`,
          () => {
            deleted.push(id)
            return new Response(null, { status: 204 })
          },
        ],
      ])
    ),
  })
  // Every row builds its link from the slug, so reading it counts the rows
  // drawn.
  const drawn = { rows: 0 }
  const project = {
    id: 7,
    name: 'Example',
    get slug() {
      drawn.rows++
      return 'example'
    },
  } as ProjectResponse
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  // The project bar has loaded these before the page opens.
  queryClient.setQueryData(
    getEnvironmentsQueryKey({ path: { project_id: 7 } }),
    [production, staging] as never
  )
  const view = render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter initialEntries={[`/environment-variables${search}`]}>
        <ProjectEnvironmentProvider project={project} scope="single">
          <ProjectEnvironmentSelect />
          <EnvironmentVariablesSettings project={project} />
        </ProjectEnvironmentProvider>
        <CurrentSearch />
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { view, drawn, revealed, deleted, queryClient, api }
}

type View = ReturnType<typeof render>

const shownKeys = (view: View) =>
  view
    .queryAllByLabelText(/^View KEY_\d+ details$/)
    .filter((row) => !row.closest('tr')?.classList.contains('hidden'))
    .map((row) => row.textContent)

const keys = (from: number, to: number) =>
  Array.from({ length: to - from + 1 }, (_, index) => keyOf(from + index))

/** The pager draws a wide and a narrow set of buttons; either does. */
const goToPage = (view: View, name: 'Next page' | 'Previous page') =>
  fireEvent.click(view.getAllByLabelText(name)[0])

test(
  'a project with 500 variables draws one page of them',
  async () => {
    const { view } = renderPage({ current: manyVariables(500) })

    await view.findByLabelText('View KEY_001 details')
    expect(shownKeys(view)).toEqual(keys(1, 50))
    expect(view.container.querySelectorAll('tbody tr')).toHaveLength(50)
    expect(view.container.textContent).toContain('Showing 1–50 of 500')

    goToPage(view, 'Next page')
    await waitFor(() => expect(shownKeys(view)).toEqual(keys(51, 100)))
    expect(view.container.querySelectorAll('tbody tr')).toHaveLength(50)
    expect(view.getByTestId('search').textContent).toContain('page=2')

    goToPage(view, 'Previous page')
    await waitFor(() => expect(shownKeys(view)).toEqual(keys(1, 50)))
    expect(view.getByTestId('search').textContent).not.toContain('page=')
  },
  SLOW_MACHINE_MS
)

test(
  'a project whose variables fit on one page has no pager',
  async () => {
    const { view } = renderPage({ current: manyVariables(50) })

    await view.findByLabelText('View KEY_050 details')
    expect(view.queryByLabelText('Environment variable pages')).toBeNull()
  },
  SLOW_MACHINE_MS
)

test(
  'a link to a page opens it, and one past the end opens the last',
  async () => {
    const { view } = renderPage({ current: manyVariables(120) }, '?page=2')
    await waitFor(() => expect(shownKeys(view)).toEqual(keys(51, 100)))
    cleanup()

    const past = renderPage({ current: manyVariables(120) }, '?page=40')
    await waitFor(() => expect(shownKeys(past.view)).toEqual(keys(101, 120)))
  },
  SLOW_MACHINE_MS
)

test(
  'ticking one variable draws that row again, not the others',
  async () => {
    const { view, drawn } = renderPage({ current: manyVariables(500) })
    const box = await view.findByLabelText('Select KEY_007')
    // The checks arrive after the rows, and change them all.
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)))

    drawn.rows = 0
    fireEvent.click(box)

    await view.findByText('Delete 1 selected')
    expect(drawn.rows).toBeGreaterThan(0)
    expect(drawn.rows).toBeLessThan(5)
  },
  SLOW_MACHINE_MS
)

test(
  'select all takes every variable, and the bulk delete removes those on other pages',
  async () => {
    const listed = { current: manyVariables(120) }
    const { view, deleted } = renderPage(listed)
    await view.findByLabelText('View KEY_001 details')

    fireEvent.click(view.getByLabelText('Select all environment variables'))
    await view.findByText('120 selected, 70 on other pages')

    // The selection is still there on another page, and one can be taken out.
    goToPage(view, 'Next page')
    const box = await view.findByLabelText('Select KEY_060')
    expect(box.getAttribute('aria-checked')).toBe('true')
    fireEvent.click(box)
    await view.findByText('119 selected, 70 on other pages')

    fireEvent.click(view.getByText('Delete 119 selected'))
    const dialog = await view.findByRole('alertdialog')
    expect(within(dialog).getByText('KEY_001')).toBeTruthy()
    expect(within(dialog).getByText('KEY_120')).toBeTruthy()
    expect(within(dialog).queryByText('KEY_060')).toBeNull()
    fireEvent.click(within(dialog).getByRole('button', { name: /^Delete/ }))

    await waitFor(() => expect(deleted).toHaveLength(119))
    expect(deleted).not.toContain(60)
  },
  SLOW_MACHINE_MS
)

test(
  'the name filter covers every page, and starts at its first',
  async () => {
    const { view } = renderPage({ current: manyVariables(500) }, '?page=3')
    await waitFor(() => expect(shownKeys(view)).toEqual(keys(101, 150)))

    fireEvent.click(view.getByRole('button', { name: 'Filters' }))
    fireEvent.change(
      view.getByLabelText('Filter environment variables by name'),
      { target: { value: 'key_4' } }
    )

    await waitFor(() => expect(shownKeys(view)).toEqual(keys(400, 449)))
    expect(view.getByTestId('search').textContent).not.toContain('page=')
    expect(view.container.textContent).toContain('Showing 1–50 of 100')
  },
  SLOW_MACHINE_MS
)

test(
  'another environment starts at its first page',
  async () => {
    const { view } = renderPage(
      { current: manyVariables(200) },
      '?env=production&page=3'
    )
    await waitFor(() => expect(shownKeys(view)).toEqual(keys(101, 150)))
    expect(view.getByTestId('search').textContent).toContain('page=3')

    fireEvent.keyDown(view.getByLabelText('Environment'), {
      key: 'Enter',
    })
    fireEvent.keyDown(await view.findByRole('option', { name: 'staging' }), {
      key: 'Enter',
    })

    await waitFor(() => expect(shownKeys(view)).toEqual(keys(1, 50)))
    expect(view.getByTestId('search').textContent).toBe('?env=staging')

    // Going back returns to the page that was left.
    fireEvent.click(view.getByText('Browser back'))
    await waitFor(() => expect(shownKeys(view)).toEqual(keys(101, 150)))
    expect(view.getByTestId('search').textContent).toBe(
      '?env=production&page=3'
    )
  },
  SLOW_MACHINE_MS
)

test(
  'another environment starts at its first page when the link named none',
  async () => {
    const { view } = renderPage({ current: manyVariables(200) }, '?page=3')
    await waitFor(() => expect(shownKeys(view)).toEqual(keys(101, 150)))

    fireEvent.keyDown(view.getByLabelText('Environment'), { key: 'Enter' })
    fireEvent.keyDown(await view.findByRole('option', { name: 'staging' }), {
      key: 'Enter',
    })

    await waitFor(() => expect(shownKeys(view)).toEqual(keys(1, 50)))
    expect(view.getByTestId('search').textContent).toBe('?env=staging')

    fireEvent.click(view.getByText('Browser back'))
    await waitFor(() =>
      expect(view.getByTestId('search').textContent).toBe('?page=3')
    )
    await waitFor(() => expect(shownKeys(view)).toEqual(keys(101, 150)))
  },
  SLOW_MACHINE_MS
)

test(
  'show all values reveals a page when it is opened, not every variable at once',
  async () => {
    const { view, revealed } = renderPage({ current: manyVariables(60) })
    await view.findByLabelText('View KEY_001 details')

    fireEvent.click(view.getByLabelText('Show all values'))
    await view.findByText('value of KEY_050')
    expect([...revealed].sort()).toEqual(keys(1, 50))

    goToPage(view, 'Next page')
    await view.findByText('value of KEY_060')
    expect([...revealed].sort()).toEqual(keys(1, 60))

    fireEvent.click(view.getByLabelText('Hide all values'))
    await waitFor(() => expect(view.queryByText('value of KEY_060')).toBeNull())
  },
  SLOW_MACHINE_MS
)

test(
  'a variable added elsewhere does not close the editor of the row it pushes to the next page',
  async () => {
    const listed = { current: manyVariables(60) as unknown[] }
    const { view, queryClient } = renderPage(listed)

    fireEvent.keyDown(await view.findByLabelText('Actions for KEY_050'), {
      key: 'Enter',
    })
    fireEvent.click(await view.findByText('Edit'))
    const dialog = await view.findByRole('dialog')
    const box = await waitFor(() => within(dialog).getByDisplayValue(/KEY_050/))
    fireEvent.change(box, { target: { value: 'half-typed' } })

    listed.current = [variable(900, 'KEY_000'), ...manyVariables(60)]
    await act(() => queryClient.invalidateQueries())

    await waitFor(() => expect(shownKeys(view)[0]).toBe('KEY_000'))
    expect(shownKeys(view)).toHaveLength(50)
    expect(shownKeys(view)).not.toContain('KEY_050')
    // The same dialog, still on the page, not one that was taken out of it.
    expect(view.getByRole('dialog')).toBe(dialog)
    expect(within(dialog).getByDisplayValue('half-typed')).toBeTruthy()
  },
  SLOW_MACHINE_MS
)

test(
  'hiding all values also hides one revealed on a row a refresh moved off the page',
  async () => {
    const listed = { current: manyVariables(60) as unknown[] }
    const { view, queryClient, revealed } = renderPage(listed)

    fireEvent.click(await view.findByLabelText('Reveal KEY_050'))
    await view.findByText('value of KEY_050')

    listed.current = [variable(900, 'KEY_000'), ...manyVariables(60)]
    await act(() => queryClient.invalidateQueries())
    await waitFor(() => expect(shownKeys(view)).not.toContain('KEY_050'))

    fireEvent.click(view.getByLabelText('Show all values'))
    await view.findByText('value of KEY_049')
    fireEvent.click(view.getByLabelText('Hide all values'))
    await waitFor(() => expect(view.queryByText('value of KEY_049')).toBeNull())

    listed.current = manyVariables(60)
    await act(() => queryClient.invalidateQueries())
    await waitFor(() => expect(shownKeys(view)).toContain('KEY_050'))
    expect(view.queryByText('value of KEY_050')).toBeNull()
    expect(view.getByLabelText('Reveal KEY_050')).toBeTruthy()
    // Off the page, the row did not ask for its value again.
    expect(revealed.filter((key) => key === 'KEY_050')).toHaveLength(1)
  },
  SLOW_MACHINE_MS
)
