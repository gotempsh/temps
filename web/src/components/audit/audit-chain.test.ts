// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { AuditChainVerificationResponse } from '@/api/client'
import {
  verificationHeadline,
  verificationNotes,
  verifyAuditLog,
} from './audit-chain'

const AT = '2026-01-01T00:00:00Z'

function page(
  over: Partial<AuditChainVerificationResponse> = {}
): AuditChainVerificationResponse {
  return {
    status: 'intact',
    entries_checked: 10,
    entries_expired: 0,
    problem_count: 0,
    rows_before_chain: 0,
    pending_rows: 0,
    started_at: AT,
    ...over,
  }
}

const problem = {
  kind: 'row_missing' as const,
  seq: 3,
  detail: 'Row 7 was removed',
}

describe('verifyAuditLog', () => {
  test('follows the cursor to the end and adds the pages up', async () => {
    const pages: Record<string, AuditChainVerificationResponse> = {
      '': page({
        status: 'incomplete',
        next_cursor: 'entry:10',
        rows_before_chain: 4,
      }),
      'entry:10': page({
        status: 'incomplete',
        next_cursor: 'row:0',
        entries_expired: 2,
      }),
      'row:0': page({ entries_checked: 0, rows_before_chain: 3 }),
    }
    const progress: number[] = []
    const result = await verifyAuditLog(
      async ({ cursor }) => pages[cursor ?? ''],
      (checked) => progress.push(checked)
    )
    expect(progress).toEqual([10, 20])
    expect(result).toMatchObject({
      status: 'intact',
      checked: 20,
      expired: 2,
      rowsBeforeChain: 7,
    })
    expect(verificationHeadline(result)).toBe('No change found in 18 rows')
  })

  test('a chain that started during the check is not called intact', async () => {
    const result = await verifyAuditLog(async ({ cursor }) =>
      page({ entries_checked: 0, next_cursor: cursor ? null : 'before:5' })
    )
    expect(result.status).toBe('not_started')
  })

  test('a problem on an early page is not hidden by later clean ones', async () => {
    const result = await verifyAuditLog(async ({ cursor }) =>
      cursor
        ? page()
        : page({
            status: 'broken',
            next_cursor: 'entry:10',
            problem_count: 1,
            first_problem: problem,
          })
    )
    expect(result.status).toBe('broken')
    expect(result.firstProblem).toEqual(problem)
    expect(verificationHeadline(result)).toBe(
      'The audit log was changed: 1 problem found'
    )
  })

  test('a server that does not advance ends in an error', async () => {
    await expect(
      verifyAuditLog(async () => page({ next_cursor: 'entry:1' }))
    ).rejects.toThrow('stopped advancing')
  })
})

describe('verificationNotes', () => {
  test('says plainly that rows from before the chain are not covered', async () => {
    const result = await verifyAuditLog(async () =>
      page({ rows_before_chain: 12, entries_expired: 1 })
    )
    const notes = verificationNotes(result).join('\n')
    expect(notes).toContain('12 rows from before this check was turned on')
    expect(notes).toContain('cannot be checked')
    expect(notes).toContain('1 row removed by retention')
  })

  test('mentions waiting rows only when they wait too long', async () => {
    const result = await verifyAuditLog(async () =>
      page({ pending_rows: 2, oldest_pending_at: AT })
    )
    expect(verificationNotes(result, Date.parse(AT) + 1000)).toEqual([])
    expect(
      verificationNotes(result, Date.parse(AT) + 60 * 60 * 1000).join()
    ).toContain('2 rows still not covered')
  })

  test('a log with nothing covered yet is not called intact', async () => {
    const result = await verifyAuditLog(async () =>
      page({ status: 'not_started', entries_checked: 0 })
    )
    expect(verificationHeadline(result)).toBe('No audit row is covered yet')
  })
})
