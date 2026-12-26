// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, test } from 'bun:test'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import type { StartBackupResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { StartBackupStatus } from './StartBackupStatus'
import { type GiveUp, StoredSecretsFindings } from './StoredSecretsFindings'

installBrowserWindow()
afterEach(cleanup)

const salts = {
  table: 'analytics_identity_salts',
  column: 'salt',
  rows: 1,
  row_ids: ['2026-01-01'],
  deletable: 'of past days',
}
const jobs = {
  table: 'deployment_jobs',
  column: 'job_config',
  rows: 1,
  row_ids: ['9'],
}

test('each column is given up by itself, and deleted only where nothing uses it', () => {
  const onGiveUp = mock((_choice: GiveUp) => {})
  render(
    <StoredSecretsFindings unreadable={[salts, jobs]} onGiveUp={onGiveUp} />
  )
  const leave = screen.getAllByRole('button', { name: 'Leave as is' })
  const remove = screen.getAllByRole('button', { name: 'Delete unused' })
  expect([leave.length, remove.length]).toEqual([2, 1])
  fireEvent.click(leave[1])
  fireEvent.click(remove[0])
  expect(onGiveUp.mock.calls).toEqual([
    [{ values: jobs, action: 'accept' }],
    [{ values: salts, action: 'delete' }],
  ])
})

test('where nothing can be done about them, they are only named', () => {
  render(<StoredSecretsFindings unreadable={[salts]} />)
  expect(document.body.textContent).toContain('2026-01-01')
  expect(screen.queryAllByRole('button')).toHaveLength(0)
})

test('the backup shows where it is, or why there is none', () => {
  const backup: StartBackupResponse = {
    state: 'kept',
    started_at: '2026-01-01T00:00:00Z',
    host: 'server-1',
    path: '/data/backups/data-keys/a.dump',
    size_bytes: 1_900_000,
  }
  const { rerender } = render(<StartBackupStatus backup={backup} />)
  expect(document.body.textContent).toContain(
    '/data/backups/data-keys/a.dump (1.90 MB)'
  )
  rerender(
    <StartBackupStatus
      backup={{ ...backup, state: 'failed', problem: 'the disk is full' }}
    />
  )
  expect(document.body.textContent).toContain('Data keys did not start')
  expect(document.body.textContent).toContain('the disk is full')
  rerender(<StartBackupStatus backup={null} />)
  expect(document.body.textContent).toBe('')
})
