// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { getDeploymentApiAccessQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { DeploymentApiAccessCard } from './DeploymentApiAccessCard'

installBrowserWindow()
afterEach(cleanup)

const PATH = '/projects/9/deployment-access'

const access = {
  project_id: 9,
  mode: 'full',
  chosen: false,
  features: [],
  permissions: ['*'],
  used_features: ['email'],
  available_features: [
    { feature: 'email', permissions: ['emails:send'] },
    { feature: 'flags', permissions: ['flags:read'] },
  ],
}

function renderCard() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <DeploymentApiAccessCard projectId={9} />
    </QueryClientProvider>
  )
  return { ...view, client }
}

test('hints at narrowing full access and saves the features chosen', async () => {
  const saved: unknown[] = []
  let current = access
  mockApi({
    [`GET ${PATH}`]: () => jsonResponse(current),
    [`PUT ${PATH}`]: async (request) => {
      const body = (await request.json()) as { mode: string; features: [] }
      saved.push(body)
      current = { ...current, ...body, chosen: true }
      return jsonResponse(current)
    },
  })
  const view = renderCard()
  await view.findByText(/token with full access/)
  fireEvent.click(view.getByLabelText('Chosen features'))
  // The feature the project was seen using is offered ticked.
  expect(
    (await view.findByLabelText(/^Email/)).getAttribute('data-state')
  ).toBe('checked')
  fireEvent.click(view.getByLabelText('Feature flags'))
  fireEvent.click(view.getByRole('button', { name: 'Save access' }))
  await waitFor(() =>
    expect(saved).toEqual([{ mode: 'features', features: ['email', 'flags'] }])
  )
})

test('warns before cutting off a feature in use, and refuses an empty choice', async () => {
  const saved: unknown[] = []
  mockApi({
    [`GET ${PATH}`]: () => jsonResponse(access),
    [`PUT ${PATH}`]: async (request) => {
      saved.push(await request.json())
      return jsonResponse(access)
    },
  })
  const view = renderCard()
  fireEvent.click(await view.findByLabelText('No access'))
  expect((await view.findByRole('status')).textContent).toContain('Email')
  fireEvent.click(view.getByLabelText('Chosen features'))
  fireEvent.click(await view.findByLabelText(/^Email/))
  fireEvent.click(view.getByRole('button', { name: 'Save access' }))
  await view.findByText('Choose at least one feature.')
  expect(saved).toEqual([])
})

test('an unsaved choice survives a refresh, with its warning', async () => {
  let current = { ...access, chosen: true }
  mockApi({ [`GET ${PATH}`]: () => jsonResponse(current) })
  const view = renderCard()
  fireEvent.click(await view.findByLabelText('No access'))
  await view.findByRole('status')

  // The apps are seen using another feature meanwhile.
  current = { ...current, used_features: ['email', 'flags'] }
  await act(async () => {
    await view.client.refetchQueries({
      queryKey: getDeploymentApiAccessQueryKey({ path: { project_id: 9 } }),
    })
  })
  await waitFor(() =>
    expect(view.getByRole('status').textContent).toContain('Feature flags')
  )
  expect(view.getByLabelText('No access').getAttribute('data-state')).toBe(
    'checked'
  )
  expect(
    view.getByRole('button', { name: 'Save access' }).hasAttribute('disabled')
  ).toBe(false)
})

test('says that a feature in use has no access, before anything is edited', async () => {
  mockApi({
    [`GET ${PATH}`]: () =>
      jsonResponse({
        ...access,
        mode: 'none',
        chosen: true,
        permissions: [],
        used_features: ['flags'],
      }),
  })
  const view = renderCard()
  expect((await view.findByRole('status')).textContent).toBe(
    'This project uses Feature flags, which its apps have no access to.'
  )
})

test('a failed save says why beside the save, and keeps the choice', async () => {
  mockApi({
    [`GET ${PATH}`]: () => jsonResponse(access),
    [`PUT ${PATH}`]: () =>
      jsonResponse({ detail: 'You may not give emails:send' }, 403),
  })
  const view = renderCard()
  fireEvent.click(await view.findByLabelText('Chosen features'))
  fireEvent.click(view.getByRole('button', { name: 'Save access' }))
  expect((await view.findByRole('alert')).textContent).toBe(
    'You may not give emails:send'
  )
  expect(
    view.getByLabelText('Chosen features').getAttribute('data-state')
  ).toBe('checked')
  expect(
    view.getByRole('button', { name: 'Save access' }).hasAttribute('disabled')
  ).toBe(false)
})

test('says when the access could not be read', async () => {
  mockApi({
    [`GET ${PATH}`]: () => jsonResponse({ detail: 'no' }, 500),
  })
  await renderCard().findByText('Could not load API access')
})

test('says that a new project has no access, and how to give it some', async () => {
  mockApi({
    [`GET ${PATH}`]: () =>
      jsonResponse({
        ...access,
        mode: 'none',
        chosen: true,
        permissions: [],
        used_features: [],
      }),
  })
  const view = renderCard()
  await view.findByText(/have no access to the Temps API/)
  // It is the normal state of a new project, not a warning.
  expect(view.queryByRole('status')).toBeNull()
  fireEvent.click(view.getByLabelText('Chosen features'))
  await waitFor(() =>
    expect(view.queryByText(/have no access to the Temps API/)).toBeNull()
  )
})
