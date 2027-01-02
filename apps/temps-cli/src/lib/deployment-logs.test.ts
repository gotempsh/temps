// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  LATE_LOG_WINDOW_MS,
  MAX_LOG_TAIL,
  deploymentLogsAreOver,
  isTerminalDeploymentStatus,
  jobHasStarted,
  jobIsFinal,
  jobLogCanGrow,
  logTailWasCut,
  newJobLogCursor,
  readNewJobLogLines,
  serverTimeMs,
  splitLogLines,
  toMs,
  type ReadJobLog,
} from './deployment-logs.js'

/**
 * A job log as the server keeps and serves it: appended to, numbered by the
 * count of lines at the time of writing, and read whole or by its last lines.
 */
class FakeLog {
  lines: string[] = []
  /** The `tail` of every read, `undefined` for a read of the whole log. */
  reads: Array<number | undefined> = []
  /** Run once, when the next read arrives: lines written while it is in flight. */
  duringNextRead: (() => void) | undefined
  /** A server too old to know `tail` always sends the whole log. */
  ignoresTail = false

  append(message: string, line = this.lines.length + 1): void {
    this.lines.push(JSON.stringify({ level: 'info', message, timestamp: `2026-01-01T00:00:00.${String(this.lines.length).padStart(6, '0')}Z`, line }))
  }

  /** A line exactly as another one: same text, same number, same time. */
  appendCopy(of = this.lines.length - 1, times = 1): void {
    for (let index = 0; index < times; index++) this.lines.push(this.lines[of]!)
  }

  appendMany(count: number, label = 'line'): void {
    for (let index = 0; index < count; index++) this.append(`${label} ${this.lines.length + 1}`)
  }

  read: ReadJobLog = async (tail) => {
    this.reads.push(tail)
    const written = this.duringNextRead
    this.duringNextRead = undefined
    written?.()
    const served = tail === undefined || this.ignoresTail ? this.lines : this.lines.slice(-tail)
    return served.map((line) => `${line}\n`).join('')
  }
}

describe('reading what was appended to a job log', () => {
  test('the first read takes the whole log, later ones only a window at its end', async () => {
    const log = new FakeLog()
    log.appendMany(500)
    const cursor = newJobLogCursor()

    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines)
    expect(log.reads).toEqual([undefined])

    // Nothing new: a window just large enough to find the place again.
    expect(await readNewJobLogLines(log.read, cursor)).toEqual([])
    log.appendMany(2)
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(500))
    expect(log.reads.slice(1)).toEqual([4, 4])
    expect(cursor.delivered).toBe(502)
  })

  test('new lines that fill the window up to its first line cost one more read, not a guess', async () => {
    // The window then begins with the last line handed out: the line before
    // it, which the place is checked against, is not in it.
    const log = new FakeLog()
    log.appendMany(500)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)
    log.reads = []

    log.appendMany(3)
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(500))
    expect(log.reads).toEqual([4, 16])
  })

  test('the window follows how much the log grew the time before', async () => {
    const log = new FakeLog()
    log.appendMany(10)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)
    await readNewJobLogLines(log.read, cursor)

    log.appendMany(3)
    await readNewJobLogLines(log.read, cursor)
    log.appendMany(3)
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(13))
    // Twice the previous batch, plus the lines that mark the place.
    expect(log.reads.at(-1)).toBe(10)
  })

  test('a burst larger than the window costs one more read, sized by the line numbers', async () => {
    const log = new FakeLog()
    log.appendMany(20)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)
    await readNewJobLogLines(log.read, cursor)
    log.reads = []

    log.appendMany(2000)
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(20))
    expect(log.reads).toEqual([4, 2504])
    expect(cursor.delivered).toBe(2020)
  })

  test('lines written while a read is in flight are neither lost nor read twice', async () => {
    const log = new FakeLog()
    log.appendMany(5)
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(log.read, cursor))]

    for (let round = 0; round < 50; round++) {
      log.appendMany(round % 7)
      log.duringNextRead = () => log.appendMany(round % 5)
      seen.push(...(await readNewJobLogLines(log.read, cursor)))
    }
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
  })

  test('lines written between the two reads of a catch-up are still read once', async () => {
    const log = new FakeLog()
    log.appendMany(10)
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(log.read, cursor))]

    log.appendMany(300)
    let reads = 0
    const read: ReadJobLog = (tail) => {
      // More is written before every read of this poll, the second one too.
      if (reads++ > 0) log.appendMany(40)
      return log.read(tail)
    }
    seen.push(...(await readNewJobLogLines(read, cursor)))
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
  })

  test('two lines given the same number by two writers are both read', async () => {
    // The server numbers a line by counting the log, so two writers of one
    // log can both be given the next number.
    const log = new FakeLog()
    log.appendMany(16)
    log.append('Streaming container logs', 17)
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(log.read, cursor))]

    // The second line numbered 17 arrives after a read saw the first one.
    log.append('Health check URL', 17)
    log.append('Health check passed', 19)
    seen.push(...(await readNewJobLogLines(log.read, cursor)))

    expect(seen).toEqual(log.lines)
    expect(seen.map((line) => JSON.parse(line).line).slice(-3)).toEqual([17, 17, 19])
  })

  test('a plain-text log is read by position, so its repeated lines are all kept', async () => {
    const lines = ['Building image...', '.', '.']
    const reads: Array<number | undefined> = []
    const read: ReadJobLog = async (tail) => {
      reads.push(tail)
      return lines.join('\n')
    }
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(read, cursor))]
    lines.push('.', '.', 'done')
    seen.push(...(await readNewJobLogLines(read, cursor)))

    expect(seen).toEqual(lines)
    // Nothing in a plain line says where it sits: the whole log each time.
    expect(reads).toEqual([undefined, undefined])
  })

  test('a server that does not know tail sends the whole log, read just the same', async () => {
    const log = new FakeLog()
    log.ignoresTail = true
    log.appendMany(50)
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(log.read, cursor))]
    log.appendMany(7)
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    seen.push(...(await readNewJobLogLines(log.read, cursor)))

    expect(seen).toEqual(log.lines)
    // One read per poll: the place is found in the first answer.
    expect(log.reads).toHaveLength(3)
  })

  test('a failed read moves nothing: the next one brings the same lines', async () => {
    const log = new FakeLog()
    log.appendMany(8)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)
    log.appendMany(4)

    const failing: ReadJobLog = async () => {
      throw new Error('connection reset')
    }
    const before = structuredClone(cursor)
    await expect(readNewJobLogLines(failing, cursor)).rejects.toThrow('connection reset')
    expect(cursor).toEqual(before)
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(8))
  })

  test('a window cut short by the server falls back to the whole log', async () => {
    // The server reads at most 8 MiB for a window, so a window can hold
    // fewer lines than asked for without being the whole log.
    const log = new FakeLog()
    log.appendMany(10)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)
    log.appendMany(40)
    log.reads = []

    const capped: ReadJobLog = async (tail) => {
      const text = await log.read(tail)
      return tail === undefined ? text : splitLogLines(text).slice(-2).join('\n')
    }
    expect(await readNewJobLogLines(capped, cursor)).toEqual(log.lines.slice(10))
    expect(log.reads).toEqual([4, undefined])
  })

  test('asked to, it reads the whole log at once and finds its place in it', async () => {
    // For a server whose windows fail where a read of the whole log works.
    const log = new FakeLog()
    log.appendMany(10)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)
    log.appendMany(3)
    await readNewJobLogLines(log.read, cursor)
    log.appendMany(5)
    log.reads = []

    expect(await readNewJobLogLines(log.read, cursor, { whole: true })).toEqual(log.lines.slice(13))
    expect(log.reads).toEqual([undefined])
    // The next read, not told so, asks for a window again.
    log.appendMany(1)
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(18))
    expect(log.reads).toEqual([undefined, 4])
  })

  test('a burst no window reaches back over is read from the whole log', async () => {
    const log = new FakeLog()
    log.appendMany(20)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)
    log.reads = []

    // More is written before each read than the read asks for.
    log.appendMany(50)
    const read: ReadJobLog = (tail) => {
      if (tail !== undefined) log.appendMany(tail * 8)
      return log.read(tail)
    }
    expect(await readNewJobLogLines(read, cursor)).toEqual(log.lines.slice(20))
    expect(log.reads.length).toBe(4)
    expect(log.reads.at(-1)).toBeUndefined()
    expect(cursor.delivered).toBe(log.lines.length)
    // And the next read is a window again, which finds its place.
    log.appendMany(2)
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(-2))
    expect(log.reads.at(-1)).toBe(4)
  })

  test('the same message written many times is read as many times', async () => {
    // What repeats in a structured log is the message: the number and the
    // time of each line still tell them apart.
    const log = new FakeLog()
    const cursor = newJobLogCursor()
    const seen: string[] = []
    for (let round = 0; round < 30; round++) {
      for (let index = 0; index < round % 5; index++) log.append('Waiting for the container...')
      seen.push(...(await readNewJobLogLines(log.read, cursor)))
    }
    expect(seen).toEqual(log.lines)
    expect(new Set(seen.map((line) => JSON.parse(line).message)).size).toBe(1)
  })

  test('lines that are the same to the last character are each read once', async () => {
    const log = new FakeLog()
    log.appendMany(10)
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(log.read, cursor))]

    // A copy of the last line read, alone, then followed by others.
    log.appendCopy()
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
    log.appendCopy()
    log.appendMany(2)
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
    // A copy that arrives together with more lines than the window holds.
    log.appendCopy()
    log.appendCopy()
    log.appendMany(40)
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
    expect(cursor.delivered).toBe(log.lines.length)
  })

  test('a long run of one and the same line is counted, not guessed', async () => {
    const log = new FakeLog()
    log.appendMany(4)
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(log.read, cursor))]
    log.reads = []

    // The run grows by one to nine copies between reads, to sixty in all.
    let rounds = 0
    for (; log.lines.length < 64; rounds++) {
      log.appendCopy(3, Math.min(64 - log.lines.length, (rounds % 9) + 1))
      seen.push(...(await readNewJobLogLines(log.read, cursor)))
      expect(seen.length).toBe(log.lines.length)
    }
    log.appendMany(3)
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
    // The window grows with the run, which has to be seen from its
    // beginning: still one read each time, and never the whole log.
    expect(log.reads).toHaveLength(rounds + 1)
    expect(log.reads.every((tail) => tail !== undefined)).toBe(true)
  })

  test('a copy of the last line read that begins the window is not taken for it', async () => {
    const log = new FakeLog()
    log.appendMany(10)
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(log.read, cursor))]

    // The window of four holds the copy and three new lines, and not the
    // line that was read: taking the copy for it would lose the copy.
    log.appendCopy()
    log.appendMany(3)
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
  })

  test('a line written once more further on is not taken for the place', async () => {
    const log = new FakeLog()
    log.appendMany(10)
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(log.read, cursor))]

    // The last line read comes again after two others: the place is where
    // it follows the line it followed, not where it stands last.
    log.appendMany(2)
    log.appendCopy(9)
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
    log.appendMany(1)
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
  })

  test('a log that begins with a run of one and the same line', async () => {
    const log = new FakeLog()
    log.append('same')
    const cursor = newJobLogCursor()
    const seen = [...(await readNewJobLogLines(log.read, cursor))]
    for (let round = 0; round < 6; round++) {
      log.appendCopy(0, round)
      seen.push(...(await readNewJobLogLines(log.read, cursor)))
    }
    log.appendMany(5)
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen).toEqual(log.lines)
  })

  test('another log put in its place is read from its first line', async () => {
    const log = new FakeLog()
    log.appendMany(6)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)

    // Other entries altogether, fewer or more than were read.
    for (const count of [3, 8]) {
      const other = new FakeLog()
      other.appendMany(count, `other ${count}`)
      const from = structuredClone(cursor)
      expect(await readNewJobLogLines(other.read, from)).toEqual(other.lines)
      expect(from.delivered).toBe(count)
      // It is then followed like any log.
      other.appendMany(2, 'more')
      expect(await readNewJobLogLines(other.read, from)).toEqual(other.lines.slice(count))
    }
  })

  test('a log cut short repeats nothing, and is read again once it grew past what was read', async () => {
    const log = new FakeLog()
    log.appendMany(8)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)

    // The same log, without its last five lines.
    log.lines.length = 3
    expect(await readNewJobLogLines(log.read, cursor)).toEqual([])
    expect(await readNewJobLogLines(log.read, cursor)).toEqual([])
    expect(cursor.delivered).toBe(8)
    // Back to what it was, and further: only what is past the eighth line.
    log.appendMany(7)
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(8))
    expect(cursor.delivered).toBe(10)
  })

  test('an answer with nothing in it, after lines were read, changes nothing', async () => {
    const log = new FakeLog()
    log.appendMany(8)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)
    log.appendMany(2)

    const before = structuredClone(cursor)
    expect(await readNewJobLogLines(async () => '', cursor)).toEqual([])
    expect(cursor).toEqual({ ...before, lastBatch: 0 })
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(8))
  })

  test('a log whose lines moved is followed from where the last lines read are now', async () => {
    // Lines were put in before the ones read (an older part of the log was
    // brought back): what follows the last line read is what is new.
    const log = new FakeLog()
    log.appendMany(6)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)

    const moved = new FakeLog()
    moved.lines = [log.lines[0]!, 'brought back 1', 'brought back 2', ...log.lines.slice(1)]
    moved.appendMany(2, 'new')
    expect(await readNewJobLogLines(moved.read, cursor, { whole: true })).toEqual(moved.lines.slice(-2))
  })

  test('a plain-text log replaced by another one is read from its first line', async () => {
    let lines = ['Cloning', 'Building', 'Done']
    const read: ReadJobLog = async () => lines.join('\n')
    const cursor = newJobLogCursor()
    expect(await readNewJobLogLines(read, cursor)).toEqual(lines)
    lines = ['Restarted', 'Cloning']
    expect(await readNewJobLogLines(read, cursor)).toEqual(lines)
    lines.push('Building')
    expect(await readNewJobLogLines(read, cursor)).toEqual(['Building'])
  })

  test('a log with nothing in it yet is read whole until it has a line', async () => {
    const log = new FakeLog()
    const cursor = newJobLogCursor()
    expect(await readNewJobLogLines(log.read, cursor)).toEqual([])
    expect(await readNewJobLogLines(log.read, cursor)).toEqual([])
    log.appendMany(2)
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines)
    expect(log.reads).toEqual([undefined, undefined, undefined])
  })

  test('the window never asks for more than the server accepts', async () => {
    const log = new FakeLog()
    log.appendMany(3)
    const cursor = newJobLogCursor()
    await readNewJobLogLines(log.read, cursor)
    cursor.lastBatch = MAX_LOG_TAIL
    log.appendMany(2)
    log.reads = []
    expect(await readNewJobLogLines(log.read, cursor)).toEqual(log.lines.slice(3))
    expect(log.reads).toEqual([MAX_LOG_TAIL])
  })

  test('any mix of writes and reads gives every line once, in order', async () => {
    // A fixed sequence standing in for chance, so a failure can be replayed.
    let seed = 42
    const next = (below: number) => {
      seed = (seed * 1103515245 + 12345) % 2147483648
      return seed % below
    }
    const log = new FakeLog()
    const cursor = newJobLogCursor()
    const seen: string[] = []
    for (let round = 0; round < 400; round++) {
      const burst = next(10) === 0 ? next(900) : next(6)
      for (let index = 0; index < burst; index++) {
        // One line in twenty takes the number of the line before it.
        log.append(`line ${log.lines.length + 1}`, next(20) === 0 ? log.lines.length : log.lines.length + 1)
        // And one in fifteen is written twice or more, the same to the last character.
        if (next(15) === 0) log.appendCopy(log.lines.length - 1, 1 + next(4))
      }
      if (next(4) === 0) log.duringNextRead = () => log.appendMany(next(30))
      seen.push(...(await readNewJobLogLines(log.read, cursor)))
    }
    seen.push(...(await readNewJobLogLines(log.read, cursor)))
    expect(seen.length).toBe(log.lines.length)
    expect(seen).toEqual(log.lines)
  })
})

describe('whether the last lines of a log were cut short by the server', () => {
  const numbered = (from: number, count: number) =>
    Array.from({ length: count }, (_, index) => JSON.stringify({ level: 'info', message: `m${from + index}`, line: from + index })).join('\n')

  test('not when as many lines came as were asked for', () => {
    expect(logTailWasCut(numbered(901, 100), 100)).toBe(false)
    // A server too old to know `tail` sends more.
    expect(logTailWasCut(numbered(1, 500), 100)).toBe(false)
  })

  test('not when the log is simply shorter than what was asked for', () => {
    expect(logTailWasCut(numbered(1, 40), 100)).toBe(false)
    expect(logTailWasCut('', 100)).toBe(false)
  })

  test('when fewer lines came and they do not begin at the first line of the log', () => {
    // The server stopped at its byte bound before reaching line 901.
    expect(logTailWasCut(numbered(961, 40), 100)).toBe(true)
  })

  test('a plain-text answer says so only by its size', () => {
    expect(logTailWasCut('one\ntwo\n', 100)).toBe(false)
    expect(logTailWasCut(`${'x'.repeat(2 * 1024 * 1024)}\nlast\n`, 100)).toBe(true)
  })
})

describe('splitLogLines', () => {
  test('keeps the lines in order and drops the blank ones', () => {
    expect(splitLogLines('first\n\n  \nsecond\n')).toEqual(['first', 'second'])
    expect(splitLogLines('')).toEqual([])
  })
})

describe('whether a job log can still grow', () => {
  const now = Date.parse('2026-06-01T12:00:00Z')
  const ago = (ms: number) => new Date(now - ms).toISOString()

  test('a job that has not begun has no log', () => {
    for (const status of ['pending', 'queued', 'waiting']) {
      expect(jobHasStarted(status)).toBe(false)
      expect(jobLogCanGrow({ status }, now)).toBe(false)
    }
  })

  test('a running job, or one in a state this CLI does not know, can', () => {
    expect(jobLogCanGrow({ status: 'running' }, now)).toBe(true)
    expect(jobLogCanGrow({ status: 'paused' }, now)).toBe(true)
    expect(jobIsFinal('running')).toBe(false)
  })

  test('a job that ended can for a while longer, by the server clock', () => {
    for (const status of ['success', 'failure', 'cancelled', 'skipped']) {
      expect(jobIsFinal(status)).toBe(true)
      expect(jobLogCanGrow({ status, finished_at: ago(1000) }, now)).toBe(true)
      expect(jobLogCanGrow({ status, finished_at: ago(LATE_LOG_WINDOW_MS - 1) }, now)).toBe(true)
      expect(jobLogCanGrow({ status, finished_at: ago(LATE_LOG_WINDOW_MS) }, now)).toBe(false)
    }
  })

  test('a job that ended at an unknown time cannot', () => {
    expect(jobLogCanGrow({ status: 'success' }, now)).toBe(false)
    expect(jobLogCanGrow({ status: 'skipped', finished_at: null }, now)).toBe(false)
    expect(jobLogCanGrow({ status: 'success', finished_at: 'soon' }, now)).toBe(false)
  })

  test('reads the epoch seconds and milliseconds of older servers', () => {
    expect(jobLogCanGrow({ status: 'success', finished_at: Math.floor(now / 1000) - 5 }, now)).toBe(true)
    expect(jobLogCanGrow({ status: 'success', finished_at: now - 60_000 }, now)).toBe(false)
    expect(toMs('2026-06-01T12:00:00Z')).toBe(now)
    expect(toMs(null)).toBeUndefined()
    expect(toMs(undefined)).toBeUndefined()
  })
})

describe('whether the logs of a deployment are over', () => {
  const now = Date.parse('2026-06-01T12:00:00Z')
  const ago = (ms: number) => new Date(now - ms).toISOString()
  const long = 10 * 60_000

  test('not while the deployment is going, whatever its jobs say', () => {
    for (const status of ['pending', 'running', 'building', 'queued']) {
      expect(isTerminalDeploymentStatus(status)).toBe(false)
      expect(deploymentLogsAreOver({ status }, [{ status: 'success', finished_at: ago(long) }], now)).toBe(false)
    }
    expect(isTerminalDeploymentStatus(undefined)).toBe(false)
  })

  test('once it ended long ago and no job can write any more', () => {
    for (const status of ['completed', 'success', 'deployed', 'failed', 'error', 'cancelled', 'stopped']) {
      const jobs = [{ status: 'success', finished_at: ago(long) }, { status: 'pending' }]
      expect(deploymentLogsAreOver({ status, finished_at: ago(long) }, jobs, now)).toBe(true)
    }
  })

  test('not right after it ended: the jobs that follow still have to start', () => {
    const jobs = [{ status: 'success', finished_at: ago(long) }, { status: 'pending' }]
    expect(deploymentLogsAreOver({ status: 'completed', finished_at: ago(2000) }, jobs, now)).toBe(false)
    expect(deploymentLogsAreOver({ status: 'completed', finished_at: ago(LATE_LOG_WINDOW_MS) }, jobs, now)).toBe(true)
  })

  test('not while a job runs or ended a moment ago', () => {
    const ended = { status: 'completed', finished_at: ago(long) }
    expect(deploymentLogsAreOver(ended, [{ status: 'running' }], now)).toBe(false)
    expect(deploymentLogsAreOver(ended, [{ status: 'success', finished_at: ago(3000) }], now)).toBe(false)
  })

  test('a deployment that ended at an unknown time ended long ago', () => {
    expect(deploymentLogsAreOver({ status: 'cancelled', finished_at: null }, [{ status: 'cancelled' }], now)).toBe(true)
  })
})

describe('serverTimeMs', () => {
  test('is the Date header of the answer, so a wrong local clock does not matter', () => {
    const response = new Response('', { headers: { date: 'Mon, 01 Jun 2026 12:00:00 GMT' } })
    expect(serverTimeMs(response, 5)).toBe(Date.parse('2026-06-01T12:00:00Z'))
  })

  test('falls back to the local clock without a readable header', () => {
    expect(serverTimeMs(new Response(''), 1234)).toBe(1234)
    expect(serverTimeMs(new Response('', { headers: { date: 'yesterday' } }), 1234)).toBe(1234)
    expect(serverTimeMs(undefined, 1234)).toBe(1234)
  })
})
