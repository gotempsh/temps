// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  AuditChainProblemResponse,
  AuditChainStatus,
  AuditChainVerificationResponse,
} from '@/api/client'
import { client } from '@/api/client/client.gen'
import { fmtDateTime, fmtNumber } from '@temps-sdk/ds'

/** Entries normally wait less than a second; longer means nothing links them. */
const PENDING_WARNING_MS = 5 * 60 * 1000

export type FetchChainPage = (query: {
  cursor?: string
}) => Promise<AuditChainVerificationResponse>

export interface AuditLogVerification {
  status: AuditChainStatus
  checked: number
  expired: number
  problems: number
  firstProblem: AuditChainProblemResponse | null
  startedAt: string | null
  rowsBeforeChain: number
  pending: number
  oldestPendingAt: string | null
  head: { seq: number; hash: string } | null
}

/** Check every page of the log and combine the answers. */
export async function verifyAuditLog(
  fetchPage: FetchChainPage,
  onProgress: (checked: number) => void = () => undefined
): Promise<AuditLogVerification> {
  let page = await fetchPage({})
  const { started_at, rows_before_chain } = page
  let checked = page.entries_checked
  let expired = page.entries_expired
  let problems = page.problem_count
  let firstProblem = page.first_problem ?? null
  while (page.next_cursor) {
    onProgress(checked)
    const cursor = page.next_cursor
    page = await fetchPage({ cursor })
    if (page.next_cursor === cursor) {
      throw new Error('The check stopped advancing. Try again.')
    }
    checked += page.entries_checked
    expired += page.entries_expired
    problems += page.problem_count
    firstProblem ??= page.first_problem ?? null
  }
  return {
    status: problems > 0 ? 'broken' : page.status,
    checked,
    expired,
    problems,
    firstProblem,
    startedAt: started_at ?? null,
    rowsBeforeChain: rows_before_chain ?? 0,
    pending: page.pending_rows,
    oldestPendingAt: page.oldest_pending_at ?? null,
    head:
      page.head_seq != null && page.head_hash != null
        ? { seq: page.head_seq, hash: page.head_hash }
        : null,
  }
}

function rows(count: number): string {
  return `${fmtNumber(count)} ${count === 1 ? 'row' : 'rows'}`
}

export function verificationHeadline(result: AuditLogVerification): string {
  if (result.status === 'broken') {
    return `The audit log was changed: ${fmtNumber(result.problems)} ${
      result.problems === 1 ? 'problem' : 'problems'
    } found`
  }
  if (result.status === 'not_started') return 'No audit row is covered yet'
  return `No change found in ${rows(result.checked - result.expired)}`
}

/** What the headline does not cover, each as one line. */
export function verificationNotes(
  result: AuditLogVerification,
  now = Date.now()
): string[] {
  const notes: string[] = []
  if (result.rowsBeforeChain > 0) {
    const since = result.startedAt
      ? ` was turned on (${fmtDateTime(result.startedAt)})`
      : ' was turned on'
    notes.push(
      `${rows(result.rowsBeforeChain)} from before this check${since} cannot be checked.`
    )
  }
  if (
    result.pending > 0 &&
    result.oldestPendingAt &&
    now - Date.parse(result.oldestPendingAt) > PENDING_WARNING_MS
  ) {
    notes.push(
      `${rows(result.pending)} still not covered since ${fmtDateTime(
        result.oldestPendingAt
      )}. See the server logs.`
    )
  }
  if (result.expired > 0) {
    notes.push(`${rows(result.expired)} removed by retention, as expected.`)
  }
  return notes
}

/** A plain link, so the browser streams the export to disk. */
export function exportUrl(
  baseUrl: string = client.getConfig().baseUrl ?? '/api'
): string {
  return `${baseUrl.replace(/\/+$/, '')}/audit/logs/export`
}
