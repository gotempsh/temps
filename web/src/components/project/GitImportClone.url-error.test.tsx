// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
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
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[path]}>
        <GitImportClone />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const field = () =>
    view.getByLabelText('Public repository URL') as HTMLInputElement
  const submit = () =>
    fireEvent.click(view.getByRole('button', { name: 'Continue with URL' }))
  return { api, view, field, submit }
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
