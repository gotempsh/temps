// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { act, cleanup, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { BreadcrumbProvider } from './BreadcrumbContext-components'
import {
  type BreadcrumbContextType,
  type BreadcrumbItem,
  useBreadcrumbs,
} from './BreadcrumbContext-shared'

installBrowserWindow()
afterEach(cleanup)

/** Renders the provider and returns a way to set trails and read the last. */
function renderProvider() {
  let context: BreadcrumbContextType | undefined
  function Probe() {
    context = useBreadcrumbs()
    return null
  }
  render(
    <BreadcrumbProvider>
      <Probe />
    </BreadcrumbProvider>
  )
  return (items: BreadcrumbItem[]) => {
    act(() => context?.setBreadcrumbs(items))
    return context?.breadcrumbs ?? []
  }
}

const api = { id: 7, name: 'Synthetic API' }

test('a project whose name is not its slug keeps its logo from Logs through Databases to Revenue', () => {
  const show = renderProvider()
  // The project's page: its slug, with its details.
  show([
    { label: 'Projects', href: '/projects' },
    { label: 'synthetic-api', href: '/projects/synthetic-api', service: api },
  ])
  // Logs names the project by its name, under its path.
  expect(
    show([
      { label: 'Projects', href: '/projects' },
      { label: 'Synthetic API', href: '/projects/synthetic-api' },
      { label: 'Logs' },
    ])[1].service
  ).toBe(api)
  // Databases names no project.
  show([{ label: 'Databases' }])
  // Revenue names it by its slug, under another path.
  expect(
    show([
      { label: 'Projects', href: '/projects' },
      { label: 'synthetic-api', href: '/projects/synthetic-api/project' },
      { label: 'Revenue' },
    ])[1].service
  ).toBe(api)
})

test("a project page's loading placeholder never passes one project's logo to another", () => {
  const show = renderProvider()
  const alpha = { id: 7, name: 'alpha' }
  show([
    { label: 'Projects', href: '/projects' },
    { label: 'alpha', href: '/projects/alpha', service: alpha },
  ])
  show([{ label: 'Projects' }])
  // alpha again, unresolved: the placeholder label under alpha's path.
  expect(
    show([
      { label: 'Projects', href: '/projects' },
      { label: 'Service details', href: '/projects/alpha' },
    ])[1].service
  ).toBe(alpha)
  show([{ label: 'Projects' }])
  // beta, unresolved: the same placeholder label under beta's path.
  expect(
    show([
      { label: 'Projects', href: '/projects' },
      { label: 'Service details', href: '/projects/beta' },
    ])[1].service
  ).toBeUndefined()
})
