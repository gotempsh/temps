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

/** Rows of this type are removed by retention, so a copy outlives them. */
const EXPIRING_OPERATION = 'PERMISSION_DENIED'

export interface EntryReference {
  seq: number
  hash: string
}

export interface CopyReport {
  entries: number
  /** Rows without an entry: those older than the chain. */
  unchainedRows: number
  /** The last entry in the file. */
  head?: EntryReference
  /** The last entry whose row retention never removes. */
  lasting?: EntryReference
  /** The first thing that does not add up, in the file or in the log it is of. */
  problem?: string
}

/** The file is not a complete export. */
export class CopyError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'CopyError'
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
 * Check that an export is complete and that its chain follows from its rows.
 * A broken chain is reported, not thrown: the export of a log that was changed
 * is evidence. It says nothing about the server: compare `head` with it.
 */
export async function checkCopy(lines: AsyncIterable<string>): Promise<CopyReport> {
  const report: CopyReport = { entries: 0, unchainedRows: 0 }
  let number = 0
  let seq = 0
  let previous = GENESIS
  let complete = false

  for await (const text of lines) {
    number += 1
    const fail = (reason: string): never => {
      throw new CopyError(`Line ${number}: ${reason}`)
    }
    const broken = (reason: string): void => {
      report.problem ??= `Line ${number}: ${reason}`
    }
    if (complete) return fail('there is more after the trailer.')
    let line: Record<string, any>
    try {
      line = JSON.parse(text)
    } catch {
      return fail('this is not JSON. The file is damaged or was cut short.')
    }
    if (number === 1) {
      if (line.type !== 'header' || line.format !== EXPORT_FORMAT) {
        fail('this is not an audit log export.')
      }
      if (line.version !== EXPORT_VERSION) {
        fail(`export version ${line.version} is newer than this CLI understands. Update it.`)
      }
      continue
    }
    switch (line.type) {
      case 'unchained_row':
        report.unchainedRows += 1
        break
      case 'entry':
      case 'expired': {
        const last = line.type === 'expired' ? line.last_seq : line.seq
        if (line.version !== ENCODING_VERSION) {
          fail(`entry version ${line.version} is newer than this CLI understands. Update it.`)
        }
        if (line.seq !== seq + 1) broken(`entry ${seq + 1} is missing.`)
        if (line.prev_hash !== previous) {
          broken(`entry ${line.seq} does not follow the entry before it.`)
        }
        if (line.type === 'entry') checkEntry(line as ExportedEntry, broken)
        seq = last
        previous = line.hash
        report.entries += last - line.seq + 1
        report.head = { seq, hash: previous }
        if (line.operation_type !== EXPIRING_OPERATION) report.lasting = report.head
        break
      }
      case 'trailer':
        if (line.lines !== number - 1 || line.head_seq !== seq || line.head_hash !== previous) {
          broken('the trailer does not match the lines before it.')
        }
        complete = true
        break
      default:
        fail(`unknown line type ${JSON.stringify(line.type)}.`)
    }
  }
  if (!complete) {
    throw new CopyError('The file has no trailer: the export was cut short. Export again.')
  }
  return report
}

function checkEntry(entry: ExportedEntry, broken: (reason: string) => void): void {
  if (entryHash(entry) !== entry.hash) {
    broken(`entry ${entry.seq} was changed.`)
  }
  if (entry.row_state === 'altered' || entry.row_state === 'missing') {
    broken(`the row of entry ${entry.seq} was already ${entry.row_state} in the log when it was exported.`)
  }
  if (entry.row_state === 'unchanged') {
    if (!entry.row || contentHash(entry.row, entry.user_id) !== entry.content_hash) {
      broken(`the row of entry ${entry.seq} was changed.`)
    }
  }
}
