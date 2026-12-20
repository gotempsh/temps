// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { useEffect } from 'react'
import { Link, MemoryRouter, Route, Routes } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { AiAssistantProvider } from '@/components/ai/AiAssistantContext'
import { ProjectRevenue } from '@/components/project/ProjectRevenue'
import { ProjectStorage } from '@/components/project/ProjectStorage'
import {
  BreadcrumbProvider,
  useBreadcrumbs,
} from '@/contexts/BreadcrumbContext'
import { DeploymentDetails } from '@/pages/DeploymentDetails'
import LogsList from '@/pages/LogsList'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { HeaderBreadcrumbs, ProjectSwitcher } from './Header'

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

// The name differs from the slug: Logs names the project by its name, the
// other pages by its slug.
const project = {
  id: 7,
  slug: 'synthetic-api',
  name: 'Synthetic API',
} as ProjectResponse

/**
 * Stands in for `ProjectDetail`: it stays mounted while its nested pages
 * change, and sets the trail with the project's details once.
 */
function ProjectLayout() {
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Projects', href: '/projects' },
      {
        label: project.slug,
        href: `/projects/${project.slug}`,
        service: { id: project.id, name: project.name },
      },
    ])
  }, [setBreadcrumbs])
  return (
    <>
      <nav>
        <Link to="/projects/synthetic-api/revenue">Open revenue</Link>
        <Link to="/projects/synthetic-api/databases">Open databases</Link>
        <Link to="/projects/synthetic-api/logs">Open logs</Link>
        <Link to="/projects/synthetic-api/deployments/12">Open deployment</Link>
      </nav>
      <Routes>
        <Route index element={null} />
        <Route path="revenue" element={<ProjectRevenue project={project} />} />
        <Route
          path="databases"
          element={<ProjectStorage project={project} />}
        />
        <Route path="logs" element={<LogsList project={project} />} />
        <Route
          path="deployments/:deploymentId"
          element={<DeploymentDetails project={project} />}
        />
      </Routes>
    </>
  )
}

function renderProject() {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/projects/synthetic-api']}>
        <AiAssistantProvider>
          <BreadcrumbProvider>
            <HeaderBreadcrumbs />
            <Routes>
              <Route path="/projects/:slug/*" element={<ProjectLayout />} />
            </Routes>
          </BreadcrumbProvider>
        </AiAssistantProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

async function expectLastCrumb(view: ReturnType<typeof render>, label: string) {
  await waitFor(() =>
    expect(
      view.container.querySelector('[aria-current="page"]')?.textContent
    ).toBe(label)
  )
}

async function expectCrumbLogo(
  view: ReturnType<typeof render>,
  label = 'synthetic-api'
) {
  await waitFor(() =>
    expect(
      view
        .getByRole('button', { name: `${label}: switch service` })
        .querySelector('img')
        ?.getAttribute('src')
    ).toBe('https://app.example.com/favicon.ico')
  )
}

for (const [page, link, lastCrumb] of [
  ['Revenue', 'Open revenue', 'Revenue'],
  ['a deployment', 'Open deployment', 'Deployment 12'],
] as const) {
  test(`opening ${page} from the project keeps the logo on the breadcrumb's project`, async () => {
    mockApi({
      'GET /deployments/latest-media': () =>
        jsonResponse({ projects: { 7: { url: 'https://app.example.com/' } } }),
    })
    const view = renderProject()
    await expectCrumbLogo(view)

    fireEvent.click(view.getByRole('link', { name: link }))
    // The nested page has replaced the trail with its own.
    await expectLastCrumb(view, lastCrumb)
    await expectCrumbLogo(view)
  })
}

test('the logo comes back on Revenue after a project page whose trail names no project', async () => {
  mockApi({
    'GET /deployments/latest-media': () =>
      jsonResponse({ projects: { 7: { url: 'https://app.example.com/' } } }),
  })
  const view = renderProject()
  await expectCrumbLogo(view)

  fireEvent.click(view.getByRole('link', { name: 'Open revenue' }))
  await expectLastCrumb(view, 'Revenue')
  await expectCrumbLogo(view)

  // Databases' trail is its own label alone: no project crumb at all.
  fireEvent.click(view.getByRole('link', { name: 'Open databases' }))
  await expectLastCrumb(view, 'Databases')
  expect(
    view.queryByRole('button', { name: 'synthetic-api: switch service' })
  ).toBeNull()

  fireEvent.click(view.getByRole('link', { name: 'Open revenue' }))
  await expectLastCrumb(view, 'Revenue')
  await expectCrumbLogo(view)
})

test('a project whose name is not its slug keeps its logo from Logs through Databases to Revenue', async () => {
  mockApi({
    'GET /deployments/latest-media': () =>
      jsonResponse({ projects: { 7: { url: 'https://app.example.com/' } } }),
  })
  const view = renderProject()
  await expectCrumbLogo(view)

  fireEvent.click(view.getByRole('link', { name: 'Open logs' }))
  await expectLastCrumb(view, 'Logs')
  await expectCrumbLogo(view, 'Synthetic API')

  fireEvent.click(view.getByRole('link', { name: 'Open databases' }))
  await expectLastCrumb(view, 'Databases')

  fireEvent.click(view.getByRole('link', { name: 'Open revenue' }))
  await expectLastCrumb(view, 'Revenue')
  await expectCrumbLogo(view)
})
