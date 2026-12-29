// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState, useEffect, useCallback } from 'react'
import { render, Box, Text, Newline } from 'ink'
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

interface JobState {
  job: DeploymentJobResponse
  logs: LogEntry[]
  lastLogLine: number
}

// `stopped` is where the server leaves a deployment that was superseded
// mid-flight (a rollback or a newer deploy stopped it): it never went live,
// so watching it ends as a failure instead of waiting out the timeout.
const FAILURE_STATUSES = ['failed', 'error', 'cancelled', 'stopped']
const SUCCESS_STATUSES = ['success', 'completed', 'deployed']
const TERMINAL_STATUSES = [...SUCCESS_STATUSES, ...FAILURE_STATUSES]
const FAILED_JOB_STATUSES = ['failure', 'cancelled']
const REQUEST_TIMEOUT_MS = 30_000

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

/**
 * A job timestamp in milliseconds, or `undefined` when it cannot be read.
 * The API sends ISO 8601; older servers sent epoch seconds or milliseconds.
 */
function toMs(timestamp: string | number): number | undefined {
  const ms =
    typeof timestamp === 'string'
      ? Date.parse(timestamp)
      : timestamp < 946684800000
        ? timestamp * 1000
        : timestamp
  return Number.isFinite(ms) ? ms : undefined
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
      <Text color={color}>{icon} {message}</Text>
    </Box>
  )
}

// Job row component
function JobRow({ jobState, isFinished }: { jobState: JobState; isFinished?: boolean }) {
  const { job, logs } = jobState
  const duration = job.started_at
    ? formatDuration(job.started_at, job.finished_at ?? undefined)
    : ''

  const statusColor = getStatusColor(job.status)
  // Show fewer logs when finished to keep output compact
  const maxLogs = isFinished ? 3 : (job.status === 'running' ? 10 : 5)
  const recentLogs = logs.slice(-maxLogs)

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

  // Fetch jobs helper
  const fetchJobs = useCallback(async (currentJobStates: Map<string, JobState>): Promise<Map<string, JobState>> => {
    const jobsRes = await read('/jobs')

    if (!jobsRes.ok) return currentJobStates

    const jobsData = (await jobsRes.json()) as { jobs: DeploymentJobResponse[] }
    const jobs = jobsData.jobs || []
    jobs.sort((a, b) => a.id - b.id)

    const newJobStates = new Map(currentJobStates)

    for (const job of jobs) {
      let state = newJobStates.get(job.job_id)
      if (!state) {
        state = { job, logs: [], lastLogLine: 0 }
      } else {
        state = { ...state, job }
      }

      // Fetch logs for jobs that have started
      if (job.status !== 'pending' && job.status !== 'queued') {
        try {
          const logsRes = await read(`/jobs/${job.id}/logs`)

          if (logsRes.ok) {
            const logsText = await logsRes.text()
            if (logsText.trim()) {
              const newLogs: LogEntry[] = []
              for (const line of logsText.trim().split('\n')) {
                if (!line.trim()) continue
                try {
                  const entry = JSON.parse(line) as LogEntry
                  if (entry.line > state.lastLogLine) {
                    newLogs.push(entry)
                    state.lastLogLine = entry.line
                  }
                } catch { /* skip malformed log lines */ }
              }
              if (newLogs.length > 0) {
                state = { ...state, logs: [...state.logs, ...newLogs] }
              }
            }
          }
        } catch { /* skip log fetch errors */ }
      }

      newJobStates.set(job.job_id, state)
    }

    return newJobStates
  }, [read])

  // Main polling effect
  useEffect(() => {
    let cancelled = false
    const timeoutMs = timeoutSecs * 1000
    let latestJobStates = jobStates
    // Whether any poll said how the deployment is going, and why the last one
    // that did not.
    let answered = false
    let unread = ''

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

          // 2. Always fetch jobs (so final states are captured)
          // Optional job details must not hide a terminal deployment status.
          try {
            latestJobStates = await fetchJobs(latestJobStates)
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

            // Success — deployment is in a terminal success state. Before
            // saying so, ask whether the app can reach Temps at the address
            // it was given; an older server has no answer, which prints nothing.
            if (!staticFiles) {
              setControlPlaneReach(await fetchControlPlaneReach(apiUrl, apiKey))
            }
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
        <JobRow key={jobState.job.job_id} jobState={jobState} isFinished={isFinished} />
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
      />
    )
  })
}
