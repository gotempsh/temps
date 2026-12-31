// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { installBrowserWindow } from '@/test/dom'
import { exportUrl } from './audit-chain'
import { AuditLogIntegrity } from './AuditLogIntegrity'

installBrowserWindow()
afterEach(cleanup)

const VERIFY = 'GET /audit/chain/verify'

function show() {
  return showWith().ui
}

/** Also returns a way to open and close the panel. */
function showWith() {
  const client = new QueryClient({
    defaultOptions: { mutations: { retry: false } },
  })
  const panel = (open: boolean) => (
    <QueryClientProvider client={client}>
      <AuditLogIntegrity open={open} />
    </QueryClientProvider>
  )
  const { rerender } = render(panel(true))
  return {
    ui: within(document.body),
    setOpen: (open: boolean) => rerender(panel(open)),
  }
}

async function verify(ui: ReturnType<typeof show>) {
  await act(async () =>
    fireEvent.click(ui.getByRole('button', { name: 'Verify log' }))
  )
}

const page = {
  status: 'intact',
  next_cursor: null,
  entries_checked: 5,
  entries_expired: 0,
  problem_count: 0,
  first_problem: null,
  started_at: '2026-01-01T00:00:00Z',
  rows_before_chain: 3,
  pending_rows: 0,
  oldest_pending_at: null,
  head_seq: 5,
  head_hash: 'ab'.repeat(32),
}

test('a panel closed and opened again keeps the last result', async () => {
  const api = mockApi({ [VERIFY]: () => jsonResponse(page) })
  try {
    const { ui, setOpen } = showWith()
    await verify(ui)
    await waitFor(() => ui.getByText('No change found in 5 rows'))
    setOpen(false)
    expect(ui.queryByRole('button', { name: 'Verify log' })).toBeNull()
    expect(ui.queryByText('No change found in 5 rows')).toBeNull()
    setOpen(true)
    ui.getByText('No change found in 5 rows')
  } finally {
    api.restore()
  }
})

test('nothing is checked until asked, then every page is', async () => {
  const cursors: (string | null)[] = []
  const api = mockApi({
    [VERIFY]: (request) => {
      const cursor = new URL(request.url).searchParams.get('cursor')
      cursors.push(cursor)
      return jsonResponse(
        cursor
          ? { ...page, rows_before_chain: 2 }
          : { ...page, status: 'incomplete', next_cursor: 'entry:5' }
      )
    },
  })
  try {
    const ui = show()
    expect(cursors).toEqual([])
    await verify(ui)
    await waitFor(() => ui.getByText('No change found in 10 rows'))
    expect(cursors).toEqual([null, 'entry:5'])
    expect(ui.getByText(/5 rows from before this check/)).toBeTruthy()
    expect(ui.getByText(/only shows against an export/)).toBeTruthy()
  } finally {
    api.restore()
  }
})

test('a changed log names the first problem', async () => {
  const api = mockApi({
    [VERIFY]: () =>
      jsonResponse({
        ...page,
        status: 'broken',
        problem_count: 2,
        first_problem: {
          kind: 'row_altered',
          seq: 4,
          audit_log_id: 91,
          operation_type: 'USER_CREATED',
          audit_date: '2026-01-01T00:00:00Z',
          detail: 'The row no longer matches its entry',
        },
      }),
  })
  try {
    const ui = show()
    await verify(ui)
    const alert = await waitFor(() => ui.getByRole('alert'))
    expect(alert.textContent).toContain('2 problems found')
    expect(alert.textContent).toContain('The row no longer matches its entry')
    expect(alert.textContent).not.toContain('only shows against an export')
    expect(alert.textContent).toContain('Entry 4 · Audit row 91 · USER_CREATED')
  } finally {
    api.restore()
  }
})

test('a check that fails is an error, never a clean result', async () => {
  const api = mockApi({
    [VERIFY]: () =>
      jsonResponse(
        { title: 'Too Many Requests', detail: 'Three checks are running' },
        429
      ),
  })
  try {
    const ui = show()
    await verify(ui)
    await waitFor(() => ui.getByText('Could not check the audit log'))
    expect(ui.getByText('Three checks are running')).toBeTruthy()
    expect(ui.queryByText(/No change found/)).toBeNull()
  } finally {
    api.restore()
  }
})

test('the export is a plain download, so the browser streams it to disk', () => {
  const link = show().getByRole('link', { name: 'Export' })
  expect(link.hasAttribute('download')).toBe(true)
  expect(link.getAttribute('href')).toBe(exportUrl())
  expect(exportUrl('/api/')).toBe('/api/audit/logs/export')
})
