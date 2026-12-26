// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, useNavigate, type NavigateFunction } from 'react-router'
import { PresetContext } from '@/contexts/PresetContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { GitImportClone } from './GitImportClone'

installBrowserWindow()
afterEach(cleanup)

const LOOKUP = 'GET /git/public/github/example/missing'
const URL_TYPED = 'https://github.com/example/missing'

function renderAt(path: string, routes: Parameters<typeof mockApi>[0]) {
  const api = mockApi({
    'GET /git-connections': () =>
      jsonResponse({ connections: [], page: 1, per_page: 20, total_count: 0 }),
    'GET /git-providers': () => jsonResponse([]),
    ...routes,
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  let navigate!: NavigateFunction
  function Navigation() {
    navigate = useNavigate()
    return null
  }
  const go = (to: string) => act(async () => void navigate(to))
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[path]}>
        <Navigation />
        <PresetContext.Provider
          value={{
            presets: [],
            isLoading: false,
            error: null,
            getPresetBySlug: () => undefined,
          }}
        >
          <GitImportClone />
        </PresetContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  const field = () =>
    view.getByLabelText('Public repository URL') as HTMLInputElement
  const submit = () =>
    fireEvent.click(view.getByRole('button', { name: 'Continue with URL' }))
  return { api, view, field, submit, go }
}

for (const [status, body, message] of [
  [
    404,
    { title: 'Not Found', detail: 'No such repository' },
    /example\/missing was not found/,
  ],
  [
    429,
    { title: 'Too Many Requests', detail: 'Slow down' },
    /rate limit was reached/,
  ],
  [
    502,
    { title: 'Bad Gateway', detail: 'Git host is down' },
    /example\/missing: Git host is down/,
  ],
] as const) {
  test(`a lookup answered ${status} says why under the field, until the URL is edited`, async () => {
    const { view, field, submit } = renderAt('/projects/new?source=git-url', {
      [LOOKUP]: () => jsonResponse(body, status),
    })
    fireEvent.change(field(), { target: { value: URL_TYPED } })
    submit()

    const alert = await view.findByRole('alert')
    expect(alert.textContent).toMatch(message)
    expect(field().getAttribute('aria-invalid')).toBe('true')
    expect(field().getAttribute('aria-describedby')).toBe(alert.id)
    // Still on the form, with what was typed.
    expect(field().value).toBe(URL_TYPED)

    fireEvent.change(field(), { target: { value: `${URL_TYPED}2` } })
    expect(view.queryByRole('alert')).toBeNull()
    expect(field().getAttribute('aria-invalid')).toBeNull()
  })
}

test('an address that is no repository is refused without a lookup', async () => {
  const { api, view, field, submit } = renderAt(
    '/projects/new?source=git-url',
    {}
  )
  fireEvent.change(field(), { target: { value: 'https://github.com/example' } })
  submit()
  expect((await view.findByRole('alert')).textContent).toContain(
    'not a GitHub or GitLab repository URL'
  )
  expect(api.calls.some(({ path }) => path.startsWith('/git/public'))).toBe(
    false
  )
})

test('a link to a repository that is gone shows its URL next to the reason', async () => {
  const { view, field } = renderAt(
    `/projects/new?source=git-url&repo=${encodeURIComponent(URL_TYPED)}`,
    { [LOOKUP]: () => jsonResponse({ title: 'Not Found' }, 404) }
  )
  expect((await view.findByRole('alert')).textContent).toContain(
    'example/missing was not found'
  )
  expect(field().value).toBe(URL_TYPED)
})

/** Lookups that stay open until the test answers them, in the order sent. */
function heldLookups() {
  const answers: ((response: Response) => void)[] = []
  const handler = () =>
    new Promise<Response>((resolve) => {
      answers.push(resolve)
    })
  const answer = (index: number, response: Response) =>
    act(async () => {
      answers[index](response)
      await new Promise((resolve) => setTimeout(resolve, 0))
    })
  return { answers, handler, answer }
}

const LINKED = `/projects/new?source=git-url&repo=${encodeURIComponent(URL_TYPED)}`

test('a lookup overtaken by a newer one neither reports nor frees the field', async () => {
  const { answers, handler, answer } = heldLookups()
  const { view, field, go } = renderAt(LINKED, { [LOOKUP]: handler })
  await waitFor(() => expect(answers).toHaveLength(1))
  await go('/projects/new?source=browse')
  await go(LINKED)
  await waitFor(() => expect(answers).toHaveLength(2))

  await answer(0, jsonResponse({ title: 'Not Found' }, 404))
  expect(view.queryByRole('alert')).toBeNull()
  expect(field().disabled).toBe(true)

  await answer(1, jsonResponse({ title: 'Not Found' }, 404))
  expect((await view.findByRole('alert')).textContent).toContain(
    'example/missing was not found'
  )
  expect(field().disabled).toBe(false)
})

test('a lookup left behind for another source changes nothing there', async () => {
  const { answers, handler, answer } = heldLookups()
  const { view, field, go } = renderAt(LINKED, { [LOOKUP]: handler })
  await waitFor(() => expect(answers).toHaveLength(1))
  await go('/projects/new?source=browse')
  const before = view.container.innerHTML
  await answer(
    0,
    jsonResponse({
      name: 'missing',
      full_name: 'example/missing',
      owner: 'example',
      default_branch: 'main',
      stars: 0,
      forks: 0,
    })
  )
  expect(view.container.innerHTML).toBe(before)

  await go('/projects/new?source=git-url')
  expect(field().disabled).toBe(false)
})

test('going to another repository that fails leaves no form for the one before', async () => {
  const { view, field, go } = renderAt(
    `/projects/new?source=git-url&repo=${encodeURIComponent('https://github.com/example/app')}`,
    {
      'GET /git/public/github/example/app': () =>
        jsonResponse({
          name: 'app',
          full_name: 'example/app',
          owner: 'example',
          default_branch: 'main',
          stars: 0,
          forks: 0,
        }),
      [LOOKUP]: () =>
        jsonResponse({ title: 'Bad Gateway', detail: 'Git host is down' }, 502),
    }
  )
  // The first one's form is open.
  await view.findByRole('button', { name: 'Back to Git URL' })

  await go(LINKED)
  await waitFor(() => expect(field().value).toBe(URL_TYPED))
  expect(view.queryByRole('button', { name: 'Back to Git URL' })).toBeNull()
  expect((await view.findByRole('alert')).textContent).toContain(
    'example/missing: Git host is down'
  )
})
