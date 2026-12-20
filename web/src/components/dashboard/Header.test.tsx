// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ProjectSwitcher } from './Header'

installBrowserWindow()
afterEach(cleanup)

function crumb(service?: Parameters<typeof ProjectSwitcher>[0]['service']) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter>
        <ProjectSwitcher
          currentSlug="synthetic-api"
          label="synthetic-api"
          service={service}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test("the breadcrumb's project segment shows the project's logo before its name", async () => {
  mockApi({
    'GET /deployments/latest-media': () =>
      jsonResponse({ projects: { 7: { url: 'https://app.example.com/' } } }),
  })
  const view = crumb({ id: 7, name: 'synthetic-api' })
  const button = view.getByRole('button', {
    name: 'synthetic-api: switch service',
  })
  await waitFor(() =>
    expect(
      button.firstElementChild?.querySelector('img')?.getAttribute('src')
    ).toBe('https://app.example.com/favicon.ico')
  )
  expect(button.firstElementChild?.nextElementSibling?.textContent).toBe(
    'synthetic-api'
  )
})

test('a crumb that names no project keeps to its label', () => {
  const api = mockApi({})
  const view = crumb()
  const button = view.getByRole('button', {
    name: 'synthetic-api: switch service',
  })
  expect(button.querySelector('img')).toBeNull()
  expect(button.firstElementChild?.textContent).toBe('synthetic-api')
  expect(api.calls).toEqual([])
})
