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

test('starts only after a backup is confirmed', () => {
  const { onConfirm, start } = show(clean)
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
  expect(boxes).toHaveLength(4)
  for (const box of boxes) {
    expect(start.disabled).toBe(true)
    fireEvent.click(box)
  }
  fireEvent.click(start)
  expect(onConfirm.mock.calls).toEqual([
    [
      {
        backup_taken: true,
        accept_unreadable: true,
        accept_unregistered: true,
        accept_other_connections: true,
      },
    ],
  ])
})
