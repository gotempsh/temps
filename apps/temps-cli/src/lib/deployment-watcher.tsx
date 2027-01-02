// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState, useEffect, useCallback } from 'react'
import { render, Box, Text, Newline, useStdout } from 'ink'
import Spinner from 'ink-spinner'
import { config, credentials } from '../config/store.js'
import { normalizeApiUrl, getWebUrl } from './api-client.js'
import { isRefusedStatus } from './refused-status.js'
import { EXIT_FAILURE, EXIT_OUTCOME_UNKNOWN, markFailed } from '../utils/exit-status.js'
import {
  primaryEnvironmentUrl,
  primaryExtentNote,
  reachabilityWarningLines,
  type ReachExtent,
  type ReachabilityWarning,
} from './reachability-warning.js'
import {
  controlPlaneReachWarningLines,
  type ControlPlaneReach,
} from './control-plane-reach.js'
import {
  DEPLOYMENT_FAILURE_STATUSES as FAILURE_STATUSES,
  DEPLOYMENT_TERMINAL_STATUSES as TERMINAL_STATUSES,
  jobHasStarted,
  jobIsFinal,
  splitLogLines,
  toMs,
} from './deployment-logs.js'

interface DeploymentEnvironment {
  id: number
  name: string
  slug: string
  domains: string[]
  /** The environment's primary address (ADR 068 D4), as a URL. */
  primary_url?: string | null
  /** Who can open the primary address, as far as the server checked. */
  primary_extent?: ReachExtent | null
  /** Why nobody can reach the environment yet, when the server knows. */
  no_address_reason?: string | null
  /** Public Docker Compose service URLs, one per public port. */
  service_urls?: { service: string; port: number; url: string }[]
}

interface DeploymentResponse {
  id: number
  slug?: string
  status: string
  url?: string
  cancelled_reason?: string
  environment?: DeploymentEnvironment
  /** Set when the deploy finished and nobody can reach it (ADR 068 D5). */
  reachability_warning?: ReachabilityWarning | null
}

interface DeploymentJobResponse {
  id: number
  job_id: string
  name: string
  status: string
  error_message?: string | null
  log_id: string
  /** ISO 8601 (older servers sent epoch seconds or milliseconds). */
  started_at?: string | number | null
  finished_at?: string | number | null
}

interface LogEntry {
  level: string
  message: string
  timestamp: string
  line: number
}

interface WatchDeploymentOptions {
  projectId: number
  deploymentId: number
  timeoutSecs: number
  projectName?: string
  /**
   * The deployment runs a plugin. A plugin is reached through Temps, at the
   * instance's own address, so the service's address and the advice on
   * making it reachable are left out: nobody opens it there.
   */
  plugin?: boolean
  /**
   * The deployment publishes files and starts no container, so there is
   * nothing inside one that could fail to reach Temps: that warning is
   * left out.
   */
  staticFiles?: boolean
}

interface WatcherInternalProps extends WatchDeploymentOptions {
  apiUrl: string
  apiKey: string
  onComplete: (result: WatchDeploymentResult) => void
}

interface WatchDeploymentResult {
  success: boolean
  deployment?: DeploymentResponse
  error?: string
  /**
   * The deployment was started and the server refused to say how it is
   * going, or never did before the timeout: it may still succeed or fail.
   * `error` says why.
   */
  statusUnknown?: boolean
}

/**
 * Set the exit code a watched deployment ends the command with: a failed one
 * and one whose outcome is unknown differ, see `utils/exit-status.ts`.
 */
export function markDeploymentResult(result: Pick<WatchDeploymentResult, 'success' | 'statusUnknown'>): void {
  if (!result.success) markFailed(result.statusUnknown ? EXIT_OUTCOME_UNKNOWN : EXIT_FAILURE)
}

export interface JobState {
  job: DeploymentJobResponse
  /** The last lines of the job's log, one entry per line shown. */
  logs: LogEntry[]
  /** The log was read after it could no longer grow: it is not read again. */
  logsRead?: boolean
  /** How many entries the next read of the log asks for. */
  logTail?: number
}

const FAILED_JOB_STATUSES = ['failure', 'cancelled']
const REQUEST_TIMEOUT_MS = 30_000
/** The most log lines shown under a job, and the most entries ever asked for. */
const WATCH_LOG_LINES = 10

/** The answer's own explanation: a Problem's `detail`, or the start of the body. */
function apiError(status: number, body: string): string {
  let reason = body
  try {
    const problem = JSON.parse(body) as { detail?: unknown } | null
    if (typeof problem?.detail === 'string') reason = problem.detail
  } catch { /* not JSON: the body is the explanation */ }
  return `API Error ${status}: ${reason.substring(0, 400)}`
}

/** What to do about a deployment that was started and cannot be followed. */
function statusUnknownLines(status: number): string[] {
  const lines = ['It may still succeed or fail. Check it before you deploy again.']
  if (status === 403) {
    lines.push(
      'To follow it from here, the API key needs the deployments:read permission.',
      'An older Temps server also refuses this to a key limited to one environment:',
      'update the server, use a key for the whole project, or pass --no-wait.',
    )
  }
  return lines
}

/** `1m 5s` from start to end (or to now); empty when either is unreadable. */
export function formatDuration(
  startTimestamp: string | number,
  endTimestamp?: string | number | null,
  now: number = Date.now()
): string {
  const startMs = toMs(startTimestamp)
  const endMs = endTimestamp == null ? now : toMs(endTimestamp)
  if (startMs === undefined || endMs === undefined) return ''
  const duration = endMs - startMs

  if (duration < 0 || duration > 86400000) {
    return ''
  }

  const seconds = Math.floor(duration / 1000)
  if (seconds < 60) return `${seconds}s`
  const minutes = Math.floor(seconds / 60)
  const remainingSeconds = seconds % 60
  return `${minutes}m ${remainingSeconds}s`
}

// Status icon component
function StatusIcon({ status }: { status: string }) {
  switch (status) {
    case 'running':
      return <Text color="yellow"><Spinner type="dots" /></Text>
    case 'success':
    case 'completed':
    case 'deployed':
      return <Text color="green">✓</Text>
    case 'failed':
    case 'failure':
    case 'error':
      return <Text color="red">✗</Text>
    case 'cancelled':
    case 'stopped':
      return <Text color="gray">⊘</Text>
    default:
      return <Text color="gray">○</Text>
  }
}

// Status color helper
function getStatusColor(status: string): string {
  switch (status) {
    case 'running':
      return 'yellow'
    case 'success':
    case 'completed':
    case 'deployed':
      return 'green'
    case 'failed':
    case 'failure':
    case 'error':
      return 'red'
    default:
      return 'gray'
  }
}

// Log entry component
function LogEntryRow({ entry }: { entry: LogEntry }) {
  let color = 'gray'
  let icon = ' '

  switch (entry.level.toLowerCase()) {
    case 'success':
      color = 'green'
      icon = '✓'
      break
    case 'error':
      color = 'red'
      icon = '✗'
      break
    case 'warning':
      color = 'yellow'
      icon = '!'
      break
  }

  // Clean up the message — strip leading emoji
  const message = entry.message.replace(/^[\u{1F300}-\u{1F9FF}\u{2600}-\u{26FF}\u{2700}-\u{27BF}]\s*/u, '')

  return (
    <Box marginLeft={4}>
      <Text color={color} wrap="truncate-end">{icon} {message}</Text>
    </Box>
  )
}

/**
 * The last `max` lines of a job's log, one entry per line shown. A log entry
 * can hold many lines (a build step's output arrives in chunks of dozens):
 * showing whole entries would push the jobs off the screen.
 */
export function lastLogLines(logs: LogEntry[], max: number): LogEntry[] {
  const lines: LogEntry[] = []
  for (let index = logs.length - 1; index >= 0 && lines.length < max; index--) {
    const entry = logs[index]!
    const parts = entry.message.split('\n').filter((part) => part.trim() !== '')
    for (let part = parts.length - 1; part >= 0 && lines.length < max; part--) {
      lines.unshift({ ...entry, message: parts[part]! })
    }
  }
  return lines
}

/**
 * How the live view is drawn. Drawing a frame costs in proportion to the
 * characters on the screen, and it is drawn again whenever anything in it
 * changes. Nothing changes more often than the spinners, every 80 ms, but
 * each one ticks on its own clock: without a limit two spinners draw the
 * whole view twice for every step either of them takes.
 */
export const WATCH_RENDER_OPTIONS = { maxFps: 12 } as const

/**
 * Whether the lines of a running job's log have anybody to be shown to. They
 * are part of the live view only: the last frame, which stays, has none.
 * Without a terminal there is no live view (a pipe or a file gets the frames
 * one after the other, and a CI run only the last one), so the logs are not
 * read for it, and what is written there is what it always was.
 */
export function showsLiveLogs(stdout: { isTTY?: boolean } | undefined): boolean {
  return stdout?.isTTY === true
}

/** The rows of the live view that are not a job or its log: header, status, spacing. */
const WATCH_FRAME_ROWS = 8
/** The size assumed for a terminal that does not say its own. */
const DEFAULT_TERMINAL_ROWS = 24
const DEFAULT_TERMINAL_COLUMNS = 80

/**
 * The rows a line of text takes when it is drawn `width` columns wide. Ink
 * breaks a line between words, and a word longer than a row wherever the row
 * ends, so a row can end before it is full: dividing the length by the width
 * counts too few. This follows the same steps (`wrap-ansi` with `hard` on and
 * `trim` off), by characters.
 */
export function wrappedRows(line: string, width: number): number {
  let rows = 1
  let used = 0
  line.split(' ').forEach((word, index) => {
    if (index > 0) {
      // The space before the word stays on the row, or opens the next one.
      if (used >= width) {
        rows++
        used = 0
      }
      used++
    }
    const length = word.length
    if (length > width) {
      // Broken over several rows, from this row when that takes no more of
      // them than starting on a row of its own.
      if (Math.floor((length - 1) / width) < 1 + Math.floor((length - (width - used) - 1) / width)) {
        rows++
        used = 0
      }
      rows += Math.floor((used + length - 1) / width)
      used = ((used + length - 1) % width) + 1
      return
    }
    if (used + length > width && used > 0 && length > 0) {
      rows++
      used = 0
    }
    used += length
  })
  return rows
}

/**
 * The rows the reason of a failed job takes. It is shown whole, whatever its
 * length: every line of it, and every row a line too long for the terminal
 * runs over.
 */
function errorRows(job: DeploymentJobResponse, columns: number): number {
  if (!FAILED_JOB_STATUSES.includes(job.status) || !job.error_message) return 0
  // Indented by four columns.
  const width = Math.max(1, columns - 4)
  return `Error: ${job.error_message}`
    .replaceAll('\r\n', '\n')
    .split('\n')
    .reduce((rows, line) => rows + wrappedRows(line, width), 0)
}

/**
 * How many log lines each job shows in the live view, by `job_id`. A view
 * taller than the terminal scrolls on every redraw, so the lines share what
 * the terminal leaves once every job has its own row: the running jobs come
 * first (up to {@link WATCH_LOG_LINES} each), then the others from the latest
 * back (up to five each), and a job for which nothing is left shows none.
 * The reason of a failed job comes before any log line: it is never cut.
 */
export function logRowsByJob(
  jobs: JobState[],
  terminalRows: number | undefined,
  terminalColumns?: number,
): Map<string, number> {
  const height = terminalRows && terminalRows > 0 ? terminalRows : DEFAULT_TERMINAL_ROWS
  const columns = terminalColumns && terminalColumns > 0 ? terminalColumns : DEFAULT_TERMINAL_COLUMNS
  const errors = jobs.reduce((rows, { job }) => rows + errorRows(job, columns), 0)
  let left = Math.max(0, height - WATCH_FRAME_ROWS - jobs.length - errors)
  const rows = new Map<string, number>()
  const give = (state: JobState, most: number) => {
    const given = Math.min(left, lastLogLines(state.logs, most).length)
    rows.set(state.job.job_id, given)
    left -= given
  }
  for (const state of jobs) {
    if (state.job.status === 'running') give(state, WATCH_LOG_LINES)
  }
  for (let index = jobs.length - 1; index >= 0; index--) {
    if (jobs[index]!.job.status !== 'running') give(jobs[index]!, 5)
  }
  return rows
}

// Job row component
function JobRow({ jobState, isFinished, logRows }: { jobState: JobState; isFinished?: boolean; logRows: number }) {
  const { job, logs } = jobState
  const duration = job.started_at
    ? formatDuration(job.started_at, job.finished_at ?? undefined)
    : ''

  const statusColor = getStatusColor(job.status)
  const recentLogs = lastLogLines(logs, logRows)

  return (
    <Box flexDirection="column" marginLeft={2}>
      <Box>
        <StatusIcon status={job.status} />
        <Text color={statusColor}> {job.name}</Text>
        {duration && <Text color="gray"> ({duration})</Text>}
      </Box>

      {/* Error message */}
      {FAILED_JOB_STATUSES.includes(job.status) && job.error_message && (
        <Box marginLeft={2}>
          <Text color="red">Error: {job.error_message}</Text>
        </Box>
      )}

      {/* Logs — show during progress, compact on finish */}
      {recentLogs.length > 0 && !isFinished && (
        <Box flexDirection="column" marginLeft={2}>
          {recentLogs.map((log, i) => (
            <LogEntryRow key={`${job.job_id}-log-${i}`} entry={log} />
          ))}
        </Box>
      )}
    </Box>
  )
}

/**
 * Whether deployed containers reach Temps, asked once when a deploy
 * succeeds. `null` when the server does not say (an older server, a key
 * without the permission, a network error): the deploy result never
 * depends on it.
 */
export async function fetchControlPlaneReach(
  apiUrl: string,
  apiKey: string,
  fetcher: typeof fetch = fetch,
): Promise<ControlPlaneReach | null> {
  try {
    const response = await fetcher(`${apiUrl}/system/control-plane-reach`, {
      headers: { Authorization: `Bearer ${apiKey}` },
      signal: AbortSignal.timeout(5000),
    })
    if (!response.ok) return null
    return (await response.json()) as ControlPlaneReach
  } catch {
    return null
  }
}

/** One read of the deployment (`''`) or of something below it (`'/jobs'`). */
type ReadDeployment = (path?: string) => Promise<Response>

/**
 * The entries at the end of a job's log, or `null` when the answer holds
 * more of them than the `asked` ones: the server is too old to know `tail`
 * and sent the whole log.
 */
function parseLogTail(text: string, asked: number): LogEntry[] | null {
  const lines = splitLogLines(text)
  if (lines.length > asked) return null
  const entries: LogEntry[] = []
  for (const line of lines) {
    try {
      const entry = JSON.parse(line) as Partial<LogEntry> | null
      if (typeof entry?.message !== 'string') continue
      entries.push({ ...entry, message: entry.message, level: typeof entry.level === 'string' ? entry.level : 'info' } as LogEntry)
    } catch { /* skip malformed log lines */ }
  }
  return entries
}

/**
 * The lines to show once `entries`, the last `asked` of a log, were read, and
 * how many entries to ask for the next time.
 *
 * An entry can hold one line or a hundred, and only {@link WATCH_LOG_LINES}
 * lines are shown: the read asks for as many entries as it took to fill them
 * the last time, and one more, instead of always asking for the most. The
 * lines `shown` before that are older than the entries read stay above them,
 * so reading fewer entries does not make the lines shown come and go. They
 * are dropped when the log grew by more than was read, and the next read
 * asks for more.
 */
export function mergeLogTail(shown: LogEntry[], entries: LogEntry[], asked: number): { lines: LogEntry[]; ask: number } {
  if (entries.length === 0) return { lines: shown, ask: asked }
  const fresh = lastLogLines(entries, WATCH_LOG_LINES)
  const first = entries[0]!.line
  // Without line numbers nothing says which lines are older: start over.
  const numbered = entries.every((entry) => typeof entry.line === 'number')
  // Entries were written between the lines shown and the ones read: the
  // lines shown are no longer the ones just above, and keeping them would
  // hide that something is missing between the two.
  const last = shown[shown.length - 1]?.line
  const gap = typeof last === 'number' && first > last + 1
  const older = numbered && !gap ? shown.filter((line) => typeof line.line === 'number' && line.line < first) : []
  const lines = [...older, ...fresh].slice(-WATCH_LOG_LINES)
  if (!numbered) return { lines, ask: WATCH_LOG_LINES }
  const filled = fresh.length >= WATCH_LOG_LINES
  const ask = filled ? new Set(fresh.map((line) => line.line)).size + 1 : Math.max(asked, entries.length) * 2
  return { lines, ask: Math.min(WATCH_LOG_LINES, ask) }
}

/**
 * The deployment's jobs as the server has them now. With `logs.wanted`, each
 * job that has begun also gets the end of its log: only the entries that
 * hold the lines shown, asked for by the job's `job_id`, while the job runs
 * and once more after it ended. A job that ended without a log is not asked again, and a
 * server that sends whole logs instead of their end is not asked for any
 * more of them (`logs.wanted` is turned off).
 */
export async function readJobStates(
  read: ReadDeployment,
  current: Map<string, JobState>,
  logs: { wanted: boolean },
): Promise<Map<string, JobState>> {
  const jobsRes = await read('/jobs')

  if (!jobsRes.ok) return current

  const jobsData = (await jobsRes.json()) as { jobs: DeploymentJobResponse[] }
  const jobs = jobsData.jobs || []
  jobs.sort((a, b) => a.id - b.id)

  const next = new Map(current)

  for (const job of jobs) {
    let state: JobState = { ...(next.get(job.job_id) ?? { logs: [] }), job }

    if (logs.wanted && !state.logsRead && jobHasStarted(job.status)) {
      // Decided before the read: a job that had ended when the read began
      // was read to the end of its log.
      const ended = jobIsFinal(job.status)
      // The read after a job ended is its last: it asks for all the lines
      // shown, not for as few entries as the previous read needed.
      const asked = ended ? WATCH_LOG_LINES : (state.logTail ?? WATCH_LOG_LINES)
      try {
        const logsRes = await read(`/jobs/${encodeURIComponent(job.job_id)}/logs?tail=${asked}`)

        if (logsRes.ok) {
          const tail = parseLogTail(await logsRes.text(), asked)
          if (tail === null) {
            logs.wanted = false
            state = { ...state, logs: [] }
          } else {
            const { lines, ask } = mergeLogTail(state.logs, tail, asked)
            state = { ...state, logs: lines, logsRead: ended, logTail: ask }
          }
        } else if (isRefusedStatus(logsRes.status)) {
          // No log, or no right to read it: asking again changes nothing.
          state = { ...state, logsRead: true }
        }
      } catch { /* the next poll reads it again */ }
    }

    next.set(job.job_id, state)
  }

  return next
}

// Main deployment watcher component
export function DeploymentWatcher({
  projectId,
  deploymentId,
  timeoutSecs,
  projectName,
  plugin = false,
  staticFiles = false,
  apiUrl,
  apiKey,
  onComplete,
}: WatcherInternalProps) {
  const [deployment, setDeployment] = useState<DeploymentResponse | null>(null)
  const [jobStates, setJobStates] = useState<Map<string, JobState>>(new Map())
  const [startTime] = useState(Date.now())
  const [elapsed, setElapsed] = useState('0s')
  const [error, setError] = useState<string | null>(null)
  const [result, setResult] = useState<WatchDeploymentResult | null>(null)
  const [refusedStatus, setRefusedStatus] = useState(0)
  const [controlPlaneReach, setControlPlaneReach] = useState<ControlPlaneReach | null>(null)
  const { stdout } = useStdout()

  // Update elapsed time
  useEffect(() => {
    if (result) return // Stop updating once finished
    const timer = setInterval(() => {
      const seconds = Math.floor((Date.now() - startTime) / 1000)
      if (seconds < 60) {
        setElapsed(`${seconds}s`)
      } else {
        const minutes = Math.floor(seconds / 60)
        const remainingSeconds = seconds % 60
        setElapsed(`${minutes}m ${remainingSeconds}s`)
      }
    }, 1000)

    return () => clearInterval(timer)
  }, [startTime, result])

  // Signal completion after result is rendered
  useEffect(() => {
    if (!result) return
    const timer = setTimeout(() => onComplete(result), 200)
    return () => clearTimeout(timer)
  }, [result, onComplete])

  // One read of the deployment. A connection that stops answering ends with
  // the time left to wait, or sooner, so that the next poll can ask again.
  const read = useCallback((path = '') => {
    const left = startTime + timeoutSecs * 1000 - Date.now()
    return fetch(`${apiUrl}/projects/${projectId}/deployments/${deploymentId}${path}`, {
      headers: { Authorization: `Bearer ${apiKey}` },
      signal: AbortSignal.timeout(Math.max(1, Math.min(REQUEST_TIMEOUT_MS, left))),
    })
  }, [apiUrl, apiKey, projectId, deploymentId, startTime, timeoutSecs])

  // Main polling effect
  useEffect(() => {
    let cancelled = false
    const timeoutMs = timeoutSecs * 1000
    let latestJobStates = jobStates
    // Whether any poll said how the deployment is going, and why the last one
    // that did not.
    let answered = false
    let unread = ''
    // Turned off for good by a server that cannot send the end of a log.
    const logs = { wanted: showsLiveLogs(stdout) }

    async function poll() {
      while (!cancelled && Date.now() - startTime < timeoutMs) {
        try {
          // 1. Fetch deployment status
          const deploymentRes = await read()

          let dep: DeploymentResponse | null = null

          if (deploymentRes.ok) {
            dep = (await deploymentRes.json()) as DeploymentResponse
            answered = true
            setDeployment(dep)
            setError(null)
          } else {
            // A refusal is one even when its explanation never arrives.
            const errorText = await deploymentRes.text().catch(() => '')
            const message = apiError(deploymentRes.status, errorText)
            unread = `: ${message}`
            setError(message)
            if (isRefusedStatus(deploymentRes.status)) {
              setResult({ success: false, statusUnknown: true, error: message })
              setRefusedStatus(deploymentRes.status)
              return
            }
          }

          const terminal = dep !== null && TERMINAL_STATUSES.includes(dep.status)
          // Asked while the final job states are read, not after: whether
          // the app can reach Temps at the address it was given. An older
          // server has no answer, which prints nothing.
          const reach = terminal && dep && !FAILURE_STATUSES.includes(dep.status) && !staticFiles
            ? fetchControlPlaneReach(apiUrl, apiKey)
            : null

          // 2. Always fetch jobs (so final states are captured)
          // Optional job details must not hide a terminal deployment status.
          // Their logs are shown only while the deployment is going.
          try {
            latestJobStates = await readJobStates(read, latestJobStates, terminal ? { wanted: false } : logs)
          } catch (err) {
            setError(`Unable to fetch deployment jobs: ${err instanceof Error ? err.message : String(err)}`)
          }
          if (!cancelled) {
            setJobStates(latestJobStates)
          }

          // 3. Check terminal state AFTER jobs are updated
          if (dep && TERMINAL_STATUSES.includes(dep.status)) {
            if (FAILURE_STATUSES.includes(dep.status)) {
              setResult({
                success: false,
                deployment: dep,
                error: dep.cancelled_reason || (dep.status === 'stopped' ? 'Deployment was stopped before it finished (superseded by another deployment or a rollback)' : undefined) || Array.from(latestJobStates.values()).find(({ job }) => FAILED_JOB_STATUSES.includes(job.status) && job.error_message)?.job.error_message || 'Deployment failed',
              })
              return
            }

            // Success — deployment is in a terminal success state.
            if (reach) setControlPlaneReach(await reach)
            setResult({ success: true, deployment: dep })
            return
          }

          await new Promise((r) => setTimeout(r, 1500))
        } catch (err) {
          const reason = err instanceof Error ? err.message : String(err)
          unread = `: ${reason}`
          setError(`Exception: ${reason}`)
          await new Promise((r) => setTimeout(r, 2000))
        }
      }

      // Timeout
      if (!cancelled) {
        setResult(
          answered
            ? { success: false, error: 'Timeout waiting for deployment to complete' }
            : { success: false, statusUnknown: true, error: `The server did not say how it is going before the timeout${unread}` }
        )
      }
    }

    poll()
    return () => { cancelled = true }
  }, []) // eslint-disable-line react-hooks/exhaustive-deps

  const sortedJobs = Array.from(jobStates.values()).sort((a, b) => a.job.id - b.job.id)
  const logRows = logRowsByJob(sortedJobs, stdout?.rows, stdout?.columns)
  const statusColor = deployment ? getStatusColor(deployment.status) : 'gray'
  const isFinished = !!result
  const webUrl = getWebUrl()

  return (
    <Box flexDirection="column" paddingTop={1}>
      {/* Header */}
      <Box>
        <Text bold>{'  '}🚀 Deployment #{deploymentId}</Text>
      </Box>

      <Newline />

      {/* Deployment status */}
      <Box marginLeft={1}>
        {deployment ? (
          <>
            <StatusIcon status={deployment.status} />
            <Text bold> Deployment </Text>
            <Text color={statusColor}>{deployment.status}</Text>
            <Text color="gray"> ({elapsed})</Text>
          </>
        ) : (
          <>
            {isFinished ? null : <Text color="yellow"><Spinner type="dots" /></Text>}
            {isFinished ? null : <Text> Connecting...</Text>}
          </>
        )}
      </Box>

      {/* Error display */}
      {error && !result && (
        <Box marginLeft={1} marginTop={1}>
          <Text color="red">Error: {error}</Text>
        </Box>
      )}

      <Newline />

      {/* Jobs */}
      {sortedJobs.map((jobState) => (
        <JobRow
          key={jobState.job.job_id}
          jobState={jobState}
          isFinished={isFinished}
          logRows={logRows.get(jobState.job.job_id) ?? 0}
        />
      ))}

      {sortedJobs.length === 0 && deployment && !result && (
        <Box marginLeft={2}>
          <Text color="gray">Waiting for jobs...</Text>
        </Box>
      )}

      {/* Result summary */}
      {result && (
        <>
          <Newline />
          {result.success ? (
            <Box flexDirection="column">
              <Box marginLeft={1}>
                <Text color="green" bold>✓ Deployment completed successfully!</Text>
              </Box>
              {!plugin && deployment?.url && (
                <Box marginLeft={3}>
                  <Text>URL: </Text>
                  <Text color="cyan" bold>{deployment.url}</Text>
                </Box>
              )}
              {!plugin &&
                deployment?.environment &&
                primaryEnvironmentUrl(deployment.environment) && (
                  <Box marginLeft={3}>
                    <Text>Domain: </Text>
                    <Text color="cyan" bold>
                      {primaryEnvironmentUrl(deployment.environment)}
                    </Text>
                  </Box>
                )}
              {!plugin &&
                deployment?.environment &&
                primaryExtentNote(deployment.environment, webUrl) && (
                  <Box marginLeft={3}>
                    <Text color="gray">
                      {primaryExtentNote(deployment.environment, webUrl)}
                    </Text>
                  </Box>
                )}
              {!plugin && deployment?.reachability_warning && (
                // The deploy succeeded; this says who cannot reach it yet.
                <Box marginLeft={1} marginTop={1} flexDirection="column">
                  {reachabilityWarningLines(deployment.reachability_warning).map(
                    (line, index) => (
                      <Text key={index} color="yellow">
                        {line}
                      </Text>
                    ),
                  )}
                </Box>
              )}
              {controlPlaneReachWarningLines(controlPlaneReach, webUrl).length > 0 && (
                // The deploy succeeded; the app's calls to Temps, its
                // telemetry and its error reports will not arrive.
                <Box marginLeft={1} marginTop={1} flexDirection="column">
                  {controlPlaneReachWarningLines(controlPlaneReach, webUrl).map(
                    (line, index) => (
                      <Text key={index} color="yellow">
                        {line}
                      </Text>
                    ),
                  )}
                </Box>
              )}
              {!plugin && deployment?.environment?.service_urls?.map((route) => (
                <Box key={route.url} marginLeft={3}>
                  <Text>
                    {`Service ${route.service}:${route.port}: `}
                    <Text color="cyan" bold>{route.url}</Text>
                  </Text>
                </Box>
              ))}
            </Box>
          ) : result.statusUnknown ? (
            <Box flexDirection="column">
              <Box marginLeft={1}>
                <Text color="yellow" bold>! Deployment #{deploymentId} was started, but its status could not be read</Text>
              </Box>
              <Box marginLeft={3} flexDirection="column">
                <Text color="yellow">{result.error}</Text>
                {statusUnknownLines(refusedStatus).map((line) => <Text key={line}>{line}</Text>)}
              </Box>
            </Box>
          ) : (
            <Box flexDirection="column">
              <Box marginLeft={1}>
                <Text color="red" bold>✗ Deployment failed</Text>
              </Box>
              {result.error && (
                <Box marginLeft={3}>
                  <Text color="red">{result.error}</Text>
                </Box>
              )}
            </Box>
          )}
          {projectName && (
            <Box marginLeft={3}>
              <Text color="gray">Dashboard: {webUrl}/projects/{projectName}/deployments</Text>
            </Box>
          )}
          <Newline />
        </>
      )}
    </Box>
  )
}

/**
 * Watch a deployment with an Ink-based TUI
 */
export async function watchDeployment(
  options: WatchDeploymentOptions
): Promise<WatchDeploymentResult> {
  // Fetch credentials before rendering to avoid async issues in React
  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey() || ''

  if (!apiKey) {
    return { success: false, error: 'No API key found. Please run: temps login' }
  }

  return new Promise((resolve) => {
    const instance = render(
      <DeploymentWatcher
        {...options}
        apiUrl={apiUrl}
        apiKey={apiKey}
        onComplete={(res) => {
          // Give Ink time to render the final state, then unmount
          setTimeout(() => {
            instance.unmount()
            resolve(res)
          }, 300)
        }}
      />,
      WATCH_RENDER_OPTIONS,
    )
  })
}
