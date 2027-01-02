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

/** Lines of context kept to find the place again in the next window. */
const ANCHOR_LINES = 3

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

/** Where one job's log was read up to. */
export interface JobLogCursor {
  /** Lines handed out so far. */
  delivered: number
  /** The last lines handed out, oldest first (at most {@link ANCHOR_LINES}). */
  anchor: string[]
  /**
   * The `line` number of the last line handed out; `undefined` when it had
   * none (plain text), which leaves nothing to tell two equal lines apart.
   */
  lastNumber: number | undefined
  /** How many lines the previous window brought. Sizes the next one. */
  lastBatch: number
}

export function newJobLogCursor(): JobLogCursor {
  return { delivered: 0, anchor: [], lastNumber: undefined, lastBatch: 0 }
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
 * The index of the first line after the cursor's anchor, searching from the
 * end; `undefined` when the window does not hold the last line handed out.
 */
function indexAfterAnchor(lines: string[], anchor: string[]): number | undefined {
  const last = anchor[anchor.length - 1]
  for (let index = lines.length - 1; index >= 0; index--) {
    if (lines[index] !== last) continue
    let matches = true
    // The lines before it must match too, as far back as the window reaches.
    for (let back = 1; back < anchor.length && index - back >= 0; back++) {
      if (lines[index - back] !== anchor[anchor.length - 1 - back]) {
        matches = false
        break
      }
    }
    if (matches) return index + 1
  }
  return undefined
}

/**
 * Move the cursor past `lines`. A read of the whole log says nothing about
 * how fast the log grows, so it does not size the next window.
 */
function handOut(cursor: JobLogCursor, lines: string[], fromWindow: boolean): string[] {
  cursor.lastBatch = fromWindow ? lines.length : 0
  if (lines.length === 0) return lines
  cursor.delivered += lines.length
  cursor.anchor = [...cursor.anchor, ...lines].slice(-ANCHOR_LINES)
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
  // Nothing handed out yet, or a plain-text log, whose repeated lines only
  // their position tells apart: the whole log, past what was handed out.
  if (cursor.delivered === 0 || cursor.lastNumber === undefined) {
    const lines = splitLogLines(await read(undefined))
    return handOut(cursor, lines.slice(cursor.delivered), false)
  }

  let tail = Math.min(MAX_LOG_TAIL, 2 * cursor.lastBatch + ANCHOR_LINES + 1)
  // `whole`: the caller's windows fail where a read of the whole log may not.
  for (let attempt = 0; attempt < MAX_WINDOWS && !options.whole; attempt++) {
    const lines = splitLogLines(await read(tail))
    const start = indexAfterAnchor(lines, cursor.anchor)
    if (start !== undefined) return handOut(cursor, lines.slice(start), true)
    // A window shorter than asked for is all the server gives for a window.
    if (lines.length < tail || tail >= MAX_LOG_TAIL) break
    // The window's last line says how far the log went: ask for that much,
    // and some more for the lines written in the meantime.
    const latest = lineNumber(lines[lines.length - 1])
    const missed = latest === undefined ? 0 : latest - cursor.lastNumber
    tail = Math.min(MAX_LOG_TAIL, Math.max(tail * 4, missed + Math.ceil(missed / 4) + ANCHOR_LINES + 1))
  }

  const lines = splitLogLines(await read(undefined))
  // A log that no longer holds the anchor was rewritten: go by position.
  const start = indexAfterAnchor(lines, cursor.anchor) ?? Math.min(cursor.delivered, lines.length)
  return handOut(cursor, lines.slice(start), false)
}
