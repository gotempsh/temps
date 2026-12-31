// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { createHash } from 'node:crypto'
import { mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { Writable } from 'node:stream'
import type { AuditChainVerificationResponse } from '../../api/types.gen.js'
import { describeResult, exportWarnings, saveExport, verifyAll, withComparison } from './chain.js'
import { checkExport, compareWithLog, contentHash, entryHash, splitLines, type ExportedEntry } from './chain-file.js'

/** More than the 90 days retention keeps a denial, after `AT`. */
const EXPORTED_AT = '2027-06-01T00:00:00.000000Z'
const AT = '2026-12-23T04:26:40.123456Z'

function row(id: number, data = '{}') {
  return {
    id,
    operation_type: 'FIXTURE',
    user_id: null as number | null,
    user_agent: 'fixture',
    ip_address: null,
    audit_date: AT,
    created_at: AT,
    data,
  }
}

/** A well-formed export of `count` rows. */
function exported(count: number, operation = 'FIXTURE'): Record<string, any>[] {
  const lines: Record<string, any>[] = [
    { type: 'header', format: 'temps-audit-export', version: 1, exported_at: EXPORTED_AT },
  ]
  let previous = '0'.repeat(64)
  for (let seq = 1; seq <= count; seq += 1) {
    const content = { ...row(seq, `{"n":"\u2028${seq}"}`), operation_type: operation }
    const entry = {
      type: 'entry',
      version: 1,
      seq,
      prev_hash: previous,
      hash: '',
      content_hash: contentHash(content, null),
      audit_log_id: seq,
      user_id: null,
      operation_type: operation,
      audit_date: AT,
      sealed_at: AT,
      row_state: 'unchanged',
      row: content,
    }
    entry.hash = entryHash(entry as ExportedEntry)
    previous = entry.hash
    lines.push(entry)
  }
  lines.push({
    type: 'trailer',
    lines: lines.length,
    head_seq: count,
    head_hash: previous,
    ends_at_sealed_head: true,
    pending: 0,
  })
  return lines
}

function bytes(lines: Record<string, any>[]): Uint8Array {
  return new TextEncoder().encode(lines.map((line) => `${JSON.stringify(line)}\n`).join(''))
}

/** Cut into small chunks, so lines and characters are split between them. */
function streamOf(data: Uint8Array, size = 7): ReadableStream<Uint8Array> {
  let offset = 0
  return new ReadableStream({
    pull(controller) {
      if (offset >= data.length) return controller.close()
      controller.enqueue(data.slice(offset, offset + size))
      offset += size
    },
  })
}

const linesOf = (lines: Record<string, any>[]) =>
  splitLines(streamOf(bytes(lines)) as unknown as AsyncIterable<Uint8Array>)
const check = (lines: Record<string, any>[]) => checkExport(linesOf(lines))

/** Replace entries `first` to `last` with a run, as retention does. */
function collapse(lines: Record<string, any>[], first: number, last: number): Record<string, any>[] {
  const run = {
    type: 'expired',
    version: 1,
    seq: first,
    last_seq: last,
    prev_hash: lines[first]!.prev_hash,
    hash: lines[last]!.hash,
    operation_type: 'PERMISSION_DENIED',
    audit_date: AT,
  }
  const result = [...lines.slice(0, first), run, ...lines.slice(last + 1)]
  result[result.length - 1] = { ...result.at(-1), lines: result.length - 1 }
  return result
}

describe('the exported chain', () => {
  // The values `version_1_hashes_do_not_change` asserts on the server.
  test('hashes are the ones the server computes', () => {
    const content = contentHash(
      {
        ...row(42, '{"resource_id":"fixture"}'),
        operation_type: 'FIXTURE_CREATED',
        user_id: 7,
        user_agent: 'fixture/1.0 ünïcode',
      },
      7,
    )
    expect(content).toBe('6be013415351a94612b1d75de09eebe1a561495571030ee743b07c459bfcce6a')
    expect(
      entryHash({
        version: 1,
        seq: 1,
        prev_hash: '0'.repeat(64),
        hash: '',
        content_hash: content,
        audit_log_id: 42,
        user_id: 7,
        operation_type: 'FIXTURE_CREATED',
        audit_date: AT,
        sealed_at: '2026-12-23T04:26:41.000000Z',
        row_state: 'unchanged',
        row: null,
      }),
    ).toBe('842da01f8a5aa28a9aa7f1662e032f6404db1932e61e76b3588b863a22b3e8a8')
  })

  test('a complete export adds up', async () => {
    const lines = exported(3)
    const report = await check(lines)
    expect(report.problem).toBeUndefined()
    expect(report.entries).toBe(3)
    expect(report.headSeq).toBe(3)
  })

  test('entries removed by retention keep the chain joined', async () => {
    const lines = collapse(exported(4), 2, 3)
    const report = await check(lines)
    expect(report.problem).toBeUndefined()
    expect(report.entries).toBe(4)
  })

  test('a run that retention merged while the export ran is not a gap', async () => {
    const lines = exported(5, 'PERMISSION_DENIED')
    const [run] = collapse(lines, 2, 4).slice(2)
    lines.splice(4, 1, run!)
    const report = await check(lines)
    expect(report.problem).toBeUndefined()
    expect(report.entries).toBe(5)
  })

  test('retention explains only the rows it removes', async () => {
    const recent = collapse(exported(3, 'PERMISSION_DENIED'), 2, 2)
    recent[0]!.exported_at = AT
    expect((await check(recent)).problem).toContain('retention, which would not remove them')

    const lines = exported(3)
    Object.assign(lines[2]!, { row: null, row_state: 'expired' })
    expect((await check(lines)).problem).toContain('was already missing')
  })

  test('a row that no entry covers is reported unless it is older than the chain', async () => {
    for (const predates of [true, false]) {
      const lines = exported(1)
      lines.splice(1, 0, { type: 'unchained_row', predates_chain: predates, row: row(9) })
      lines.at(-1)!.lines += 1
      const { problem, unchainedRows } = await check(lines)
      expect(unchainedRows).toBe(1)
      if (predates) expect(problem).toBeUndefined()
      else expect(problem).toContain('audit row 9 was written after the chain began')
    }
  })

  test('the actor of a deleted account still checks', async () => {
    const lines = exported(1)
    const entry = lines[1]!
    entry.user_id = 7
    entry.content_hash = contentHash({ ...entry.row, user_id: 7 }, 7)
    entry.hash = entryHash(entry as ExportedEntry)
    lines[2]!.head_hash = entry.hash
    expect((await check(lines)).problem).toBeUndefined()
  })

  test('an edited, removed or reordered line is found', async () => {
    const cases: [string, (lines: Record<string, any>[]) => void][] = [
      ['the row of entry 2 was changed', (lines) => (lines[2]!.row.data = 'edited')],
      ['entry 2 was changed', (lines) => (lines[2]!.operation_type = 'OTHER')],
      ['entry 2 is missing', (lines) => lines.splice(2, 1)],
      ['entry 2 is missing', (lines) => lines.splice(2, 2, lines[3]!, lines[2]!)],
      ['was already missing', (lines) => Object.assign(lines[2]!, { row: null, row_state: 'missing' })],
      ['trailer does not match', (lines) => lines.splice(3, 1)],
    ]
    for (const [problem, change] of cases) {
      const lines = exported(3)
      change(lines)
      expect((await check(lines)).problem).toContain(problem)
    }
  })

  test('a file that is not a whole export is refused', async () => {
    const lines = exported(2)
    await expect(check(lines.slice(0, -1))).rejects.toThrow('no trailer')
    await expect(check([{ type: 'other' }])).rejects.toThrow('not an audit log export')
    await expect(check([...lines, lines[1]!])).rejects.toThrow('after the trailer')
    await expect(check([{ ...lines[0], version: 2 }])).rejects.toThrow('Update it')
    const cut = bytes(lines).slice(0, -200)
    await expect(
      checkExport(splitLines(streamOf(cut) as unknown as AsyncIterable<Uint8Array>)),
    ).rejects.toThrow('cut short')
  })
})

describe('saving an export', () => {
  let folder = ''
  beforeEach(() => {
    folder = mkdtempSync(join(tmpdir(), 'audit-export-'))
  })
  afterEach(() => rmSync(folder, { recursive: true, force: true }))

  test('writes what the server sent, readable by its owner only', async () => {
    const data = bytes(exported(3))
    const path = join(folder, 'log.jsonl')
    const report = await saveExport(streamOf(data), path)
    expect(report.entries).toBe(3)
    const digest = (value: Uint8Array) => createHash('sha256').update(value).digest('hex')
    expect(digest(readFileSync(path))).toBe(digest(data))
    expect(statSync(path).mode & 0o777).toBe(0o600)
    expect(readdirSync(folder)).toEqual(['log.jsonl'])
  })

  test('leaves nothing behind when the export is cut short', async () => {
    const data = bytes(exported(3).slice(0, -1))
    await expect(saveExport(streamOf(data), join(folder, 'log.jsonl'))).rejects.toThrow('cut short')
    expect(readdirSync(folder)).toEqual([])
  })

  test('gives the reason the export failed, not what closing its file raised', async () => {
    // A write still under way when the file is closed fails because of that.
    const file = new Writable({
      write(_chunk, _encoding, done) {
        done()
      },
      destroy(_error, done) {
        done(new Error('write after destroy'))
      },
    })
    queueMicrotask(() => file.emit('open'))
    const cut = streamOf(bytes(exported(3).slice(0, -1)))
    await expect(saveExport(cut, join(folder, 'log.jsonl'), () => file)).rejects.toThrow('cut short')
  })

  test('keeps the export of a log that was changed', async () => {
    const lines = exported(3)
    Object.assign(lines[2]!, { row_state: 'altered' })
    const report = await saveExport(streamOf(bytes(lines)), join(folder, 'log.jsonl'))
    expect(report.problem).toContain('already altered')
    expect(readdirSync(folder)).toEqual(['log.jsonl'])
  })

  test('says when the end of the log is missing or rows are left out', async () => {
    const lines = exported(3)
    Object.assign(lines.at(-1)!, { ends_at_sealed_head: false, pending: 2 })
    const warnings = exportWarnings(await check(lines))
    expect(warnings).toHaveLength(2)
    expect(warnings[0]).toContain('entries may be missing from its end')
    expect(warnings[1]).toContain('2 rows were still waiting')
    expect(exportWarnings(await check(exported(3)))).toEqual([])
  })

  test('a file created meanwhile is not replaced', async () => {
    const path = join(folder, 'log.jsonl')
    const data = bytes(exported(3))
    let sent = false
    const stream = new ReadableStream<Uint8Array>({
      pull(controller) {
        if (sent) return controller.close()
        sent = true
        writeFileSync(path, 'someone else')
        controller.enqueue(data)
      },
    })
    await expect(saveExport(stream, path)).rejects.toThrow('was created while')
    expect(readFileSync(path, 'utf8')).toBe('someone else')
    expect(readdirSync(folder)).toEqual(['log.jsonl'])
  })

  test('a file that fails while the next chunk is awaited ends the export', async () => {
    let cancelled = false
    // One chunk, then nothing: a server that is still reading.
    const stream = new ReadableStream<Uint8Array>({
      start: (controller) => controller.enqueue(bytes(exported(1).slice(0, 1))),
      cancel: () => {
        cancelled = true
      },
    })
    const failing = () => {
      const file = new Writable({
        write: (_chunk, _encoding, done) => void setTimeout(() => done(new Error('disk full')), 5),
      })
      setTimeout(() => file.emit('open'), 0)
      return file
    }
    await expect(saveExport(stream, join(folder, 'log.jsonl'), failing)).rejects.toThrow('disk full')
    expect(cancelled).toBe(true)
    expect(readdirSync(folder)).toEqual([])
  })
})

describe('comparing with a copy', () => {
  const compare = (copy: Record<string, any>[], log: Record<string, any>[]) =>
    compareWithLog(linesOf(copy), async () => linesOf(log))

  test('a log that grew, or lost only what retention removes, has everything', async () => {
    const denials = exported(6, 'PERMISSION_DENIED')
    const cases: [Record<string, any>[], Record<string, any>[]][] = [
      [exported(3), exported(5)],
      [exported(3), exported(3)],
      [exported(0), exported(3)],
      [denials, collapse(denials, 2, 5)],
      [denials, collapse(denials, 1, 6)],
      [collapse(denials, 2, 3), collapse(denials, 1, 5)],
    ]
    for (const [copy, log] of cases) {
      const result = await compare(copy, log)
      expect(result.difference).toBeUndefined()
      expect(result.log.problem).toBeUndefined()
      expect(result.copy.entries).toBe(copy.at(-1)!.head_seq)
    }
  })

  test('a log cut back or written again is found', async () => {
    expect((await compare(exported(4), exported(2))).difference).toBe(
      'The log ends at entry 2. The copy has entry 3.',
    )
    // The same length and well formed, with other content.
    expect((await compare(exported(4), exported(4, 'OTHER'))).difference).toBe(
      'Entry 1 of the log is not entry 1 of the copy.',
    )
  })

  // Both need the encryption key: the runs are sealed and the hashes join, so
  // the last entry is the same on both sides.
  test('entries hidden in a run sealed as retention are found', async () => {
    const copy = exported(6)
    for (const [first, last] of [[2, 4], [2, 6]] as const) {
      const log = collapse(copy, first, last)
      expect((await check(log)).problem).toBeUndefined()
      const { difference } = await compare(copy, log)
      expect(difference).toContain('Entry 2 (FIXTURE) was removed from the log as if by retention')
    }
    const denials = exported(3, 'PERMISSION_DENIED')
    const log = collapse(denials, 2, 2)
    log[0]!.exported_at = AT
    expect((await compare(denials, log)).difference).toContain('Entry 2 (PERMISSION_DENIED)')
  })

  test('a file that is not an export is refused before the log is read', async () => {
    let opened = false
    const open = async () => {
      opened = true
      return linesOf(exported(1))
    }
    await expect(compareWithLog(linesOf([{ type: 'other' }]), open)).rejects.toThrow(
      'not an audit log export',
    )
    expect(opened).toBe(false)
    await expect(compare(exported(2), exported(2).slice(0, -1))).rejects.toThrow('cut short')
    await expect(compare(exported(2).slice(0, -1), exported(2))).rejects.toThrow('cut short')
  })

  test('a row changed for good does not stop later copies from being compared', async () => {
    const altered = (count: number) => {
      const lines = exported(count)
      Object.assign(lines[1]!, { row_state: 'altered' })
      return lines
    }
    const broken = await verifyAll(async () => page({ status: 'broken', problem_count: 1 }))
    const same = withComparison(broken, await compare(altered(3), altered(4)))
    expect(same.copy).toMatchObject({ head_seq: 3, difference: null })
    expect(describeResult(same).ok).toBe(false)
    expect(describeResult(same).notes.join(' ')).toContain('up to entry 3')
    const cut = withComparison(broken, await compare(altered(3), altered(2)))
    expect(cut.copy!.difference).toContain('The log ends at entry 2')
  })

  test('rows of the copy that no entry covers are said not to be compared', async () => {
    const copy = exported(2)
    copy.splice(1, 0, { type: 'unchained_row', predates_chain: true, row: row(9) })
    copy.at(-1)!.lines += 1
    const intact = await verifyAll(async () => page())
    const { ok, notes, warnings } = describeResult(
      withComparison(intact, await compare(copy, exported(2))),
    )
    expect(ok).toBe(true)
    expect(notes.join(' ')).toContain('every entry of the copy, up to entry 2')
    expect(warnings).toEqual(['1 rows in the copy have no entry and were not compared.'])
  })

  test('an entry altered to an unknown version is a change, not a reason to stop', async () => {
    const log = exported(3)
    log[2]!.version = 2
    const intact = await verifyAll(async () => page())
    const result = withComparison(intact, await compare(exported(3), log))
    expect(result.copy!.difference).toContain('entry 2 has version 2')
    expect(describeResult(result).ok).toBe(false)
  })

  test('what the comparison finds decides, whatever the server said', async () => {
    const intact = await verifyAll(async () => page())
    const cut = withComparison(intact, await compare(exported(3), exported(2)))
    expect(cut.status).toBe('broken')
    expect(describeResult(cut)).toMatchObject({
      ok: false,
      headline: 'The audit log is not the one in the copy.',
    })
    const edited = exported(3)
    edited[2]!.row.data = 'edited'
    expect(withComparison(intact, await compare(exported(3), edited)).copy!.difference).toContain(
      'the row of entry 2 was changed',
    )
    const damaged = withComparison(intact, await compare(edited, exported(3)))
    expect(damaged.status).toBe('intact')
    expect(describeResult(damaged)).toMatchObject({ ok: false })
    expect(describeResult(damaged).headline).toContain('The copy does not add up')
    const empty = describeResult(withComparison(intact, await compare(exported(0), exported(3))))
    expect(empty.ok).toBe(false)
    expect(empty.headline).toContain('nothing to compare')
  })
})

function page(over: Partial<AuditChainVerificationResponse> = {}): AuditChainVerificationResponse {
  return {
    status: 'intact',
    entries_checked: 10,
    entries_expired: 0,
    problem_count: 0,
    pending_rows: 0,
    rows_before_chain: 0,
    started_at: AT,
    head_seq: 10,
    head_hash: 'aa',
    ...over,
  }
}

describe('verifying the log', () => {
  test('pages are followed and combined, and one bad page decides', async () => {
    const problem = { kind: 'row_altered' as const, seq: 3, detail: 'The audit row was changed.' }
    const pages = [
      page({ status: 'broken', next_cursor: 'entry:10', problem_count: 1, first_problem: problem, rows_before_chain: 4 }),
      page({ status: 'incomplete', next_cursor: 'row:5', entries_expired: 2 }),
      page({ status: 'intact', entries_checked: 0, rows_before_chain: 3, head_seq: null, head_hash: null }),
    ]
    const cursors: (string | undefined)[] = []
    const result = await verifyAll(async (query) => {
      cursors.push(query.cursor)
      return pages[cursors.length - 1]!
    })
    expect(cursors).toEqual([undefined, 'entry:10', 'row:5'])
    expect(result).toMatchObject({
      status: 'broken',
      entries_checked: 20,
      entries_expired: 2,
      problem_count: 1,
      first_problem: problem,
      rows_before_chain: 7,
      head_seq: 10,
      head_hash: 'aa',
    })
    expect(describeResult(result).ok).toBe(false)
  })

  test('a chain that started during the check is not called intact', async () => {
    const pages = [
      page({ status: 'incomplete', next_cursor: 'before:5', entries_checked: 0, head_seq: null }),
      page({ status: 'intact', entries_checked: 0, head_seq: null }),
    ]
    expect((await verifyAll(async () => pages.shift()!)).status).toBe('not_started')
  })

  test('a server that does not advance ends in an error', async () => {
    const stuck = async () => page({ status: 'incomplete', next_cursor: 'entry:1' })
    await expect(verifyAll(stuck)).rejects.toThrow('did not get past entry:1')
  })

  test('rows older than the chain and rows left waiting are said plainly', async () => {
    const now = Date.parse(AT) + 60 * 60 * 1000
    const old = describeResult(await verifyAll(async () => page({ rows_before_chain: 12 })), now)
    expect(old.ok).toBe(true)
    expect(old.warnings).toEqual([`12 rows predate the chain (${AT}). Changes to them cannot be detected.`])

    const waiting = await verifyAll(async () => page({ pending_rows: 3, oldest_pending_at: AT }))
    expect(describeResult(waiting, now).warnings.join(' ')).toContain('3 rows have waited')
    expect(describeResult(waiting, Date.parse(AT) + 1000).warnings).toEqual([])

    const fresh = await verifyAll(async () => page({ status: 'not_started', entries_checked: 0 }))
    expect(describeResult(fresh).headline).toContain('No audit row is covered yet')
  })
})
