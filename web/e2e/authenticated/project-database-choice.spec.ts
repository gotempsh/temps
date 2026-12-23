// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, test } from '@playwright/test'

const services = [
  {
    id: 101,
    name: 'Shared Postgres',
    service_type: 'postgres',
    status: 'running',
  },
  { id: 102, name: 'Cache Redis', service_type: 'redis', status: 'running' },
  { id: 103, name: 'App MariaDB', service_type: 'mariadb', status: 'running' },
]
// More databases than are listed at a glance: these are found by searching.
const manyServices = [
  ...services,
  ...[1, 2, 3, 4, 5].map((index) => ({
    id: 200 + index,
    name: `Reporting Postgres ${index}`,
    service_type: 'postgres',
    status: 'running',
  })),
]
/** The databases on this server, which the console asks for a page at a time. */
const SERVER_DATABASES_API = /\/api\/external-services(\?.*)?$/
const providers = ['postgres', 'redis', 'mariadb', 'mongodb', 's3'].map(
  (service_type) => ({
    service_type,
    display_name: service_type,
    description: `Create ${service_type}`,
    color: '#333333',
    icon_url: '/favicon.ico',
  })
)

test('existing databases can be searched and linked, while creation keeps project context', async ({
  page,
}) => {
  const { projects } = await (await page.request.get('/api/projects')).json()
  const project = projects[0]
  expect(project).toBeTruthy()
  await page.route(SERVER_DATABASES_API, (route) =>
    route.fulfill({ json: manyServices })
  )
  let linked = false
  let fail = true
  await page.route(`**/api/external-services/projects/${project.id}`, (route) =>
    route.fulfill({ json: linked ? [{ service: services[2] }] : [] })
  )
  await page.route('**/api/external-services/providers/metadata', (route) =>
    route.fulfill({ json: providers })
  )
  await page.route('**/api/external-services/103/projects', (route) => {
    expect(route.request().postDataJSON()).toEqual({
      project_id: project.id,
      database_provisioning_mode: 'project_environment',
    })
    if (fail)
      return route.fulfill({
        status: 500,
        json: { detail: 'Database link failed' },
      })
    linked = true
    return route.fulfill({ json: {} })
  })
  await page.goto(`/projects/${project.slug}/storage`)
  const search = page.getByRole('textbox', {
    name: 'Search existing databases',
  })
  await search.fill('mariadb')
  await expect(page.getByText('App MariaDB', { exact: true })).toBeVisible()
  await expect(page.getByText('Shared Postgres', { exact: true })).toHaveCount(
    0
  )
  await page.getByRole('button', { name: 'Link', exact: true }).click()
  await page.getByRole('button', { name: 'Link database', exact: true }).click()
  // The shared mutation handler announces the failure once, with the
  // mutation's title and the server's detail.
  const failureToast = page.locator('[data-sonner-toast]', {
    hasText: 'Failed to link database to service',
  })
  await expect(failureToast).toHaveCount(1)
  await expect(failureToast).toContainText('Database link failed')
  await expect(
    page.getByRole('button', { name: 'Link database', exact: true })
  ).toBeEnabled()
  fail = false
  await page.getByRole('button', { name: 'Link database', exact: true }).click()
  // Linked now, and listed as such instead of offered for linking.
  await expect(
    page
      .getByRole('region', { name: 'Linked', exact: true })
      .getByText('App MariaDB', { exact: true })
  ).toBeVisible()
  await page.getByRole('button', { name: /Create database/ }).click()
  await expect(page.getByRole('menuitem')).toHaveCount(5)
  await page.getByRole('menuitem', { name: 'redis Create redis' }).click()
  await expect(page).toHaveURL(
    new RegExp(`storage/create\\?type=redis&project_id=${project.id}`)
  )
})

test('a service without databases offers every supported type, and load errors do not look empty', async ({
  page,
}) => {
  const { projects } = await (await page.request.get('/api/projects')).json()
  const project = projects[0]
  let linksFail = true
  let serverFails = true
  await page.route(SERVER_DATABASES_API, (route) =>
    serverFails
      ? route.fulfill({
          status: 500,
          json: { detail: 'Database list unavailable' },
        })
      : route.fulfill({ json: [] })
  )
  await page.route(
    `**/api/external-services/projects/${project.id}`,
    (route) =>
      linksFail
        ? route.fulfill({
            status: 500,
            json: { detail: 'Database links unavailable' },
          })
        : route.fulfill({ json: [] })
  )
  await page.route('**/api/external-services/providers/metadata', (route) =>
    route.fulfill({ json: providers })
  )
  await page.goto(`/projects/${project.slug}/storage`)
  // What the service is linked to is unknown: the page says so instead of
  // looking like a service without databases.
  await expect(page.getByText('Databases could not be loaded')).toBeVisible()
  const cards = page.getByRole('region', { name: 'Create a database' })
  await expect(cards).toHaveCount(0)
  await expect(page.getByText(/No databases are linked/)).toHaveCount(0)

  linksFail = false
  await page
    .getByRole('alert')
    .filter({ hasText: 'Databases could not be loaded' })
    .getByRole('button', { name: 'Retry', exact: true })
    .click()
  await expect(cards).toBeVisible()
  await expect(page.getByText(/No databases are linked/)).toBeVisible()
  // The databases on the server still cannot be read: linking says so on
  // its own, and what is linked and creating a database are unaffected.
  const unreadable = page.getByRole('region', {
    name: 'Link an existing database',
  })
  await expect(
    unreadable.getByText('The databases on this server could not be loaded')
  ).toBeVisible()
  serverFails = false
  await unreadable.getByRole('button', { name: 'Retry', exact: true }).click()
  // The server has no database to link: linking is not offered at all.
  await expect(unreadable).toHaveCount(0)

  await expect(cards.getByRole('link')).toHaveCount(5)
  await expect(page.getByRole('menu')).toHaveCount(0)
  await page.screenshot({
    path: '/tmp/temps-databases-empty-cards.png',
    fullPage: true,
  })
  // Each card is one link whose name is the type, its description and the
  // "Create database" affordance, so match on the description.
  await cards.getByRole('link', { name: /Create mongodb/ }).click()
  await expect(page).toHaveURL(new RegExp(`project_id=${project.id}`))
})

for (const mode of ['project', 'custom'] as const) {
  test(`linking persists ${mode} database selection`, async ({ page }) => {
    const { projects } = await (await page.request.get('/api/projects')).json()
    const project = projects[0]
    let selection: Record<string, unknown> | undefined
    await page.route(SERVER_DATABASES_API, (route) =>
      route.fulfill({ json: [services[0]] })
    )
    await page.route(
      `**/api/external-services/projects/${project.id}`,
      (route) =>
        route.fulfill({
          json: selection ? [{ service: services[0], ...selection }] : [],
        })
    )
    await page.route('**/api/external-services/101/projects', (route) => {
      selection = route.request().postDataJSON()
      return route.fulfill({ json: {} })
    })
    await page.goto(`/projects/${project.slug}/storage`)
    // Nothing is linked yet, so creating is not "a new" database.
    await expect(
      page.getByRole('region', { name: 'Create a database' })
    ).toBeVisible()
    await page.getByRole('button', { name: 'Link', exact: true }).click()
    await page
      .getByRole('radio', {
        name: mode === 'custom' ? /Custom database/ : /Database per service/,
      })
      .click()
    if (mode === 'custom') {
      await page
        .getByRole('button', { name: 'Link database', exact: true })
        .click()
      await expect(
        page.getByLabel('Database name', { exact: true })
      ).toHaveAttribute('aria-invalid', 'true')
      expect(selection).toBeUndefined()
      await page
        .getByLabel('Database name', { exact: true })
        .fill('shared_catalog')
      await page.screenshot({
        path: '/tmp/temps-database-link-modes.png',
        fullPage: true,
      })
    }
    await page
      .getByRole('button', { name: 'Link database', exact: true })
      .click()
    await expect(page.getByRole('dialog')).not.toBeVisible()
    expect(selection).toEqual({
      project_id: project.id,
      database_provisioning_mode: mode,
      ...(mode === 'custom' ? { custom_database_name: 'shared_catalog' } : {}),
    })
    await expect(
      page
        .getByText(mode === 'custom' ? /Custom database/ : /Per service/)
        .first()
    ).toBeVisible()
  })
}
