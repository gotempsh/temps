// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  MutationCache,
  QueryClient,
  QueryClientProvider,
} from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { MemoryRouter, useLocation } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { ShieldProposalsPage } from './ShieldProposalsPage'

installBrowserWindow()
afterEach(cleanup)

const LIST = 'GET /settings/shield/proposals'

const PROPOSAL = {
  id: 41,
  kind: 'ip',
  subject: '203.0.113.7',
  verdict: 'block',
  reason: 'exploit CVE-2021-41773',
  hits: 3,
  first_seen: '2026-10-27T09:00:00Z',
  last_seen: '2026-10-27T10:00:00Z',
  expires_at: '2026-11-03T10:00:00Z',
  state: 'review',
  status: 'pending',
  decided_at: null,
  decided_by: null,
  ban: null,
}

/** The same address after its second automatic ban, still running. */
const BANNED = {
  ...PROPOSAL,
  state: 'active',
  ban: {
    verdict: 'challenge',
    since: '2026-10-27T10:00:00Z',
    until: new Date(Date.now() + 5 * 3_600_000).toISOString(),
    offences: 2,
  },
}

const FINGERPRINT = {
  ...PROPOSAL,
  id: 42,
  kind: 'ja4',
  subject: 't13d1516h2_8daaf6152771_02713d6af862',
  verdict: 'challenge',
  reason: 'exploits from 20 addresses',
  hits: 20,
}

/** A page as the server sends it. */
function page(
  items: unknown[],
  { total = items.length, page = 1, page_size = 25 } = {}
) {
  return jsonResponse({ items, total, page, page_size })
}

/** The API with the Shield settings the page also reads. */
function mockPage(
  routes: Parameters<typeof mockApi>[0],
  { learning = true, autoBan = true } = {}
) {
  return mockApi({
    'GET /settings/shield': () =>
      jsonResponse({
        share_observations: learning,
        auto_ban: {
          enabled: autoBan,
          probe_threshold: 5,
          first_ban_minutes: 60,
          backoff_multiplier: 24,
          max_ban_minutes: 10080,
          forget_after_days: 30,
        },
      }),
    ...routes,
  })
}

/** Shows the address bar, so a test can read what the page put in it. */
function Location() {
  const location = useLocation()
  return <output aria-label="location">{location.search}</output>
}

function renderPage(path = '/settings/shield-proposals') {
  const failures: string[] = []
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
    // What App.tsx's handler announces: the authored title.
    mutationCache: new MutationCache({
      onError: (_error, _variables, _context, mutation) => {
        failures.push(String(mutation.meta?.errorTitle))
      },
    }),
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[path]}>
        <BreadcrumbProvider>
          <ShieldProposalsPage />
          <Location />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  const location = () => view.getByRole('status', { name: 'location' })
  return { view, failures, location }
}

type ListName = 'To review' | 'Active bans' | 'Ended bans' | 'Rejected' | 'All'

/** The tabs that choose which list the page shows. */
function lists(view: ReturnType<typeof render>) {
  return within(view.getByRole('tablist', { name: 'Show proposals' }))
}

/** Opens a list from its tab, as a pointer would. */
async function chooseFilter(view: ReturnType<typeof render>, label: ListName) {
  await act(async () => {
    // Radix selects a tab on the mouse button going down.
    fireEvent.mouseDown(lists(view).getByRole('tab', { name: label }), {
      button: 0,
      ctrlKey: false,
    })
  })
}

/** The list the page shows, by its tab. */
function shownList(view: ReturnType<typeof render>) {
  return lists(view).getByRole('tab', { selected: true }).textContent
}

/** Moves to the next page with the pager's own button. */
async function nextPage(view: ReturnType<typeof render>) {
  await act(async () => {
    fireEvent.click(view.getAllByRole('button', { name: 'Next page' })[0])
  })
}

/** The query string of the newest list request. */
function latest(requests: URL[]): Record<string, string> | undefined {
  const queries = listQueries(requests)
  return queries[queries.length - 1]
}

/** Requests the list was sent, with their query strings. */
function listQueries(requests: URL[]) {
  return requests.map((url) => Object.fromEntries(url.searchParams))
}

test('a proposal is approved and leaves the review list', async () => {
  let state = 'review'
  const requests: URL[] = []
  const api = mockPage({
    [LIST]: (request) => {
      const url = new URL(request.url)
      requests.push(url)
      const wanted = url.searchParams.get('state')
      return page(
        [{ ...PROPOSAL, state }].filter(
          (row) => !wanted || row.state === wanted
        )
      )
    },
    'POST /settings/shield/proposals/41/approve': () => {
      state = 'active'
      return jsonResponse({ ...PROPOSAL, state, status: 'approved' })
    },
  })
  const { view } = renderPage()

  await view.findByText('203.0.113.7')
  expect(listQueries(requests)[0]).toEqual({
    state: 'review',
    page: '1',
    page_size: '25',
  })
  view.getAllByText('exploit CVE-2021-41773')
  fireEvent.click(view.getByRole('button', { name: 'Approve 203.0.113.7' }))

  await view.findByText('No proposals to review')
  expect(api.called('POST', '/settings/shield/proposals/41/approve')).toBe(true)
  expect(api.called('POST', '/settings/shield/proposals/41/reject')).toBe(false)
  api.restore()
})

test('an approved ban can be lifted, and offers no second approval', async () => {
  const api = mockPage({
    // The server answers whatever the filter; the row's state drives the buttons.
    [LIST]: () => page([{ ...PROPOSAL, state: 'active', status: 'approved' }]),
    'POST /settings/shield/proposals/41/reject': () =>
      jsonResponse({ ...PROPOSAL, state: 'rejected', status: 'rejected' }),
  })
  const { view } = renderPage()

  await view.findAllByText(/^Approved, ends/)
  expect(view.queryByRole('button', { name: 'Approve 203.0.113.7' })).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Unban 203.0.113.7' }))
  await waitFor(() =>
    expect(api.called('POST', '/settings/shield/proposals/41/reject')).toBe(
      true
    )
  )
  api.restore()
})

test('with learning off, the page says no ban applies', async () => {
  const api = mockPage({ [LIST]: () => page([PROPOSAL]) }, { learning: false })
  const { view } = renderPage()

  await view.findByText('203.0.113.7')
  await view.findByText('Learning is off')
  view.getByText(/No ban here applies/)
  expect(
    view
      .getByRole('link', { name: 'Learn from attacks across all services' })
      .getAttribute('href')
  ).toBe('/settings/security#shield')
  api.restore()
})

test('with learning on, there is no warning', async () => {
  const api = mockPage({ [LIST]: () => page([PROPOSAL]) })
  const { view } = renderPage()

  await view.findByText('203.0.113.7')
  expect(view.queryByText('Learning is off')).toBeNull()
  api.restore()
})

test('the filter asks the server for that state, from the first page', async () => {
  const requests: URL[] = []
  const api = mockPage({
    [LIST]: (request) => {
      const url = new URL(request.url)
      requests.push(url)
      const wanted = url.searchParams.get('state')
      return wanted === 'active' ? page([BANNED]) : page([PROPOSAL])
    },
  })
  const { view, location } = renderPage()
  await view.findByText('203.0.113.7')

  await chooseFilter(view, 'Active bans')
  await waitFor(() => expect(location().textContent).toBe('?state=active'))

  await view.findAllByText(/^Automatic ban 2, ends in/)
  expect(latest(requests)).toEqual({
    state: 'active',
    page: '1',
    page_size: '25',
  })
  // The rows are the selected tab's panel, and only that tab points at it.
  const panel = view.getByRole('tabpanel', { name: 'Active bans' })
  within(panel).getAllByText(/^Automatic ban 2, ends in/)
  const tabs = lists(view).getAllByRole('tab')
  expect(tabs.map((tab) => tab.getAttribute('aria-controls'))).toEqual([
    null,
    panel.id,
    null,
    null,
    null,
  ])

  await chooseFilter(view, 'All')
  await waitFor(() => expect(latest(requests)?.state).toBeUndefined())
  api.restore()
})

test('a failed approval keeps the row, says why, and lets you try again', async () => {
  let listed = 0
  const api = mockPage({
    [LIST]: () => {
      listed++
      return page([PROPOSAL])
    },
    'POST /settings/shield/proposals/41/approve': () =>
      jsonResponse(
        { title: 'Internal Server Error', detail: 'database unavailable' },
        500
      ),
  })
  const { view, failures } = renderPage()
  await view.findByText('203.0.113.7')
  const before = listed

  const approve = view.getByRole('button', { name: 'Approve 203.0.113.7' })
  fireEvent.click(approve)
  await waitFor(() =>
    expect(failures).toEqual(['Failed to approve the proposal'])
  )
  // Nothing changed, so the list is not read again, and the row is still
  // there to decide.
  expect(listed).toBe(before)
  view.getByText('203.0.113.7')
  await waitFor(() => expect(approve.hasAttribute('disabled')).toBe(false))
  api.restore()
})

test('an address stays on one line and a fingerprint may wrap', async () => {
  const api = mockPage({ [LIST]: () => page([PROPOSAL, FINGERPRINT]) })
  const { view } = renderPage()

  const address = await view.findByText('203.0.113.7')
  expect(address.className).toContain('whitespace-nowrap')
  view.getByText('Address')
  const fingerprint = view.getByText(FINGERPRINT.subject)
  expect(fingerprint.className).toContain('[overflow-wrap:anywhere]')
  view.getByText('JA4 fingerprint')
  view.getByRole('button', { name: `Approve ${FINGERPRINT.subject}` })
  api.restore()
})

test('an automatic ban says what it does and how long, and can be kept', async () => {
  const api = mockPage({
    [LIST]: () => page([BANNED]),
    'POST /settings/shield/proposals/41/approve': () =>
      jsonResponse({ ...BANNED, status: 'approved', verdict: 'challenge' }),
  })
  const { view } = renderPage('/settings/shield-proposals?state=active')

  await view.findByText('203.0.113.7')
  // What the ban does, not the harsher verdict it was proposed with.
  expect(view.getAllByText('challenge').length).toBeGreaterThan(0)
  expect(view.queryByText('block')).toBeNull()
  expect(view.getAllByText(/^Automatic ban 2, ends in/).length).toBeGreaterThan(
    0
  )
  view.getByRole('button', { name: 'Unban 203.0.113.7' })
  // Keeping it keeps the challenge, and the hint says so.
  const keep = view.getByRole('button', { name: 'Keep banned 203.0.113.7' })
  expect(keep.getAttribute('title')).toMatch(/^Challenge it until /)
  fireEvent.click(keep)
  await waitFor(() =>
    expect(api.called('POST', '/settings/shield/proposals/41/approve')).toBe(
      true
    )
  )
  api.restore()
})

test('always allow is one menu away', async () => {
  let listed = 0
  const api = mockPage({
    [LIST]: () => {
      listed++
      return page(listed === 1 ? [BANNED] : [])
    },
    'POST /settings/shield/proposals/41/allow': () =>
      jsonResponse({
        proposal: { ...BANNED, state: 'rejected', status: 'rejected' },
        entry: { id: 7, network: '203.0.113.7/32', verdict: 'allow' },
      }),
  })
  const { view } = renderPage('/settings/shield-proposals?state=active')
  const more = await view.findByRole('button', { name: 'More for 203.0.113.7' })
  await act(async () => {
    fireEvent.pointerDown(more, {
      button: 0,
      ctrlKey: false,
      pointerType: 'mouse',
    })
  })
  fireEvent.click(await view.findByRole('menuitem', { name: 'Always allow' }))
  await view.findByText('Nobody is banned')
  expect(api.called('POST', '/settings/shield/proposals/41/allow')).toBe(true)
  api.restore()
})

test('several are decided at once, and only those on the page', async () => {
  let sent: unknown = null
  const api = mockPage({
    [LIST]: () => page(sent ? [] : [PROPOSAL, FINGERPRINT]),
    'POST /settings/shield/proposals/decide': async (request) => {
      sent = await request.json()
      return jsonResponse({ decided: [PROPOSAL, FINGERPRINT], missing: [] })
    },
  })
  const { view } = renderPage()
  await view.findByText('203.0.113.7')
  expect(view.queryByText(/selected$/)).toBeNull()

  fireEvent.click(view.getByRole('checkbox', { name: 'Select 203.0.113.7' }))
  view.getByText('1 selected')
  const all = view.getByRole('checkbox', { name: 'Select this page' })
  expect(all.getAttribute('aria-checked')).toBe('mixed')
  fireEvent.click(all)
  view.getByText('2 selected')
  fireEvent.click(view.getByRole('button', { name: 'Reject selected' }))

  await view.findByText('No proposals to review')
  expect(sent).toEqual({ proposal_ids: [41, 42], status: 'rejected' })
  expect(view.queryByText(/selected$/)).toBeNull()
  api.restore()
})

test('with automatic bans off, the page says how to set them up', async () => {
  const api = mockPage({ [LIST]: () => page([PROPOSAL]) }, { autoBan: false })
  const { view } = renderPage()
  const link = await view.findByRole('link', { name: 'Set up automatic bans' })
  expect(link.getAttribute('href')).toBe('/settings/security#shield')
  api.restore()
})

test('pages and the search go to the server, and a search starts at page 1', async () => {
  const requests: URL[] = []
  // Page n holds 198.51.10n.1 to .25.
  const rows = (at: number) =>
    Array.from({ length: 25 }, (_, i) => ({
      ...PROPOSAL,
      id: at * 100 + i,
      subject: `198.51.${100 + at}.${i + 1}`,
    }))
  const api = mockPage({
    [LIST]: (request) => {
      const url = new URL(request.url)
      requests.push(url)
      const at = Number(url.searchParams.get('page'))
      if (url.searchParams.get('q')) {
        return page([{ ...PROPOSAL, subject: '198.51.100.120' }])
      }
      return page(rows(at), { total: 130, page: at })
    },
  })
  const { view } = renderPage()
  await view.findByText('198.51.101.1')
  expect(view.getAllByText(/of 130/).length).toBeGreaterThan(0)

  await nextPage(view)
  await view.findByText('198.51.102.1')
  expect(view.queryByText('198.51.101.1')).toBeNull()
  expect(latest(requests)?.page).toBe('2')

  const box = view.getByRole('searchbox', { name: 'Search proposals' })
  // The endpoint refuses longer text, so the box stops there.
  expect(box.getAttribute('maxlength')).toBe('64')
  fireEvent.change(box, { target: { value: ' 100.12 ' } })
  await view.findByText('198.51.100.120')
  // The first request with the search already asks for page 1.
  expect(listQueries(requests).find((query) => query.q)).toEqual({
    state: 'review',
    q: '100.12',
    page: '1',
    page_size: '25',
  })
  api.restore()
})

test('a search that matches nothing says so', async () => {
  const api = mockPage({
    [LIST]: (request) =>
      new URL(request.url).searchParams.get('q') ? page([]) : page([PROPOSAL]),
  })
  const { view } = renderPage()
  await view.findByText('203.0.113.7')

  fireEvent.change(view.getByRole('searchbox', { name: 'Search proposals' }), {
    target: { value: '192.0.2.1' },
  })
  await view.findByText('Nothing matches')
  api.restore()
})

test('deciding the only row on the last page goes back a page', async () => {
  let pending = 26
  const requests: URL[] = []
  const api = mockPage({
    [LIST]: (request) => {
      const url = new URL(request.url)
      requests.push(url)
      const at = Number(url.searchParams.get('page'))
      const first = (at - 1) * 25
      const items = Array.from(
        { length: Math.max(0, Math.min(25, pending - first)) },
        (_, i) => ({
          ...PROPOSAL,
          id: first + i + 1,
          subject: `198.51.100.${first + i + 1}`,
        })
      )
      return page(items, { total: pending, page: at })
    },
    'POST /settings/shield/proposals/26/approve': () => {
      pending = 25
      return jsonResponse({
        ...PROPOSAL,
        id: 26,
        state: 'active',
        status: 'approved',
      })
    },
  })
  const { view } = renderPage()
  await view.findByText('198.51.100.1')

  await nextPage(view)
  await view.findByText('198.51.100.26')
  fireEvent.click(view.getByRole('button', { name: 'Approve 198.51.100.26' }))

  await view.findByText('198.51.100.1')
  expect(view.queryByText('No proposals to review')).toBeNull()
  expect(latest(requests)?.page).toBe('1')
  api.restore()
})

test('a shared link opens on its filter, search and page', async () => {
  const requests: URL[] = []
  const api = mockPage({
    [LIST]: (request) => {
      const url = new URL(request.url)
      requests.push(url)
      return page([{ ...PROPOSAL, state: 'rejected', status: 'rejected' }], {
        total: 30,
        page: 2,
        page_size: 10,
      })
    },
  })
  const { view } = renderPage(
    '/settings/shield-proposals?state=rejected&q=203.0&page=2&per_page=10'
  )

  await view.findByText('203.0.113.7')
  expect(listQueries(requests)[0]).toEqual({
    state: 'rejected',
    q: '203.0',
    page: '2',
    page_size: '10',
  })
  expect(
    (
      view.getByRole('searchbox', {
        name: 'Search proposals',
      }) as HTMLInputElement
    ).value
  ).toBe('203.0')
  expect(shownList(view)).toBe('Rejected')
  api.restore()
})

test('a link from before automatic bans still opens on its list', async () => {
  const requests: URL[] = []
  const api = mockPage({
    [LIST]: (request) => {
      requests.push(new URL(request.url))
      return page([])
    },
  })
  const rejected = renderPage('/settings/shield-proposals?status=rejected')
  await rejected.view.findByText('No rejected proposals')
  expect(latest(requests)?.state).toBe('rejected')
  expect(shownList(rejected.view)).toBe('Rejected')
  // Choosing a list drops the old word from the address.
  await chooseFilter(rejected.view, 'To review')
  await waitFor(() => expect(latest(requests)?.state).toBe('review'))
  expect(rejected.location().textContent).toBe('')
  cleanup()

  // What was approved then is an active ban now.
  const approved = renderPage('/settings/shield-proposals?status=approved')
  await approved.view.findByText('Nobody is banned')
  expect(latest(requests)?.state).toBe('active')
  cleanup()

  const all = renderPage('/settings/shield-proposals?status=all')
  await waitFor(() => expect(requests).toHaveLength(4))
  expect(latest(requests)?.state).toBeUndefined()
  expect(shownList(all.view)).toBe('All')
  api.restore()
})

test('a row being decided is not decided again with the selection', async () => {
  let answer = () => {}
  const approval = new Promise<Response>((resolve) => {
    answer = () =>
      resolve(
        jsonResponse({ ...PROPOSAL, state: 'active', status: 'approved' })
      )
  })
  const api = mockPage({
    [LIST]: () => page([PROPOSAL, FINGERPRINT]),
    'POST /settings/shield/proposals/41/approve': () => approval,
    'POST /settings/shield/proposals/42/approve': () =>
      jsonResponse({ ...FINGERPRINT, state: 'active', status: 'approved' }),
  })
  const { view } = renderPage()
  await view.findByText('203.0.113.7')
  fireEvent.click(view.getByRole('checkbox', { name: 'Select this page' }))
  const approveAll = view.getByRole('button', { name: 'Approve selected' })
  const rejectAll = view.getByRole('button', { name: 'Reject selected' })
  expect(approveAll.hasAttribute('disabled')).toBe(false)

  fireEvent.click(view.getByRole('button', { name: 'Approve 203.0.113.7' }))
  await waitFor(() => expect(rejectAll.hasAttribute('disabled')).toBe(true))
  expect(approveAll.hasAttribute('disabled')).toBe(true)
  fireEvent.click(rejectAll)
  expect(api.called('POST', '/settings/shield/proposals/decide')).toBe(false)

  // Another row decided and answered meanwhile does not free the first.
  const first = view.getByRole('button', { name: 'Approve 203.0.113.7' })
  const second = view.getByRole('button', {
    name: `Approve ${FINGERPRINT.subject}`,
  })
  fireEvent.click(second)
  await waitFor(() =>
    expect(api.called('POST', '/settings/shield/proposals/42/approve')).toBe(
      true
    )
  )
  await waitFor(() => expect(second.hasAttribute('disabled')).toBe(false))
  expect(first.hasAttribute('disabled')).toBe(true)
  expect(rejectAll.hasAttribute('disabled')).toBe(true)
  expect(approveAll.hasAttribute('disabled')).toBe(true)

  await act(async () => answer())
  await waitFor(() => expect(rejectAll.hasAttribute('disabled')).toBe(false))
  api.restore()
})

test('approving what the rule only challenged says it challenges', async () => {
  // Its ban has ended, so it waits for review again; it was proposed as a
  // block, and approving it challenges.
  const ended = {
    ...PROPOSAL,
    ban: {
      verdict: 'challenge',
      since: '2026-10-27T10:00:00Z',
      until: '2026-10-27T11:00:00Z',
      offences: 1,
    },
  }
  // One whose challenge was for an earlier proposal: this one was first
  // seen after that ban.
  const revived = {
    ...ended,
    id: 44,
    subject: '203.0.113.10',
    first_seen: '2026-10-29T09:00:00Z',
  }
  const api = mockPage({
    [LIST]: () =>
      page([ended, { ...PROPOSAL, id: 43, subject: '203.0.113.9' }, revived]),
  })
  const { view } = renderPage()
  await view.findByText('203.0.113.7')
  expect(
    view.getByRole('button', { name: 'Approve 203.0.113.7' }).title
  ).toMatch(/^Challenge it until /)
  // One never banned is approved as it was proposed.
  expect(
    view.getByRole('button', { name: 'Approve 203.0.113.9' }).title
  ).toMatch(/^Block it until /)
  expect(
    view.getByRole('button', { name: 'Approve 203.0.113.10' }).title
  ).toMatch(/^Block it until /)
  api.restore()
})
