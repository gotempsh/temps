// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  keepProjectIcons,
  rememberProjectCrumbs,
} from './BreadcrumbContext-shared'

const service = { id: 7, name: 'synthetic-api' }
const projectTrail = [
  { label: 'Projects', href: '/projects' },
  { label: 'synthetic-api', href: '/projects/synthetic-api', service },
]

test("a nested page's crumb for the same project keeps the project's icon", () => {
  // A deployment names the project by its path.
  expect(
    keepProjectIcons(projectTrail, [
      { label: 'Projects', href: '/projects' },
      { label: 'synthetic-api', href: '/projects/synthetic-api' },
      { label: 'Deployment 12' },
    ])
  ).toEqual([
    { label: 'Projects', href: '/projects' },
    { label: 'synthetic-api', href: '/projects/synthetic-api', service },
    { label: 'Deployment 12' },
  ])
  // Revenue names it by its slug, under another path.
  expect(
    keepProjectIcons(projectTrail, [
      { label: 'synthetic-api', href: '/projects/synthetic-api/project' },
    ])[0].service
  ).toBe(service)
})

test("another project's crumb does not inherit the icon", () => {
  const next = [
    { label: 'Projects', href: '/projects' },
    { label: 'synthetic-web', href: '/projects/synthetic-web' },
  ]
  expect(keepProjectIcons(projectTrail, next)).toEqual(next)
})

test('a crumb that brings its own details keeps them, and a trail with none passes through', () => {
  const other = { id: 8, name: 'synthetic-api' }
  expect(
    keepProjectIcons(projectTrail, [
      {
        label: 'synthetic-api',
        href: '/projects/synthetic-api',
        service: other,
      },
    ])[0].service
  ).toBe(other)
  const next = [{ label: 'Revenue' }]
  expect(keepProjectIcons([{ label: 'Projects' }], next)).toBe(next)
})

test('the remembered project crumbs outlive a trail that names no project', () => {
  const remembered = rememberProjectCrumbs([], projectTrail)
  expect(remembered).toEqual([projectTrail[1]])
  // A page with no project crumb (Databases) keeps what was remembered.
  expect(rememberProjectCrumbs(remembered, [{ label: 'Databases' }])).toBe(
    remembered
  )
  // A trail with its own project crumbs replaces them.
  const other = [
    {
      label: 'synthetic-web',
      href: '/projects/synthetic-web',
      service: { id: 8, name: 'synthetic-web' },
    },
  ]
  expect(rememberProjectCrumbs(remembered, other)).toEqual(other)
})
