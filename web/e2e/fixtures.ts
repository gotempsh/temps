// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  test as base,
  expect,
  type Page,
  type TestInfo,
} from '@playwright/test'

/**
 * Shared fixtures. The important one is `consoleErrors`: every test collects
 * browser-side errors and asserts the list is empty at the end.
 *
 * That assertion is the whole point of this suite. A console that boots to a
 * blank page still serves HTTP 200 and still type-checks -- the only place the
 * failure is visible is the browser console, which nothing in CI was reading.
 */

/**
 * Messages that are noise rather than defects. Keep this list SHORT and
 * specific; every entry is a hole in the net.
 *
 * Nothing React-related may ever be added here -- see `isAlwaysFatal`.
 */
const IGNORED_CONSOLE_PATTERNS: RegExp[] = [
  // Benign browser-internal warning, fires on any resizable layout. Not a bug:
  // https://developer.mozilla.org/en-US/docs/Web/API/ResizeObserver
  /ResizeObserver loop (limit exceeded|completed with undelivered notifications)/,
  // Chrome logs every non-2xx subresource as
  //   "Failed to load resource: the server responded with a status of 404 (Not Found)"
  // with NO URL in the message text, so these entries cannot be triaged or
  // allowlisted individually -- you cannot tell a broken endpoint from an
  // optional avatar. They are covered properly by the `httpFailures` fixture
  // below, which sees the request URL. Filtering them here is what keeps this
  // list from degrading into "ignore all 4xx".
  /^Failed to load resource:/,
]

/**
 * HTTP responses that are expected and carry no signal.
 *
 * Unlike the console patterns above these match on the request URL, so they can
 * be precise about which endpoint is allowed to fail and why.
 */
const EXPECTED_HTTP_FAILURES: { pattern: RegExp; why: string }[] = [
  {
    // The console optimistically asks for a per-project favicon; projects
    // without one legitimately 404. Not user-visible.
    pattern: /\/api\/projects\/\d+\/favicon/,
    why: 'per-project favicon is optional',
  },
  {
    // A signed-out visitor's first paint probes the session endpoints before it
    // knows there is no session. That is the auth layer working.
    pattern: /\/api\/(user\/me|presets|projects)\b/,
    why: 'unauthenticated session probe on first paint',
  },
]

export function isExpectedHttpFailure(status: number, url: string): boolean {
  if (status === 401 || status === 403) {
    return EXPECTED_HTTP_FAILURES.some((entry) => entry.pattern.test(url))
  }
  if (status === 404) {
    return EXPECTED_HTTP_FAILURES.some((entry) => entry.pattern.test(url))
  }
  return false
}

/**
 * Failures that are never acceptable, regardless of the ignore list above.
 * `Minified React error #527` (the react/react-dom mismatch from #504) lands
 * here, as does any hook-order or hydration violation.
 */
function isAlwaysFatal(message: string): boolean {
  return /minified react error|invalid hook call|rendered more hooks|hydrat|is not a function|undefined is not an object/i.test(
    message
  )
}

export function isRealConsoleError(message: string): boolean {
  if (isAlwaysFatal(message)) return true
  return !IGNORED_CONSOLE_PATTERNS.some((pattern) => pattern.test(message))
}

export const test = base.extend<{
  consoleErrors: string[]
  httpFailures: string[]
}>({
  consoleErrors: async ({ page }, use) => {
    const errors: string[] = []

    // Uncaught exceptions -- this is where React error #527 surfaces.
    page.on('pageerror', (error) => errors.push(`pageerror: ${error.message}`))
    page.on('console', (message) => {
      if (message.type() !== 'error') return
      const text = message.text()
      if (isRealConsoleError(text)) errors.push(`console.error: ${text}`)
    })

    await use(errors)

    // Asserting here rather than in each spec means a test cannot silently
    // forget to check. If a spec needs to tolerate an error it must splice it
    // out of the array explicitly, which is visible in review.
    expect(errors, 'browser reported errors during this test').toEqual([])
  },

  /**
   * Unexpected HTTP failures, with URLs -- opt-in, and NOT auto-asserted.
   *
   * Whether a given 4xx is a bug depends entirely on what the spec was doing,
   * so the assertion belongs in the spec rather than here.
   */
  httpFailures: async ({ page }, use) => {
    const failures: string[] = []
    page.on('response', (response) => {
      const status = response.status()
      if (status < 400) return
      const url = response.url()
      if (isExpectedHttpFailure(status, url)) return
      failures.push(`${status} ${url}`)
    })
    await use(failures)
  },
})

export { expect }

/**
 * Asserts the SPA actually mounted, as opposed to merely serving its shell.
 *
 * `curl` cannot tell these apart: index.html is byte-identical whether React
 * boots or dies. `#root` having children is the cheapest honest signal.
 */
export async function expectAppMounted(page: Page): Promise<void> {
  const root = page.locator('#root')
  await expect(root, 'the SPA root should exist').toHaveCount(1)
  await expect(
    root.locator(':scope > *'),
    'the SPA root should have mounted children -- an empty #root is the blank-page failure from issue #504'
  ).not.toHaveCount(0)
}

/**
 * The alerts of the page itself. App-wide banners (a missing certificate
 * contact, a low disk) are alerts too and depend on the instance, so a bare
 * `getByRole('alert')` finds them as well.
 */
export function pageAlert(page: Page) {
  return page.locator('[data-console-scroll]').getByRole('alert')
}

/** Credentials come from the CI job env; the defaults match `e2e-tests.yml`. */
export const ADMIN_EMAIL =
  process.env.E2E_EMAIL ?? process.env.ADMIN_EMAIL ?? 'admin@localho.st'
export const ADMIN_PASSWORD =
  process.env.E2E_PASSWORD ?? process.env.ADMIN_PASSWORD ?? 'E2eTestPass123!'

/** Performs a UI login. Used by the setup project and by the auth spec. */
export async function login(
  page: Page,
  email = ADMIN_EMAIL,
  password = ADMIN_PASSWORD
) {
  await page.goto('/login')
  await page.getByLabel('Email').fill(email)
  await page.getByLabel('Password').fill(password)
  await page.getByRole('button', { name: 'Sign in', exact: true }).click()
}

/**
 * URL matchers.
 *
 * These are RegExps rather than Playwright's glob strings on purpose: when
 * `baseURL` is configured, a glob is resolved *relative to it*, so the natural
 * -looking `waitForURL('** /projects')` never matches `http://host/projects`
 * and fails with an unhelpful 30s timeout. Regexes match the full URL directly.
 */
export const URL_PROJECTS = /\/projects(?:[?#]|$)/
export const URL_LOGIN = /\/login(?:[?#]|$)/
export const urlForProject = (name: string) =>
  new RegExp(`/projects/${name}(?:[/?#]|$)`)

/**
 * Generates a resource name that is unique across parallel workers, retries,
 * and CI shards -- not just across runs.
 *
 * The CI run id alone (the pattern this replaces) is identical for every
 * worker in one job, so two workers creating similarly-prefixed resources in
 * the same run collide the moment `fullyParallel` is on. Mixing in
 * `parallelIndex` (unique per concurrently-running worker) and a short random
 * suffix (unique per call, so retries of the same test in the same worker
 * still get a fresh name) closes both gaps.
 */
export function uniqueSlug(prefix: string, testInfo: TestInfo): string {
  const worker = testInfo.parallelIndex
  const retry = testInfo.retry
  const rand = Math.random().toString(36).slice(2, 8)
  return `${prefix}-${worker}-${retry}-${rand}`.toLowerCase().slice(0, 32)
}

/**
 * Route-mock data for the projects list (`/projects`), which lists project
 * groups ("Projects") and the services outside them ("Services").
 *
 * The page asks `GET /project-groups` first and then `GET /projects`, adding
 * `ungrouped=true` once any group exists (grouped services show inside their
 * group's card instead) and `search=` for the filter box. The helpers below
 * answer the way the server does, so a spec that mocks them still exercises
 * the page's real request logic rather than a canned list.
 */
export const PROJECTS_LIST_API = /\/api\/projects(?:\?|$)/
export const PROJECT_GROUPS_LIST_API = /\/api\/project-groups(?:\?|$)/

export interface ServiceFixture {
  id: number
  name: string
  slug: string
  source_type: string
  project_type: string
  hosting: 'hosted' | 'external'
  main_branch: string
  directory: string
  preset: string
  created_at: number
  updated_at: number
  deployment_config: Record<string, unknown>
  last_deployment: number | null
}

export function serviceFixture(id: number, name: string): ServiceFixture {
  return {
    id,
    name,
    slug: name.toLowerCase().replace(/ /g, '-'),
    source_type: 'git',
    project_type: 'app',
    hosting: 'hosted',
    main_branch: 'main',
    directory: '.',
    preset: 'nextjs',
    created_at: 1788951600,
    updated_at: 1788951600,
    deployment_config: {},
    last_deployment: null,
  }
}

export interface GroupFixture {
  id: number
  name: string
  slug: string
  description: null
  repository: null
  created_at: string
  updated_at: string
  projects: {
    id: number
    name: string
    slug: string
    directory: string
    hosting: 'hosted' | 'external'
    inherits_repository: boolean
    last_deployment: string | null
    main_branch: string
    preset: string
    project_type: string
    repo_name: string
    repo_owner: string
    source_type: string
  }[]
}

export function groupFixture(
  id: number,
  name: string,
  members: ServiceFixture[] = []
): GroupFixture {
  return {
    id,
    name,
    slug: name.toLowerCase().replace(/ /g, '-'),
    description: null,
    repository: null,
    created_at: '2026-09-01T00:00:00Z',
    updated_at: '2026-09-01T00:00:00Z',
    projects: members.map((service) => ({
      id: service.id,
      name: service.name,
      slug: service.slug,
      directory: service.directory,
      hosting: service.hosting,
      inherits_repository: false,
      last_deployment: null,
      main_branch: service.main_branch,
      preset: service.preset,
      project_type: service.project_type,
      repo_name: '',
      repo_owner: '',
      source_type: service.source_type,
    })),
  }
}

/** `GET /project-groups` body: every group on one page. */
export function projectGroupsListBody(groups: GroupFixture[]) {
  return { groups, page: 1, page_size: 100, total: groups.length }
}

/**
 * `GET /projects` body for `url`, honouring `search` (case-insensitive name or
 * slug), `ungrouped=true` (leave out services that belong to a group) and
 * `page`/`per_page`.
 */
export function servicesListBody(
  url: URL,
  services: ServiceFixture[],
  groups: GroupFixture[] = []
) {
  const search = url.searchParams.get('search')?.trim().toLowerCase()
  const grouped = new Set(
    groups.flatMap((group) => group.projects.map((member) => member.id))
  )
  const matching = services.filter(
    (service) =>
      (url.searchParams.get('ungrouped') !== 'true' ||
        !grouped.has(service.id)) &&
      (!search ||
        service.name.toLowerCase().includes(search) ||
        service.slug.toLowerCase().includes(search))
  )
  const page = Number(url.searchParams.get('page') ?? '1')
  const perPage = Number(url.searchParams.get('per_page') ?? '20')
  return {
    projects: matching.slice((page - 1) * perPage, page * perPage),
    total: matching.length,
    page,
    per_page: perPage,
  }
}

/**
 * An empty, well-formed answer to what the console's shell asks on every
 * page: the sidebar's projects and groups, the health and icon it shows
 * beside the open service, the header's operations, and the rules the
 * banner above it warns about. Every page of a service also asks for its
 * deployments, to know whether to introduce a first one.
 *
 * A spec that stubs every request with one default body asks this first, so
 * the shell renders as it does on an install with nothing in it. A body of
 * the wrong shape makes the sidebar, the header or the whole page fail, and
 * their error panels then cover, push down or replace what is under test.
 */
export function emptyShellBody(url: URL): unknown {
  const path = url.pathname.replace(/^\/api/, '')
  if (path === '/project-groups') return projectGroupsListBody([])
  if (path === '/projects') return servicesListBody(url, [])
  if (path === '/operations')
    return {
      operations: [],
      total: 0,
      running_count: 0,
      page: 1,
      page_size: 20,
    }
  if (
    path === '/monitors-health/projects' ||
    path === '/deployments/latest-media'
  )
    return { projects: {} }
  if (path === '/settings/unenforced-rules') return { rules: [] }
  if (/^\/projects\/\d+\/deployments$/.test(path))
    return { deployments: [], total: 0, page: 1, per_page: 10 }
  return undefined
}
