// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, test } from 'bun:test'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import type {
  StartDataKeysRequest,
  StoredSecretsCheckResponse,
} from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { UseDataKeysDialog } from './UseDataKeysDialog'

installBrowserWindow()
afterEach(cleanup)

const clean: StoredSecretsCheckResponse = {
  every_value_opens: true,
  columns: 70,
  rows: 400,
  unreadable: [],
  old_format: [],
  undecided: [],
  unregistered: [],
  other_connections: [],
  accepted: 0,
  backup: {
    automatic: true,
    fits: true,
    directory: '/data/backups/data-keys',
    needed_bytes: 900_000_000,
    free_bytes: 5_000_000_000,
  },
}

function show(check: StoredSecretsCheckResponse) {
  const onConfirm = mock((_request: StartDataKeysRequest) => {})
  render(
    <UseDataKeysDialog
      open
      onOpenChange={() => {}}
      check={check}
      onConfirm={onConfirm}
    />
  )
  const start = screen.getByRole<HTMLButtonElement>('button', {
    name: 'Use data keys',
  })
  return { onConfirm, start }
}

test('says what the backup takes and asks for nothing else', () => {
  const { onConfirm, start } = show(clean)
  const text = document.body.textContent
  expect(text).toContain('/data/backups/data-keys')
  expect(text).toContain('at most 900 MB; 5.00 GB are free')
  expect(screen.queryAllByRole('checkbox')).toHaveLength(0)
  fireEvent.click(start)
  expect(onConfirm.mock.calls).toEqual([[{}]])
})

test('does not start without room for the backup, and says so', () => {
  const problem = 'the backup needs about 900 MB and 300 MB are free'
  const { start } = show({
    ...clean,
    backup: { ...clean.backup, fits: false, problem },
  })
  expect(document.body.textContent).toContain(problem)
  expect(start.disabled).toBe(true)
})

test('where Temps cannot make a backup, one is confirmed', () => {
  const { onConfirm, start } = show({
    ...clean,
    backup: { automatic: false, fits: false, problem: 'no pg_dump' },
  })
  expect(document.body.textContent).toContain('no pg_dump')
  expect(start.disabled).toBe(true)
  fireEvent.click(screen.getByRole('checkbox', { name: /backup/ }))
  expect(start.disabled).toBe(false)
  fireEvent.click(start)
  expect(onConfirm.mock.calls).toEqual([[{ backup_taken: true }]])
})

test('everything the check found is shown and accepted by itself', () => {
  const { onConfirm, start } = show({
    ...clean,
    every_value_opens: false,
    unreadable: [
      { table: 'secrets', column: 'value', rows: 1, row_ids: ['9'] },
    ],
    unregistered: ['outside_table.token'],
    other_connections: [{ pid: 42, application_name: '' }],
  })
  const text = document.body.textContent
  expect(text).toContain('secrets.value: 9')
  expect(text).toContain('outside_table.token')
  expect(text).toContain('unnamed (process 42)')
  const boxes = screen.getAllByRole('checkbox')
  expect(boxes).toHaveLength(3)
  for (const box of boxes) {
    expect(start.disabled).toBe(true)
    fireEvent.click(box)
  }
  fireEvent.click(start)
  expect(onConfirm.mock.calls).toEqual([
    [
      {
        accept_unreadable: true,
        accept_unregistered: true,
        accept_other_connections: true,
      },
    ],
  ])
})
