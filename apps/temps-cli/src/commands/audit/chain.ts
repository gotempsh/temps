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
import { checkExport, compareWithLog, splitLines, type Comparison, type ExportReport } from './chain-file.js'

/** Entries normally wait less than a second; longer means nothing links them. */
const PENDING_WARNING_MS = 5 * 60 * 1000

export type FetchPage = (query: { cursor?: string }) => Promise<AuditChainVerificationResponse>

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
  /** Set when a copy was given. */
  copy?: {
    entries: number
    head_seq: number
    /** Rows in the copy without an entry. They are not compared. */
    unchained_rows: number
    /** The first entry of the copy the log does not have, and why. */
    difference: string | null
    /** The first thing that does not add up within the copy itself. */
    problem: string | null
  }
}

/** Follow the cursor to the end and combine the pages. */
export async function verifyAll(fetchPage: FetchPage): Promise<VerificationResult> {
  const first = await fetchPage({})
  const result: VerificationResult = {
    status: first.status,
    entries_checked: first.entries_checked,
    entries_expired: first.entries_expired,
    problem_count: first.problem_count,
    first_problem: first.first_problem ?? null,
    started_at: first.started_at ?? null,
    rows_before_chain: first.rows_before_chain,
    pending_rows: first.pending_rows,
    oldest_pending_at: first.oldest_pending_at ?? null,
    head_seq: first.head_seq ?? null,
    head_hash: first.head_hash ?? null,
  }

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
    result.rows_before_chain += page.rows_before_chain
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

/** Add what comparing with a copy found. */
export function withComparison(
  result: VerificationResult,
  { copy, log, difference }: Comparison,
): VerificationResult {
  // A problem the server reported as well is not news. One it did not is: the
  // export is recomputed here, without taking the server's word.
  const changed = difference ?? (result.status === 'broken' ? undefined : log.problem)
  return {
    ...result,
    status: changed ? 'broken' : result.status,
    copy: {
      entries: copy.entries,
      head_seq: copy.headSeq,
      unchained_rows: copy.unchainedRows,
      difference: changed ?? null,
      problem: copy.problem ?? null,
    },
  }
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
  const count = result.problem_count
  if (count === 0 && result.copy?.difference) {
    headline = 'The audit log is not the one in the copy.'
  } else if (count === 0 && result.copy?.problem) {
    headline = 'The copy does not add up, so it cannot show that the log is unchanged.'
  } else if (result.status === 'broken') {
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
    if (result.copy.difference) {
      warnings.push(result.copy.difference)
    } else if (result.copy.entries === 0) {
      warnings.push('The copy has no entry to compare. Use a newer one.')
    } else {
      notes.push(`The log still has every entry of the copy, up to entry ${result.copy.head_seq}.`)
    }
    if (result.copy.unchained_rows > 0) {
      warnings.push(`${result.copy.unchained_rows} rows in the copy have no entry and were not compared.`)
    }
    if (result.copy.problem) warnings.push(`In the copy: ${result.copy.problem}`)
  } else if (result.status === 'intact') {
    notes.push(
      'This cannot rule out a log rewritten by someone who also has the encryption key, or cut back to an earlier state. Keep an export elsewhere and compare it with --against.',
    )
  }
  const ok = result.status !== 'broken' && !result.copy?.problem
  return { ok, headline, notes, warnings }
}

export async function verifyAction(options: { json?: boolean; against?: string }): Promise<void> {
  await requireAuth()
  await setupClient()

  let result = await withSpinner('Verifying the audit log...', () =>
    verifyAll(async (query) => {
      const { data, error } = await verifyAuditChain({ client, query })
      if (error || !data) throw new Error(getErrorMessage(error))
      return data
    }),
  )
  if (options.against) {
    const path = options.against
    const comparison = await withSpinner('Comparing with the copy...', () =>
      compareWithLog(splitLines(createReadStream(path)), async () => splitLines(chunksOf(await openExport()))),
    )
    result = withComparison(result, comparison)
  }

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
  if (result.head_seq != null) keyValue('Last entry', result.head_seq)
  for (const line of warnings) warning(line)
  for (const line of notes) info(line)
  newline()
}

async function openExport(): Promise<ReadableStream<Uint8Array>> {
  const { data, error } = await exportAuditLogs({ client, parseAs: 'stream' })
  if (error || !data) throw new Error(getErrorMessage(error))
  return data as unknown as ReadableStream<Uint8Array>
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
): Promise<ExportReport> {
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
    const report = await checkExport(splitLines(written()))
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
  const report = await withSpinner('Exporting the audit log...', async () =>
    saveExport(await openExport(), path),
  )
  newline()
  success(`Exported ${report.entries + report.unchainedRows} audit rows to ${path}`)
  if (report.problem) {
    warning(`The exported log does not add up. ${report.problem} Run: temps audit verify`)
  }
  info(`Keep it on another machine. Compare later with: temps audit verify --against ${path}`)
  newline()
}
