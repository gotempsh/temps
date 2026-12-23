// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { EnvironmentResponse, ProjectResponse } from '@/api/client'
import {
  ProjectEnvironmentContext,
  type ProjectEnvironmentContextValue,
} from '@/components/project-frame/project-environment-context'
import { installBrowserWindow } from '@/test/dom'
import { mockApi } from '@/test/fetch-mock'
import { MonitoringProjectHeader } from './MonitoringProjectOverview'

installBrowserWindow()
afterEach(cleanup)

const production = {
  id: 3,
  name: 'production',
  slug: 'production',
  is_preview: false,
} as EnvironmentResponse

const external = {
  id: 1,
  slug: 'synthetic',
  name: 'Synthetic',
  source_type: 'external',
} as ProjectResponse

function renderHeader(
  environments: EnvironmentResponse[],
  state: { isPending?: boolean; isError?: boolean; retry?: () => void } = {}
) {
  const bar = {
    environments,
    isPending: false,
    isError: false,
    retry: () => {},
    ...state,
    scope: 'all',
    selection: { environment: environments[0], all: false, source: 'url' },
    select: () => {},
    defaultEnvironment: environments[0],
  } as unknown as ProjectEnvironmentContextValue
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter initialEntries={['/projects/synthetic/errors']}>
        <ProjectEnvironmentContext.Provider value={bar}>
          <MonitoringProjectHeader project={external} />
        </ProjectEnvironmentContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a monitoring-only project picks the environment its pages filter by', () => {
  const view = renderHeader([production])
  const nav = view.getByRole('navigation', { name: 'Project and environment' })
  expect(nav.textContent).toContain('Synthetic')
  expect(view.getByRole('combobox', { name: 'Environment' })).toBeTruthy()
  // Only the picker: deploying is not something this project does.
  expect(view.queryByRole('button', { name: /Deploy/ })).toBeNull()
})

test('with no environments there is nothing to pick, and it says so', () => {
  const view = renderHeader([])
  expect(view.queryByRole('combobox', { name: 'Environment' })).toBeNull()
  expect(view.getByText('No environments yet')).toBeTruthy()
})

test('while environments load the picker has a placeholder, not a gap', () => {
  const view = renderHeader([], { isPending: true })
  expect(view.queryByText('No environments yet')).toBeNull()
  expect(
    view.container.querySelector('[data-slot="skeleton"], .animate-pulse')
  ).toBeTruthy()
})

test('a failed environments read offers a retry instead of hiding the picker', () => {
  let retries = 0
  const view = renderHeader([], { isError: true, retry: () => retries++ })
  expect(view.queryByText('No environments yet')).toBeNull()
  fireEvent.click(
    view.getByRole('button', { name: 'Environments failed to load · Retry' })
  )
  expect(retries).toBe(1)
})

test('an environment can be added next to where it is picked', () => {
  for (const environments of [[production], []]) {
    const view = renderHeader(environments)
    fireEvent.click(view.getByRole('button', { name: 'Add environment' }))
    expect(view.getByRole('dialog')).toBeTruthy()
    expect(view.getByLabelText('Environment name')).toBeTruthy()
    cleanup()
  }
})

test('no Add environment while environments load or failed to load', () => {
  for (const state of [{ isPending: true }, { isError: true }]) {
    const view = renderHeader([], state)
    expect(view.queryByRole('button', { name: 'Add environment' })).toBeNull()
    cleanup()
  }
})

test("the project's icon stands before its name, and an external project asks for no deployment media", async () => {
  const api = mockApi({})
  const view = renderHeader([production])
  const heading = view.getByRole('heading', { level: 1, name: 'Synthetic' })
  const icon = heading.previousElementSibling
  expect(icon?.getAttribute('aria-hidden')).toBe('true')
  // Nothing of its own is deployed, so the icon falls back to the initial.
  expect(icon?.textContent).toBe('S')
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(api.calls).toEqual([])
})
