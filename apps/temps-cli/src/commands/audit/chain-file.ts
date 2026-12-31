// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Reading an exported audit log and recomputing its chain without the server.
 *
 * The encoding is version 1 of `crates/temps-audit/src/chain/encoding.rs`; both
 * sides assert the same known values. An export carries the hashed text of
 * every field, so nothing here parses a date or prints JSON again.
 */

import { createHash } from 'node:crypto'

const GENESIS = '0'.repeat(64)
const EXPORT_FORMAT = 'temps-audit-export'
const EXPORT_VERSION = 1
const ENCODING_VERSION = 1

/** The only rows retention removes, and after how long (`services/audit_service.rs`). */
const EXPIRING_OPERATION = 'PERMISSION_DENIED'
const RETENTION_DAYS = 90
const DAY_MS = 24 * 60 * 60 * 1000

export interface ExportReport {
  entries: number
  /** Rows without an entry: those older than the chain. */
  unchainedRows: number
  /** When the export was made. */
  exportedAt?: string
  /** The last entry in the export. */
  headSeq: number
  /** Rows waiting to be linked when the export was made. They are not in it. */
  pending: number
  /** The first thing that does not add up, in the export or in the log it is of. */
  problem?: string
}

/** One entry, or a run of entries whose rows retention removed. */
interface Span {
  kind: 'entry' | 'expired'
  seq: number
  last: number
  hash: string
  operation: string
  date: string
}

/** This is not a complete export. */
export class ExportError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'ExportError'
  }
}

type Field = string | number | null | undefined

function sha256(data: Buffer | string): string {
  return createHash('sha256').update(data).digest('hex')
}

/** The canonical bytes: domain, then each field with its presence and length. */
export function encode(domain: string, fields: Field[]): Buffer {
  const parts: Buffer[] = [Buffer.from(domain, 'utf8')]
  for (const field of fields) {
    if (field === null || field === undefined) {
      parts.push(Buffer.from([0]))
      continue
    }
    const text = Buffer.from(String(field), 'utf8')
    const prefix = Buffer.alloc(9)
    prefix[0] = 1
    prefix.writeBigUInt64BE(BigInt(text.length), 1)
    parts.push(prefix, text)
  }
  return Buffer.concat(parts)
}

export interface ExportedRow {
  id: number
  operation_type: string
  user_id: number | null
  user_agent: string
  ip_address: string | null
  audit_date: string
  created_at: string
  data: string
}

export interface ExportedEntry {
  version: number
  seq: number
  prev_hash: string
  hash: string
  content_hash: string
  audit_log_id: number
  user_id: number | null
  operation_type: string
  audit_date: string
  sealed_at: string
  row_state: 'unchanged' | 'altered' | 'expired' | 'missing'
  row: ExportedRow | null
}

/** `actor` is the entry's user: the row forgets its own when the account goes. */
export function contentHash(row: ExportedRow, actor: number | null): string {
  return sha256(
    encode('temps-audit-row-v1', [
      row.id,
      row.operation_type,
      row.user_id ?? actor,
      row.user_agent,
      row.ip_address,
      row.audit_date,
      row.created_at,
      sha256(row.data),
    ]),
  )
}

export function entryHash(entry: ExportedEntry): string {
  return sha256(
    encode('temps-audit-entry-v1', [
      entry.seq,
      entry.prev_hash,
      entry.audit_log_id,
      entry.user_id,
      entry.operation_type,
      entry.audit_date,
      entry.content_hash,
      entry.sealed_at,
    ]),
  )
}

/** Split a stream at `\n` only: payloads may hold other line separators. */
export async function* splitLines(chunks: AsyncIterable<Uint8Array>): AsyncGenerator<string> {
  const decoder = new TextDecoder('utf-8', { fatal: true })
  let rest: string[] = []
  for await (const chunk of chunks) {
    const pieces = decoder.decode(chunk, { stream: true }).split('\n')
    const last = pieces.pop() ?? ''
    for (const piece of pieces) {
      rest.push(piece)
      yield rest.join('')
      rest = []
    }
    rest.push(last)
  }
  rest.push(decoder.decode())
  const tail = rest.join('')
  if (tail) yield tail
}

/**
 * Whether retention may have removed a row by `at`. A day is allowed for, so
 * that a row which expires while an export runs is not reported.
 */
function mayExpire(operation: string, date: string, at: string | undefined): boolean {
  const age = Date.parse(at ?? '') - Date.parse(date)
  return operation === EXPIRING_OPERATION && age > (RETENTION_DAYS - 1) * DAY_MS
}

function newReport(): ExportReport {
  return { entries: 0, unchainedRows: 0, headSeq: 0, pending: 0 }
}

/**
 * Check that an export is complete and that its chain follows from its rows.
 * A broken chain is reported, not thrown: the export of a log that was changed
 * is evidence. It says nothing about the log since: see `compareWithLog`.
 */
export async function checkExport(lines: AsyncIterable<string>): Promise<ExportReport> {
  const report = newReport()
  await drain(readExport(lines, report))
  return report
}

async function drain(spans: AsyncGenerator<Span>): Promise<void> {
  while (!(await spans.next()).done);
}

/** Yields the entries in order, and leaves what it finds in `report`. */
async function* readExport(lines: AsyncIterable<string>, report: ExportReport): AsyncGenerator<Span> {
  let number = 0
  let seq = 0
  let previous = GENESIS
  let complete = false

  for await (const text of lines) {
    number += 1
    const fail = (reason: string): never => {
      throw new ExportError(`Line ${number}: ${reason}`)
    }
    const broken = (reason: string): void => {
      report.problem ??= `Line ${number}: ${reason}`
    }
    if (complete) return fail('there is more after the trailer.')
    let line: Record<string, any>
    try {
      line = JSON.parse(text)
    } catch {
      return fail('this is not JSON. The export is damaged or was cut short.')
    }
    if (number === 1) {
      if (line.type !== 'header' || line.format !== EXPORT_FORMAT) {
        fail('this is not an audit log export.')
      }
      if (line.version !== EXPORT_VERSION) {
        fail(`export version ${line.version} is newer than this CLI understands. Update it.`)
      }
      report.exportedAt = line.exported_at
      continue
    }
    switch (line.type) {
      case 'unchained_row':
        report.unchainedRows += 1
        if (!line.predates_chain) {
          broken(`audit row ${line.row?.id} was written after the chain began, but no entry covers it.`)
        }
        break
      case 'entry':
      case 'expired': {
        // Reported, not refused: an altered entry may claim any version.
        const known = line.version === ENCODING_VERSION
        if (!known) {
          broken(
            `entry ${line.seq} has version ${line.version}, which this CLI does not know. It was changed, or the server is newer than the CLI.`,
          )
        }
        const last = line.type === 'expired' ? line.last_seq : line.seq
        // Retention merged entries while the export ran: a run that begins
        // among the lines above and ends after them.
        const merged = line.type === 'expired' && line.seq <= seq && last > seq
        if (!merged) {
          if (line.seq !== seq + 1) broken(`entry ${seq + 1} is missing.`)
          if (line.prev_hash !== previous) {
            broken(`entry ${line.seq} does not follow the entry before it.`)
          }
        }
        if (!known) {
          // Nothing more can be said about it.
        } else if (line.type === 'entry') {
          checkEntry(line as ExportedEntry, report.exportedAt, broken)
        } else if (!mayExpire(line.operation_type, line.audit_date, report.exportedAt)) {
          broken(`entries ${line.seq} to ${last} are marked as removed by retention, which would not remove them.`)
        }
        report.entries += last - (merged ? seq : line.seq - 1)
        seq = last
        previous = line.hash
        report.headSeq = seq
        yield {
          kind: line.type,
          seq: line.seq,
          last,
          hash: line.hash,
          operation: line.operation_type,
          date: line.audit_date,
        }
        break
      }
      case 'trailer':
        if (line.lines !== number - 1 || line.head_seq !== seq || line.head_hash !== previous) {
          broken('the trailer does not match the lines before it.')
        }
        if (!line.ends_at_sealed_head) {
          broken('the server could not confirm where the log ends, so entries may be missing from its end.')
        }
        report.pending = line.pending
        complete = true
        break
      default:
        fail(`unknown line type ${JSON.stringify(line.type)}.`)
    }
  }
  if (!complete) {
    throw new ExportError('The export has no trailer: it was cut short. Export again.')
  }
}

function checkEntry(
  entry: ExportedEntry,
  exportedAt: string | undefined,
  broken: (reason: string) => void,
): void {
  if (entryHash(entry) !== entry.hash) {
    broken(`entry ${entry.seq} was changed.`)
  }
  const gone = entry.row_state === 'expired' && mayExpire(entry.operation_type, entry.audit_date, exportedAt)
  if (gone) return
  if (entry.row_state === 'altered' || !entry.row) {
    const state = entry.row ? 'altered' : 'missing'
    broken(`the row of entry ${entry.seq} was already ${state} in the log when it was exported.`)
  } else if (contentHash(entry.row, entry.user_id) !== entry.content_hash) {
    broken(`the row of entry ${entry.seq} was changed.`)
  }
}

export interface Comparison {
  copy: ExportReport
  /** The log as it is now, exported and checked the same way. */
  log: ExportReport
  /** The first entry of the copy the log does not have, and why. */
  difference?: string
}

/**
 * Compare a copy kept elsewhere with a fresh export of the log, entry by entry.
 *
 * One matching hash would not be enough. Someone with the encryption key can
 * seal a run that claims retention removed the entries before that hash, so
 * each entry the log no longer has must be one retention does remove. Both
 * sides are read side by side and never held in memory.
 */
export async function compareWithLog(
  copyLines: AsyncIterable<string>,
  openLog: () => Promise<AsyncIterable<string>>,
): Promise<Comparison> {
  const result: Comparison = { copy: newReport(), log: newReport() }
  const copy = readExport(copyLines, result.copy)
  // Read the start of the copy first: do not export a log for another file.
  let kept = await copy.next()
  const log = readExport(await openLog(), result.log)
  try {
    let current = await log.next()
    while (!kept.done && !result.difference) {
      const span = kept.value
      while (!current.done && current.value.last < span.last) current = await log.next()
      result.difference = differs(span, current.done ? undefined : current.value, result.log)
      kept = await copy.next()
    }
    await drain(copy)
    await drain(log)
    return result
  } finally {
    await copy.return(undefined)
    await log.return(undefined)
  }
}

function differs(kept: Span, now: Span | undefined, log: ExportReport): string | undefined {
  if (!now) return `The log ends at entry ${log.headSeq}. The copy has entry ${kept.last}.`
  if (now.seq > kept.seq) return `Entry ${kept.seq} of the copy is no longer in the log.`
  if (now.last === kept.last && now.hash !== kept.hash) {
    return `Entry ${kept.last} of the log is not entry ${kept.last} of the copy.`
  }
  if (
    now.kind === 'expired' &&
    kept.kind === 'entry' &&
    !mayExpire(kept.operation, kept.date, log.exportedAt)
  ) {
    return `Entry ${kept.seq} (${kept.operation}) was removed from the log as if by retention, which would not remove it.`
  }
  return undefined
}
