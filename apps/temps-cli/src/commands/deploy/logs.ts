// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  deploymentLogsAreOver,
  isTerminalDeploymentStatus,
  jobHasStarted,
  jobIsFinal,
  jobLogCanGrow,
  newJobLogCursor,
  readNewJobLogLines,
  serverTimeMs,
  splitLogLines,
  type JobLogCursor,
} from '../../lib/deployment-logs.js'
import { isRefusedStatus } from '../../lib/refused-status.js'
import { resolveProjectSlug } from '../../config/resolve-project.js'
import {
  getProjectBySlug,
  getProjectDeployments,
  getDeployment,
  getDeploymentJobs,
  getDeploymentJobLogs,
} from '../../api/sdk.gen.js'
import type { DeploymentJobResponse } from '../../api/types.gen.js'
import { startSpinner, succeedSpinner, failSpinner } from '../../ui/spinner.js'
import { newline, colors, icons, info, warning, failure } from '../../ui/output.js'

interface LogsOptions {
  project?: string
  environment: string
  follow?: boolean
  lines: string
  deployment?: string
}

interface LogEntry {
  timestamp?: string
  level?: string
  message: string
  line?: number
}

/**
 * Parse JSONL log content (string) into LogEntry[].
 * The API returns raw file content where each line is a JSON object.
 * Falls back to treating each line as a plain-text message if parsing fails.
 */
export function parseLogEntries(data: unknown): LogEntry[] {
  if (Array.isArray(data)) {
    return data as LogEntry[]
  }

  if (typeof data !== 'string') {
    return []
  }

  return splitLogLines(data).map(parseLogLine)
}

/** One line of a log, the `index`-th of those read together, as a LogEntry. */
function parseLogLine(line: string, index: number): LogEntry {
  try {
    const parsed = JSON.parse(line)
    return {
      timestamp: parsed.timestamp,
      level: parsed.level,
      message: parsed.message ?? line,
      line: parsed.line ?? (index + 1),
    } as LogEntry
  } catch {
    // Plain text line — treat as info-level message
    return { message: line, line: index + 1 } as LogEntry
  }
}

export async function logs(options: LogsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectSlug(options.project)

  if (!resolved) {
    failure('No project specified')
    info('Use: bunx @temps-sdk/cli deployments logs --project <slug>')
    info('Or link this directory: bunx @temps-sdk/cli link <slug>')
    return
  }

  const projectName = resolved.slug

  // Get project ID
  const { data: projectData, error: projectError } = await getProjectBySlug({
    client,
    path: { slug: projectName },
  })

  if (projectError || !projectData) {
    failure(`Project "${projectName}" not found`)
    return
  }

  // Get deployment ID
  let deploymentId = options.deployment ? parseInt(options.deployment, 10) : undefined

  if (!deploymentId) {
    startSpinner('Finding latest deployment...')

    try {
      const { data, error } = await getProjectDeployments({
        client,
        path: { id: projectData.id },
      })

      if (error || !data) {
        failSpinner('No deployments found')
        return
      }

      // Filter by environment if specified
      const deployments = data.deployments
        .filter(d => !options.environment || d.environment?.name === options.environment)

      if (deployments.length === 0) {
        failSpinner('No deployments found')
        return
      }

      deploymentId = deployments[0]!.id
      succeedSpinner(`Found deployment #${deploymentId}`)
    } catch (err) {
      failSpinner('Failed to find deployment')
      throw err
    }
  }

  newline()
  info(`${colors.muted('Showing logs for deployment')} #${deploymentId}`)
  newline()

  // Get jobs for this deployment
  const { data: jobs, error: jobsError } = await getDeploymentJobs({
    client,
    path: {
      project_id: projectData.id,
      deployment_id: deploymentId,
    },
  })

  const jobsArray = jobs?.jobs ?? []

  if (jobsError || jobsArray.length === 0) {
    warning('No jobs found for this deployment')
    return
  }

  const jobList = jobsArray

  if (options.follow) {
    await streamLogs(projectData.id, deploymentId)
  } else {
    await fetchLogs(projectData.id, deploymentId, jobList, parseInt(options.lines, 10))
  }
}

async function fetchLogs(
  projectId: number,
  deploymentId: number,
  jobs: DeploymentJobResponse[],
  limit: number
): Promise<void> {
  for (const job of jobs) {
    console.log(colors.bold(`\n=== ${job.name} ===\n`))

    // The whole log, cut here to its last lines. The server can cut it
    // itself (`tail`), but for a job that has ended it may answer from a
    // copy made when the job ended, without what was written to the log
    // after that (a container's start-up output).
    const { data, error } = await getDeploymentJobLogs({
      client,
      path: {
        project_id: projectId,
        deployment_id: deploymentId,
        job_id: job.job_id,
      },
    })

    if (error || !data) {
      console.log(colors.muted('No logs available for this job'))
      continue
    }

    const logs = parseLogEntries(data)
    const limitedLogs = logs.slice(-limit)

    for (const log of limitedLogs) {
      printLogLine(log)
    }
  }
}

/** One read of the API while following: what it said, or why it said nothing. */
interface FollowRead<T> {
  data?: T
  /** The HTTP status, when the server answered. */
  status?: number
  /** The server's clock when it answered. */
  serverNowMs: number
  /** Why there is no `data`. */
  reason?: string
}

/** What following a deployment's logs needs from the outside. */
export interface FollowDeps {
  deployment: () => Promise<FollowRead<{ status: string; finished_at?: string | null }>>
  jobs: () => Promise<FollowRead<DeploymentJobResponse[]>>
  /** A job's log: its last `tail` lines, or all of it. */
  jobLog: (jobId: string, tail: number | undefined) => Promise<FollowRead<string>>
  print: (job: DeploymentJobResponse, entry: LogEntry) => void
  /** Said once per failed poll, with the wait before the next one. */
  onRetry: (reason: string, waitMs: number) => void
  onRecovered: () => void
  /** Said once for a log that could not be read and is not tried any more. */
  onLeftOut: (job: DeploymentJobResponse, reason: string) => void
  /** Said at the end when what was printed is not all there was: the jobs whose log was left out. */
  onIncomplete: (jobNames: string[]) => void
  sleep: (ms: number) => Promise<void>
}

const FOLLOW_INTERVAL_MS = 1000
const FOLLOW_MAX_BACKOFF_MS = 10_000
const FOLLOW_REQUEST_TIMEOUT_MS = 30_000
/** A whole log over a slow link takes longer than a status read. */
const FOLLOW_LOG_TIMEOUT_MS = 120_000
/** Failed reads in a row of one job's log before it is left out. */
const JOB_LOG_ATTEMPTS = 5
/** Windows at a log's end the server answered with an error before the log is read whole. */
const WINDOW_FAILURES_BEFORE_WHOLE = 2
/** The most polls between two reads of the log of a job that ended and says nothing. */
const ENDED_JOB_MAX_POLLS = 8

/** The wait before the next poll after `failures` failed ones in a row. */
export function followBackoffMs(failures: number): number {
  return Math.min(FOLLOW_MAX_BACKOFF_MS, FOLLOW_INTERVAL_MS * 2 ** Math.max(0, failures - 1))
}

/** A poll that could not be completed and is worth trying again. */
class FollowRetry extends Error {}

/** The server refused the read for good: following cannot go on. */
export class FollowRefused extends Error {}

function answerOf<T>(read: FollowRead<T> | undefined, what: string): T {
  if (read?.data !== undefined) return read.data
  if (!read) throw new FollowRetry(`${what}: no answer`)
  const reason = `${what}: ${read.reason ?? (read.status ? `HTTP ${read.status}` : 'no answer')}`
  throw isRefusedStatus(read.status) ? new FollowRefused(reason) : new FollowRetry(reason)
}

/**
 * Print a deployment's job logs as they are written, and return once nothing
 * more will be: the deployment is in a terminal state and every job's log was
 * read to its end. Each poll asks how the deployment and its jobs are going,
 * then reads only what was appended to the logs that can still grow.
 *
 * A poll that fails is retried with a growing wait and a message, so a server
 * that is down is neither hammered nor followed in silence.
 * A log that keeps failing while the rest is answered is left out, and the
 * follow says so when it ends (`onIncomplete`).
 */
export async function followDeploymentLogs(deps: FollowDeps): Promise<void> {
  const logs = new Map<string, FollowedLog>()
  // A terminal state is final: once read, it is not asked for again.
  let ended: { status: string; finished_at?: string | null } | undefined
  let failures = 0

  for (let poll = 0; ; poll++) {
    try {
      const [deploymentRead, jobsRead] = await Promise.all([ended ? undefined : deps.deployment(), deps.jobs()])
      const deployment = ended ?? answerOf(deploymentRead, 'Could not read the deployment')
      const jobs = answerOf(jobsRead, 'Could not read the deployment jobs')
      const serverNowMs = jobsRead.serverNowMs
      if (isTerminalDeploymentStatus(deployment.status)) ended = deployment

      let failed: FollowRetry | undefined
      for (const job of jobs) {
        let log = logs.get(job.job_id)
        if (!log) {
          log = { cursor: newJobLogCursor(), done: false, leftOut: false, failures: 0, windowFailures: 0, quietReads: 0, nextPoll: 0 }
          logs.set(job.job_id, log)
        }
        if (log.done || !jobHasStarted(job.status)) continue
        // Decided before the read: a log that could not grow any more when
        // the read began was read to its end by it.
        const canGrow = jobLogCanGrow(job, serverNowMs)
        const running = canGrow && !jobIsFinal(job.status)
        if (canGrow && !running && poll < log.nextPoll) continue

        let lines: string[]
        try {
          // The read that closes a log takes all of it: for a job that has
          // ended, the server may cut a window out of a copy made when the
          // job ended, which lacks what was written after that.
          lines = await readJobLog(deps, job, log, !canGrow)
        } catch (err) {
          if (!(err instanceof FollowRetry)) throw err
          // One log that cannot be read does not hold back the others: they
          // are read in this poll, and the wait comes after them.
          failed ??= err
          continue
        }
        lines.forEach((line, index) => deps.print(job, parseLogLine(line, index)))
        if (lines === NO_LOG || !canGrow) log.done = true
        // A job that ended is rarely written to again: ask less and less
        // often while it says nothing, until the read that closes it.
        log.quietReads = running || lines.length > 0 ? 0 : log.quietReads + 1
        log.nextPoll = poll + Math.min(ENDED_JOB_MAX_POLLS, 2 ** log.quietReads)
      }
      if (failed) throw failed

      if (failures > 0) deps.onRecovered()
      failures = 0
      const unread = jobs.some((job) => jobHasStarted(job.status) && !logs.get(job.job_id)?.done)
      if (!unread && deploymentLogsAreOver(deployment, jobs, serverNowMs)) {
        const leftOut = jobs.filter((job) => logs.get(job.job_id)?.leftOut).map((job) => job.name)
        if (leftOut.length > 0) deps.onIncomplete(leftOut)
        return
      }
      await deps.sleep(FOLLOW_INTERVAL_MS)
    } catch (err) {
      if (!(err instanceof FollowRetry)) throw err
      failures++
      const wait = followBackoffMs(failures)
      deps.onRetry(err.message, wait)
      await deps.sleep(wait)
    }
  }
}

/** Where the follow is with one job's log. */
interface FollowedLog {
  cursor: JobLogCursor
  /** Read to its end, or given up on: never asked for again. */
  done: boolean
  /** Given up on after too many failed reads: what was printed of it is not all of it. */
  leftOut: boolean
  /** Reads in a row that failed while the server answered the poll's other reads. */
  failures: number
  /** Reads of a window at the log's end that the server answered with an error. */
  windowFailures: number
  /** Reads in a row that brought nothing since the job ended. */
  quietReads: number
  /** The poll before which an ended job's log is not read again. */
  nextPoll: number
}

/** What {@link readJobLog} returns for a job that ended without a log. */
const NO_LOG: string[] = []

/**
 * The lines appended to a job's log since its last read. With `whole`, they
 * are looked for in a read of the whole log instead of a window at its end.
 */
async function readJobLog(deps: FollowDeps, job: DeploymentJobResponse, log: FollowedLog, whole: boolean): Promise<string[]> {
  let missing = false
  let gaveUp = false
  const lines = await readNewJobLogLines(async (tail) => {
    if (gaveUp) return ''
    const read = await deps.jobLog(job.job_id, tail)
    if (read.data !== undefined) return read.data
    // A job that ended without writing anything has no log.
    if (read.status === 404) {
      missing = true
      return ''
    }
    const reason = `Could not read the logs of ${job.name}: ${read.reason ?? `HTTP ${read.status}`}`
    if (tail !== undefined && read.status !== undefined) log.windowFailures++
    // The poll's other reads were answered, so the failure is this log's
    // (an error of the server, or a read that never finishes): after a few
    // tries the other jobs are followed without this one.
    if (++log.failures >= JOB_LOG_ATTEMPTS) {
      log.done = true
      log.leftOut = true
      gaveUp = true
      deps.onLeftOut(job, reason)
      return ''
    }
    throw new FollowRetry(reason)
    // A server can fail to cut a window out of a log it can still send
    // whole: after two such answers this log is read whole from then on.
  }, log.cursor, { whole: whole || log.windowFailures >= WINDOW_FAILURES_BEFORE_WHOLE })
  if (gaveUp) return NO_LOG
  log.failures = 0
  return missing ? NO_LOG : lines
}

/** Why a read of the generated client brought no data. */
function readFailure(error: unknown, status: number | undefined): string {
  if (error instanceof Error) return error.message
  if (error !== undefined && error !== null && error !== '') return `HTTP ${status ?? '?'}: ${getErrorMessage(error)}`
  return status ? `HTTP ${status}` : 'no answer'
}

/** Run one request of the generated client as a {@link FollowRead}. */
async function followRead<T, R>(
  request: (signal: AbortSignal) => Promise<{ data?: R; error?: unknown; response?: Response }>,
  pick: (data: R) => T | undefined,
  timeoutMs = FOLLOW_REQUEST_TIMEOUT_MS,
): Promise<FollowRead<T>> {
  try {
    const { data, error, response } = await request(AbortSignal.timeout(timeoutMs))
    const serverNowMs = serverTimeMs(response)
    const picked = response?.ok && data !== undefined && data !== null ? pick(data) : undefined
    if (picked !== undefined) return { data: picked, status: response?.status, serverNowMs }
    return { status: response?.status, serverNowMs, reason: readFailure(error, response?.status) }
  } catch (err) {
    return { serverNowMs: Date.now(), reason: err instanceof Error ? err.message : String(err) }
  }
}

async function streamLogs(projectId: number, deploymentId: number): Promise<void> {
  info('Streaming logs (Ctrl+C to stop)...')
  newline()

  const path = { project_id: projectId, deployment_id: deploymentId }
  try {
    await followDeploymentLogs({
      deployment: () => followRead((signal) => getDeployment({ client, path, signal }), (data) => data),
      jobs: () => followRead((signal) => getDeploymentJobs({ client, path, signal }), (data) => data.jobs ?? []),
      jobLog: (jobId, tail) =>
        followRead(
          (signal) =>
            getDeploymentJobLogs({
              client,
              path: { ...path, job_id: jobId },
              signal,
              ...(tail === undefined ? {} : { query: { tail } }),
            }),
          // An empty log is an answer too.
          (data) => (typeof data === 'string' ? data : ''),
          FOLLOW_LOG_TIMEOUT_MS,
        ),
      print: (job, entry) => console.log(colors.muted(`[${job.name}]`), formatLogMessage(entry)),
      onRetry: (reason, waitMs) => warning(`${reason}. Retrying in ${Math.round(waitMs / 1000)}s...`),
      onRecovered: () => console.warn(`${icons.info} ${colors.info('Reading the logs again')}`),
      onLeftOut: (job, reason) => warning(`${reason}. The rest of its logs is left out`),
      // What was printed is not the whole of it: the exit code says so too.
      onIncomplete: (jobNames) => failure(`The logs above are incomplete: those of ${jobNames.join(', ')} could not be read`),
      sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
    })
  } catch (err) {
    if (!(err instanceof FollowRefused)) throw err
    failure(err.message)
  }
}

function printLogLine(log: LogEntry): void {
  console.log(formatLogMessage(log))
}

export function formatLogMessage(log: LogEntry): string {
  const levelColors: Record<string, (s: string) => string> = {
    info: colors.info,
    success: colors.success,
    warning: colors.warning,
    error: colors.error,
  }

  const colorFn = log.level ? (levelColors[log.level] ?? colors.muted) : (s: string) => s
  const timestamp = log.timestamp
    ? colors.muted(new Date(log.timestamp).toLocaleTimeString()) + ' '
    : ''

  return `${timestamp}${colorFn(log.message)}`
}
