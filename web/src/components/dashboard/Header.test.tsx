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
  type BreadcrumbItem,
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

/** Sets a fixed trail, as the reachability page under a project does. */
function TrailPage({ trail }: { trail: BreadcrumbItem[] }) {
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => setBreadcrumbs(trail), [setBreadcrumbs, trail])
  return null
}

// An environment that shares the project's slug, in the trail of the page
// that makes it reachable.
const reachabilityTrail: BreadcrumbItem[] = [
  { label: 'Projects', href: '/projects' },
  { label: 'synthetic-api', href: '/projects/synthetic-api' },
  { label: 'Environments', href: '/projects/synthetic-api/environments' },
  {
    label: 'synthetic-api',
    href: '/projects/synthetic-api/environments?environment=3',
  },
  { label: 'Make it reachable' },
]

/**
 * Stands in for `ProjectDetail`: it stays mounted while its nested pages
 * change, and sets its trail (optionally under a group) once.
 */
function ProjectLayout({ groupName }: { groupName?: string }) {
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Projects', href: '/projects' },
      ...(groupName ? [{ label: groupName, href: '/groups/synthetic' }] : []),
      { label: project.slug, href: `/projects/${project.slug}` },
    ])
  }, [setBreadcrumbs, groupName])
  return (
    <>
      <nav>
        <Link to="/projects/synthetic-api/revenue">Open revenue</Link>
        <Link to="/projects/synthetic-api/databases">Open databases</Link>
        <Link to="/projects/synthetic-api/logs">Open logs</Link>
        <Link to="/projects/synthetic-api/deployments/12">Open deployment</Link>
        <Link to="/projects/synthetic-api/reachable">Open reachability</Link>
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
        <Route
          path="reachable"
          element={<TrailPage trail={reachabilityTrail} />}
        />
      </Routes>
    </>
  )
}

function renderProject(groupName?: string) {
  mockApi({
    'GET /projects/by-slug/synthetic-api': () => jsonResponse(project),
    'GET /deployments/latest-media': () =>
      jsonResponse({ projects: { 7: { url: 'https://app.example.com/' } } }),
  })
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
              <Route
                path="/projects/:slug/*"
                element={<ProjectLayout groupName={groupName} />}
              />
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

/** The `src` of each project switcher's logo, in trail order. */
function switcherLogos(view: ReturnType<typeof render>, label: string) {
  return view
    .getAllByRole('button', { name: `${label}: switch service` })
    .map((button) => button.querySelector('img')?.getAttribute('src') ?? null)
}

const logo = 'https://app.example.com/favicon.ico'

async function expectCrumbLogo(
  view: ReturnType<typeof render>,
  label = 'synthetic-api'
) {
  await waitFor(() => expect(switcherLogos(view, label)).toEqual([logo]))
}

test("the project's crumb shows its logo on every page under it, whatever each page names it", async () => {
  const view = renderProject()
  await expectCrumbLogo(view)

  // Logs names the project by its name.
  fireEvent.click(view.getByRole('link', { name: 'Open logs' }))
  await expectLastCrumb(view, 'Logs')
  await expectCrumbLogo(view, 'Synthetic API')

  // Databases names no project at all.
  fireEvent.click(view.getByRole('link', { name: 'Open databases' }))
  await expectLastCrumb(view, 'Databases')
  expect(view.queryByRole('button', { name: /switch service/ })).toBeNull()

  // Revenue names it by its slug, under another path.
  fireEvent.click(view.getByRole('link', { name: 'Open revenue' }))
  await expectLastCrumb(view, 'Revenue')
  await expectCrumbLogo(view)

  fireEvent.click(view.getByRole('link', { name: 'Open deployment' }))
  await expectLastCrumb(view, 'Deployment 12')
  await expectCrumbLogo(view)
})

test("an environment crumb that shares the project's slug gets no logo", async () => {
  const view = renderProject()
  await expectCrumbLogo(view)

  fireEvent.click(view.getByRole('link', { name: 'Open reachability' }))
  await expectLastCrumb(view, 'Make it reachable')
  // Both crumbs read as the project's switcher; only the project's has the logo.
  await waitFor(() =>
    expect(switcherLogos(view, 'synthetic-api')).toEqual([logo, null])
  )
})

test("a group named like the project's slug gets no logo", async () => {
  const view = renderProject('synthetic-api')
  await waitFor(() =>
    expect(switcherLogos(view, 'synthetic-api')).toEqual([null, logo])
  )
})
