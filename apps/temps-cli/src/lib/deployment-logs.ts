// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Reading a deployment's job logs while it runs, a piece at a time.
 *
 * The server answers `GET .../jobs/{job_id}/logs` with the whole log, or with
 * its last `tail` lines. A log is only ever appended to, so what was written
 * since the previous read is the end of a small window: the reader asks for a
 * window sized after the previous read, finds the last line it handed out in
 * it and returns what follows. Only when that line is not in the window (a
 * burst, a long cut) does it ask again for a larger one.
 *
 * Lines are matched by their text, not by their `line` number: two writers of
 * one log can be given the same number, and dropping "a line already seen"
 * by number loses the second one.
 */

// `stopped` is where the server leaves a deployment that was superseded
// mid-flight (a rollback or a newer deploy stopped it): it never went live,
// so watching it ends as a failure instead of waiting out the timeout.
export const DEPLOYMENT_FAILURE_STATUSES = ['failed', 'error', 'cancelled', 'stopped']
export const DEPLOYMENT_SUCCESS_STATUSES = ['success', 'completed', 'deployed']
export const DEPLOYMENT_TERMINAL_STATUSES = [...DEPLOYMENT_SUCCESS_STATUSES, ...DEPLOYMENT_FAILURE_STATUSES]

const JOB_NOT_STARTED_STATUSES = new Set(['pending', 'queued', 'waiting'])
const JOB_FINAL_STATUSES = new Set(['success', 'failure', 'cancelled', 'skipped'])

/**
 * How long after a job ended its log may still grow. A deploy job ends when
 * the container is healthy, while the server keeps copying the container's
 * start-up output into that job's log for 15 seconds more.
 */
export const LATE_LOG_WINDOW_MS = 20_000

/** Largest `tail` the server accepts. */
export const MAX_LOG_TAIL = 100_000

/**
 * Lines a window holds beyond the last line handed out and the new ones: the
 * line before, which the place is checked against, and two to spare.
 */
const WINDOW_MARGIN = 3

/** Windows tried before the whole log is read. */
const MAX_WINDOWS = 3

/** The part of a job a log read depends on. */
export interface JobProgress {
  status: string
  /** ISO 8601 (older servers sent epoch seconds or milliseconds). */
  finished_at?: string | number | null
}

/**
 * A timestamp in milliseconds, or `undefined` when it cannot be read.
 * The API sends ISO 8601; older servers sent epoch seconds or milliseconds.
 */
export function toMs(timestamp: string | number | null | undefined): number | undefined {
  if (timestamp === null || timestamp === undefined) return undefined
  const ms =
    typeof timestamp === 'string'
      ? Date.parse(timestamp)
      : timestamp < 946684800000
        ? timestamp * 1000
        : timestamp
  return Number.isFinite(ms) ? ms : undefined
}

/**
 * The server's clock when it answered, from the `Date` header, so that its
 * timestamps are compared with its own time and not with this machine's.
 * Falls back to the local clock when the header is missing.
 */
export function serverTimeMs(response: { headers: { get(name: string): string | null } } | undefined, now: number = Date.now()): number {
  const header = response?.headers.get('date')
  const ms = header ? Date.parse(header) : NaN
  return Number.isFinite(ms) ? ms : now
}

export function isTerminalDeploymentStatus(status: string | undefined): boolean {
  return status !== undefined && DEPLOYMENT_TERMINAL_STATUSES.includes(status)
}

/** Whether the job has begun, so that it may have a log to read. */
export function jobHasStarted(status: string): boolean {
  return !JOB_NOT_STARTED_STATUSES.has(status)
}

/** Whether the job ended, whatever the outcome. */
export function jobIsFinal(status: string): boolean {
  return JOB_FINAL_STATUSES.has(status)
}

/**
 * Whether more lines can still be appended to the job's log: it is running
 * (or in a state this CLI does not know), or it ended less than
 * {@link LATE_LOG_WINDOW_MS} ago by the server's clock. A job that has not
 * begun has no log yet.
 */
export function jobLogCanGrow(job: JobProgress, serverNowMs: number): boolean {
  if (!jobHasStarted(job.status)) return false
  if (!JOB_FINAL_STATUSES.has(job.status)) return true
  const finished = toMs(job.finished_at)
  return finished !== undefined && serverNowMs - finished < LATE_LOG_WINDOW_MS
}

/**
 * Whether nothing more will be written to any log of the deployment: it is in
 * a terminal state, no job's log can grow, and the jobs that run after the
 * deployment is marked complete have had the time to start.
 */
export function deploymentLogsAreOver(
  deployment: { status: string; finished_at?: string | number | null },
  jobs: JobProgress[],
  serverNowMs: number,
): boolean {
  if (!isTerminalDeploymentStatus(deployment.status)) return false
  const finished = toMs(deployment.finished_at)
  if (finished !== undefined && serverNowMs - finished < LATE_LOG_WINDOW_MS) return false
  return !jobs.some((job) => jobLogCanGrow(job, serverNowMs))
}

/** The non-blank lines of a log, in order. */
export function splitLogLines(text: string): string[] {
  return text.split('\n').filter((line) => line.trim() !== '')
}

/**
 * Where one job's log was read up to: how many lines were handed out, and
 * what the end of them looks like, so that the place can be found again in a
 * read that holds only the end of the log.
 */
export interface JobLogCursor {
  /** Lines handed out so far. */
  delivered: number
  /** The first line ever handed out: it tells this log from another put in its place. */
  first: string | undefined
  /** The last line handed out. */
  last: string | undefined
  /** How many times in a row `last` ends what was handed out (1 unless lines repeat). */
  repeats: number
  /** The line before those; `undefined` when they begin the log. */
  before: string | undefined
  /**
   * The `line` number of the last line handed out; `undefined` when it had
   * none (plain text), which leaves nothing to tell two equal lines apart.
   */
  lastNumber: number | undefined
  /** How many lines the previous window brought. Sizes the next one. */
  lastBatch: number
}

export function newJobLogCursor(): JobLogCursor {
  return { delivered: 0, first: undefined, last: undefined, repeats: 0, before: undefined, lastNumber: undefined, lastBatch: 0 }
}

/**
 * Read a job's log: the last `tail` lines, or all of it when `tail` is
 * `undefined`. A server that does not know `tail` answers with the whole log,
 * which is read the same way.
 */
export type ReadJobLog = (tail: number | undefined) => Promise<string>

/** The `line` number a structured log line carries, if it is one. */
function lineNumber(line: string | undefined): number | undefined {
  if (line === undefined) return undefined
  try {
    const parsed = JSON.parse(line) as { line?: unknown } | null
    return typeof parsed?.line === 'number' ? parsed.line : undefined
  } catch {
    return undefined
  }
}

/** From this size on, a short answer without line numbers is taken for a cut one. */
const UNNUMBERED_CUT_BYTES = 1024 * 1024

/**
 * Whether `text`, the answer to a request for the last `tail` lines of a log,
 * holds fewer lines than the log has to give. The server reads a bounded
 * number of bytes for a tail, whatever the count: an answer that is shorter
 * than asked and does not begin at the log's first line was cut by that
 * bound, and the lines asked for are only in the whole log. Without line
 * numbers only the size of the answer can say so.
 */
export function logTailWasCut(text: string, tail: number): boolean {
  const lines = splitLogLines(text)
  if (lines.length === 0 || lines.length >= tail) return false
  const first = lineNumber(lines[0])
  return first === undefined ? text.length >= UNNUMBERED_CUT_BYTES : first > 1
}

/**
 * The index in `lines` of the first line not handed out yet, or `undefined`
 * when `lines` do not show where that is.
 *
 * What was handed out ends with `repeats` copies of `last` after the line
 * `before`. The place is after the same in `lines`, searched from the end: a
 * run of `last` that follows `before`, of which the first `repeats` copies
 * were handed out and the rest are new. A run that begins `lines` says
 * nothing unless `lines` begin where the log does (`fromStart`): how many
 * copies came before it is not known, and a wider read is needed.
 */
function indexAfterLast(lines: string[], cursor: JobLogCursor, fromStart: boolean): number | undefined {
  for (let end = lines.length - 1; end >= 0; end--) {
    if (lines[end] !== cursor.last) continue
    let start = end
    while (start > 0 && lines[start - 1] === cursor.last) start--
    const copies = end - start + 1
    if (start === 0) {
      return fromStart && cursor.before === undefined && copies >= cursor.repeats ? cursor.repeats : undefined
    }
    if (lines[start - 1] === cursor.before && copies >= cursor.repeats) return start + cursor.repeats
    // Another run of the same line: the one handed out is further back.
    end = start
  }
  return undefined
}

/**
 * The index in a read of the whole log of the first line not handed out yet.
 * The log is only appended to, so that is the number of lines handed out, as
 * long as the log still ends there the way it did. When it does not, in
 * this order:
 *
 * - the log holds the last lines handed out elsewhere: after them;
 * - it does not, and begins with another line than it did: another log was
 *   put in its place, which is read from its first line (the cursor starts
 *   over);
 * - it is the same log without those lines (cut short): by position, which
 *   hands out nothing until the log grows past what was read.
 */
function indexInWholeLog(lines: string[], cursor: JobLogCursor): number {
  if (cursor.delivered === 0 || lines.length === 0) return 0
  const at = cursor.delivered
  const endsThere =
    lines.length >= at &&
    lines[at - 1] === cursor.last &&
    (cursor.repeats >= at ? cursor.before === undefined : lines[at - cursor.repeats - 1] === cursor.before)
  if (endsThere) return at
  // Plain text has nothing but the position to tell two equal lines apart.
  const found = cursor.lastNumber === undefined ? undefined : indexAfterLast(lines, cursor, true)
  if (found !== undefined) return found
  if (lines[0] !== cursor.first) {
    Object.assign(cursor, newJobLogCursor())
    return 0
  }
  return Math.min(at, lines.length)
}

/**
 * Move the cursor past `lines`. A read of the whole log says nothing about
 * how fast the log grows, so it does not size the next window.
 */
function handOut(cursor: JobLogCursor, lines: string[], fromWindow: boolean): string[] {
  cursor.lastBatch = fromWindow ? lines.length : 0
  if (lines.length === 0) return lines
  if (cursor.delivered === 0) cursor.first = lines[0]
  for (const line of lines) {
    if (line === cursor.last) {
      cursor.repeats++
    } else {
      cursor.before = cursor.last
      cursor.last = line
      cursor.repeats = 1
    }
  }
  cursor.delivered += lines.length
  cursor.lastNumber = lineNumber(lines[lines.length - 1])
  return lines
}

/**
 * The lines appended to a job's log since the cursor's previous read, each
 * exactly once and in order. The cursor moves only when the read succeeds: a
 * failed read (it throws) is simply tried again. With `whole`, no window is
 * asked for: the whole log is read and the place found in it.
 */
export async function readNewJobLogLines(
  read: ReadJobLog,
  cursor: JobLogCursor,
  options: { whole?: boolean } = {},
): Promise<string[]> {
  // A window at the end of the log, once something was handed out. Not for a
  // plain-text log, whose repeated lines only their position tells apart,
  // and not with `whole`: the caller's windows fail where a read of the
  // whole log may not.
  if (cursor.delivered > 0 && cursor.lastNumber !== undefined && !options.whole) {
    // Room for the lines the place is found by, and for twice the new lines
    // of the read before.
    const place = cursor.repeats + WINDOW_MARGIN
    let tail = Math.min(MAX_LOG_TAIL, 2 * cursor.lastBatch + place)
    for (let attempt = 0; attempt < MAX_WINDOWS; attempt++) {
      const lines = splitLogLines(await read(tail))
      // Fewer lines than asked for: the log has no more (or the server
      // stopped at its byte bound, and then the place is not in them).
      const start = indexAfterLast(lines, cursor, lines.length < tail)
      if (start !== undefined) return handOut(cursor, lines.slice(start), true)
      if (lines.length < tail || tail >= MAX_LOG_TAIL) break
      // The window's last line says how far the log went: ask for that much,
      // and some more for the lines written in the meantime.
      const latest = lineNumber(lines[lines.length - 1])
      const missed = latest === undefined ? 0 : latest - cursor.lastNumber
      tail = Math.min(MAX_LOG_TAIL, Math.max(tail * 4, missed + Math.ceil(missed / 4) + place))
    }
  }

  const lines = splitLogLines(await read(undefined))
  return handOut(cursor, lines.slice(indexInWholeLog(lines, cursor)), false)
}
