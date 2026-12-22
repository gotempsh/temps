// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** `temps audit verify` and `temps audit export`. */

import { once } from 'node:events'
import { createReadStream, createWriteStream, existsSync } from 'node:fs'
import { rename, rm } from 'node:fs/promises'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { exportAuditLogs, verifyAuditChain } from '../../api/sdk.gen.js'
import type {
  AuditChainProblemResponse,
  AuditChainStatus,
  AuditChainVerificationResponse,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { failure, info, json, keyValue, newline, success, warning } from '../../ui/output.js'
import { checkCopy, splitLines, type CopyReport, type EntryReference } from './chain-file.js'

/** Entries normally wait less than a second; longer means nothing links them. */
const PENDING_WARNING_MS = 5 * 60 * 1000

type VerifyQuery = { cursor?: string; copy_seq?: number; copy_hash?: string }

export type FetchPage = (query: VerifyQuery) => Promise<AuditChainVerificationResponse>

export interface VerificationResult {
  status: AuditChainStatus
  entries_checked: number
  entries_expired: number
  problem_count: number
  first_problem: AuditChainProblemResponse | null
  started_at: string | null
  rows_before_chain: number
  pending_rows: number
  oldest_pending_at: string | null
  head_seq: number | null
  head_hash: string | null
  /** Set when a copy was given: which of its entries this log still has. */
  copy?: { status: string; seq: number | null }
}

/**
 * Follow the cursor to the end and combine the pages. With a copy, its last
 * entry is compared; if retention removed that one, its last lasting entry is.
 */
export async function verifyAll(fetchPage: FetchPage, copy?: CopyReport): Promise<VerificationResult> {
  let reference = copy?.head
  let first = await fetchPage(referenceQuery(reference))
  if (first.copy === 'expired' && copy?.lasting) {
    reference = copy.lasting
    first = await fetchPage(referenceQuery(reference))
  }
  const result: VerificationResult = {
    status: first.status,
    entries_checked: first.entries_checked,
    entries_expired: first.entries_expired,
    problem_count: first.problem_count,
    first_problem: first.first_problem ?? null,
    started_at: first.started_at ?? null,
    rows_before_chain: first.rows_before_chain ?? 0,
    pending_rows: first.pending_rows,
    oldest_pending_at: first.oldest_pending_at ?? null,
    head_seq: first.head_seq ?? null,
    head_hash: first.head_hash ?? null,
  }
  if (copy) result.copy = { status: first.copy ?? 'empty', seq: reference?.seq ?? null }

  let cursor = first.next_cursor
  while (cursor) {
    const page = await fetchPage({ cursor })
    if (page.next_cursor === cursor) {
      throw new Error(`The server did not get past ${cursor}. Try again.`)
    }
    cursor = page.next_cursor
    result.entries_checked += page.entries_checked
    result.entries_expired += page.entries_expired
    result.problem_count += page.problem_count
    result.first_problem ??= page.first_problem ?? null
    result.status = page.status
    result.pending_rows = page.pending_rows
    result.oldest_pending_at = page.oldest_pending_at ?? null
    result.head_seq = page.head_seq ?? null
    result.head_hash = page.head_hash ?? null
  }
  if (result.problem_count > 0) result.status = 'broken'
  return result
}

function referenceQuery(reference: EntryReference | undefined): VerifyQuery {
  return reference ? { copy_seq: reference.seq, copy_hash: reference.hash } : {}
}

/** What a result means, in the order someone reading it needs. */
export function describeResult(
  result: VerificationResult,
  now = Date.now(),
): { ok: boolean; headline: string; notes: string[]; warnings: string[] } {
  const notes: string[] = []
  const warnings: string[] = []
  const covered = result.entries_checked - result.entries_expired
  let headline: string
  if (result.status === 'broken') {
    const count = result.problem_count
    headline = `The audit log was changed: ${count} problem${count === 1 ? '' : 's'} found.`
  } else if (result.status === 'not_started') {
    headline = 'No audit row is covered yet. Rows are covered from the first one written after the upgrade.'
  } else {
    headline = `No change found in ${covered} covered audit row${covered === 1 ? '' : 's'}.`
  }
  if (result.entries_expired > 0) {
    notes.push(`${result.entries_expired} rows were removed by retention, as expected.`)
  }
  if (result.rows_before_chain > 0) {
    const since = result.started_at ? ` (${result.started_at})` : ''
    warnings.push(
      `${result.rows_before_chain} rows predate the chain${since}. Changes to them cannot be detected.`,
    )
  }
  const oldest = result.oldest_pending_at ? Date.parse(result.oldest_pending_at) : now
  if (result.pending_rows > 0 && now - oldest > PENDING_WARNING_MS) {
    warnings.push(
      `${result.pending_rows} rows have waited since ${result.oldest_pending_at} to be covered. See the server logs.`,
    )
  }
  if (result.copy) {
    if (result.copy.status === 'match') {
      notes.push(`The log still has everything in the copy, up to entry ${result.copy.seq}.`)
    } else if (result.copy.status === 'expired' || result.copy.status === 'empty') {
      warnings.push('The copy has no entry left to compare. Use a newer one.')
    }
  } else if (result.status === 'intact') {
    notes.push(
      'This cannot rule out a log rewritten by someone who also has the encryption key, or cut back to an earlier state. Keep an export elsewhere and compare it with --against.',
    )
  }
  return { ok: result.status !== 'broken', headline, notes, warnings }
}

export async function verifyAction(options: { json?: boolean; against?: string }): Promise<void> {
  await requireAuth()
  await setupClient()

  let copy: CopyReport | undefined
  if (options.against) {
    const path = options.against
    copy = await withSpinner('Checking the copy...', () => checkCopy(splitLines(createReadStream(path))))
    if (copy.problem) {
      failure(`${path} cannot be used to check the log. ${copy.problem}`)
      return
    }
  }
  const result = await withSpinner('Verifying the audit log...', () =>
    verifyAll(async (query) => {
      const { data, error } = await verifyAuditChain({ client, query })
      if (error || !data) throw new Error(getErrorMessage(error))
      return data
    }, copy),
  )

  const { ok, headline, notes, warnings } = describeResult(result)
  if (options.json) {
    json(result)
    if (!ok) process.exitCode = 1
    return
  }
  newline()
  if (ok) success(headline)
  else failure(headline)
  const problem = result.first_problem
  if (problem) {
    keyValue('First problem', problem.detail)
    if (problem.seq != null) keyValue('Chain entry', problem.seq)
    if (problem.audit_log_id != null) keyValue('Audit log ID', problem.audit_log_id)
    if (problem.operation_type) keyValue('Operation', problem.operation_type)
    if (problem.audit_date) keyValue('Date', problem.audit_date)
  }
  if (result.head_seq != null) {
    keyValue('Last entry', result.head_seq)
    keyValue('Last hash', result.head_hash)
  }
  for (const line of warnings) warning(line)
  for (const line of notes) info(line)
  newline()
}

async function* chunksOf(stream: ReadableStream<Uint8Array>): AsyncGenerator<Uint8Array> {
  const reader = stream.getReader()
  try {
    for (;;) {
      const { done, value } = await reader.read()
      if (done) return
      yield value
    }
  } finally {
    void reader.cancel().catch(() => undefined)
  }
}

/**
 * Write an export and check it while it is written. The file appears under its
 * name only once it is complete, so a cut connection leaves no half copy.
 */
export async function saveExport(
  stream: ReadableStream<Uint8Array>,
  path: string,
): Promise<CopyReport> {
  const partial = `${path}.partial`
  // The log holds names, emails and addresses: readable by its owner only.
  const file = createWriteStream(partial, { flags: 'wx', mode: 0o600 })
  await once(file, 'open')
  const failed = once(file, 'error').then(([error]) => {
    throw error
  })
  failed.catch(() => undefined)
  try {
    const written = async function* () {
      for await (const chunk of chunksOf(stream)) {
        if (!file.write(chunk)) await Promise.race([once(file, 'drain'), failed])
        yield chunk
      }
    }
    const report = await checkCopy(splitLines(written()))
    file.end()
    await Promise.race([once(file, 'close'), failed])
    await rename(partial, path)
    return report
  } catch (error) {
    file.destroy()
    await rm(partial, { force: true })
    throw error
  }
}

export async function exportAction(options: { output?: string }): Promise<void> {
  await requireAuth()
  await setupClient()
  const stamp = new Date().toISOString().replace(/[-:]|\.\d+/g, '')
  const path = options.output ?? `audit-log-${stamp}.jsonl`
  if (existsSync(path)) {
    failure(`${path} already exists. Choose another name with --output.`)
    return
  }
  const report = await withSpinner('Exporting the audit log...', async () => {
    const { data, error } = await exportAuditLogs({ client, parseAs: 'stream' })
    if (error || !data) throw new Error(getErrorMessage(error))
    return saveExport(data as unknown as ReadableStream<Uint8Array>, path)
  })
  newline()
  success(`Exported ${report.entries + report.unchainedRows} audit rows to ${path}`)
  if (report.problem) {
    warning(`The exported log does not add up. ${report.problem} Run: temps audit verify`)
  }
  if (report.head) {
    keyValue('Last entry', report.head.seq)
    keyValue('Last hash', report.head.hash)
  }
  info(`Keep it on another machine. Compare later with: temps audit verify --against ${path}`)
  newline()
}
