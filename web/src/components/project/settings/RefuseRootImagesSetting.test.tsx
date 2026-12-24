// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type { ContainerSecurityResponse } from '@/api/client'
import { getContainerSecurityOptions } from '@/api/client/@tanstack/react-query.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { RefuseRootImagesSetting } from './RefuseRootImagesSetting'

installBrowserWindow()
afterEach(cleanup)

const PATH = '/projects/9/container-security'

function security(
  overrides: Partial<ContainerSecurityResponse> = {}
): ContainerSecurityResponse {
  return {
    allowed_capabilities: [],
    options: [],
    always_enforced: [],
    can_edit: false,
    edit_requirement: '',
    read_only_root_paths: null,
    always_writable: ['/tmp'],
    can_edit_read_only_root: true,
    refuse_root_images: false,
    ...overrides,
  }
}

function Page() {
  const { data } = useQuery(getContainerSecurityOptions({ path: { id: 9 } }))
  return data ? <RefuseRootImagesSetting projectId={9} data={data} /> : null
}

function renderPage() {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <Page />
    </QueryClientProvider>
  )
}

test('the switch saves the setting and shows what was saved', async () => {
  const bodies: unknown[] = []
  mockApi({
    [`GET ${PATH}`]: () => jsonResponse(security()),
    [`PUT ${PATH}/refuse-root-images`]: async (request) => {
      bodies.push(await request.json())
      return jsonResponse(security({ refuse_root_images: true }))
    },
  })
  const screen = renderPage()
  fireEvent.click(await screen.findByRole('switch'))
  await waitFor(() =>
    expect(screen.getByRole('switch').getAttribute('aria-checked')).toBe('true')
  )
  expect(bodies).toEqual([{ refuse_root_images: true }])
})

test('a save that fails says why and leaves the switch as it was', async () => {
  mockApi({
    [`GET ${PATH}`]: () => jsonResponse(security()),
    [`PUT ${PATH}/refuse-root-images`]: () =>
      jsonResponse({ title: 'Forbidden', detail: 'Not yours to change.' }, 403),
  })
  const screen = renderPage()
  fireEvent.click(await screen.findByRole('switch'))
  const alert = await screen.findByRole('alert')
  expect(alert.textContent).toContain('Not yours to change.')
  expect(screen.getByRole('switch').getAttribute('aria-checked')).toBe('false')
})

test('a reader sees the setting and cannot change it', async () => {
  mockApi({
    [`GET ${PATH}`]: () =>
      jsonResponse(
        security({ refuse_root_images: true, can_edit_read_only_root: false })
      ),
  })
  const toggle = (await renderPage().findByRole('switch')) as HTMLButtonElement
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect(toggle.disabled).toBe(true)
})
