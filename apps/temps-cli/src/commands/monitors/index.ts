// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  listMonitors,
  createMonitor,
  getMonitor,
  deleteMonitor,
  getCurrentMonitorStatus,
  getUptimeHistory,
} from '../../api/sdk.gen.js'
import type { MonitorResponse } from '../../api/types.gen.js'
import { requireProjectSlug } from '../../config/resolve-project.js'
import { getProjectBySlug } from '../../api/sdk.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'
import { promptText, promptSelect, promptConfirm } from '../../ui/prompts.js'
import { newline, header, icons, json, colors, success, info, keyValue, failure, cancelled } from '../../ui/output.js'
import {
  failureThreshold,
  failureThresholdText,
  printLocations,
  unsavedFailureThreshold,
  registerTargetMonitorCommands,
} from './targets.js'

export { failureThreshold, failureThresholdText }

const MONITOR_TYPES = ['http', 'tcp', 'ping']
const CHECK_INTERVALS = [
  { name: '1 minute', value: 60 },
  { name: '5 minutes', value: 300 },
  { name: '10 minutes', value: 600 },
  { name: '15 minutes', value: 900 },
  { name: '30 minutes', value: 1800 },
]

export function isValidMonitorType(type: string): boolean {
  return MONITOR_TYPES.includes(type)
}

export function isValidCheckInterval(interval: number): boolean {
  return CHECK_INTERVALS.some((c) => c.value === interval)
}

/**
 * Validates and normalizes `--check-path`. The backend validates too, but we
 * fail fast here with a friendly message so a malformed path never leaves the
 * client (e.g. an agent forgetting the leading "/").
 */
export function normalizeCheckPath(rawCheckPath: string | undefined): string | undefined {
  const checkPath = rawCheckPath?.trim()
  if (checkPath && !checkPath.startsWith('/')) {
    throw new Error(`--check-path must start with "/" (got "${checkPath}")`)
  }
  return checkPath
}

/** The entries of `--accepted-statuses`. The server validates each one. */
export function acceptedStatuses(value: string | undefined): string[] | undefined {
  if (value === undefined) return undefined
  const entries = value
    .split(',')
    .map((item) => item.trim().toLowerCase())
    .filter(Boolean)
  if (entries.length === 0) {
    throw new Error('--accepted-statuses takes codes, classes or ranges, e.g. 200,401 or 2xx,3xx or 200-299')
  }
  return entries
}

/** What a monitor counts as healthy, for `monitors show`. */
export function acceptedStatusesText(entries: string[] | undefined): string {
  return entries?.length ? entries.join(', ') : 'any response below 500 (default)'
}

/** A check's status as the CLI names it, with the non-2xx code a healthy app answers. */
export function statusText(status: CheckSummary): string {
  const code = status.last_check_http_status
  switch (status.current_status) {
    case 'operational':
      return code != null && (code < 200 || code >= 300) ? `UP, returning HTTP ${code}` : 'UP'
    case 'major_outage':
      return 'DOWN'
    case 'unknown':
      return status.last_check_message ? 'UNVERIFIED' : 'UNKNOWN'
    case undefined:
      return 'UNKNOWN'
    default:
      return status.current_status.replaceAll('_', ' ').toUpperCase()
  }
}

/** Why the latest check has its status, when the status does not already say it. */
export function statusReason(status: CheckSummary): string | null {
  const message = status.last_check_message
  return message && message !== `Returning HTTP ${status.last_check_http_status}` ? message : null
}

interface CheckSummary {
  current_status?: string
  last_check_message?: string | null
  last_check_http_status?: number | null
}

function statusColor(status: string | undefined): (text: string) => string {
  switch (status) {
    case 'operational':
      return colors.success
    case 'degraded':
    case 'partial_outage':
      return colors.warning
    case 'major_outage':
      return colors.error
    default:
      return colors.muted
  }
}

export function uptimeColor(percentage: number): (text: string) => string {
  if (percentage >= 99) return colors.success
  if (percentage >= 95) return colors.warning
  return colors.error
}

export function historyTimeRange(days: number, now: Date = new Date()): { startTime: string; endTime: string } {
  const endTime = new Date(now)
  const startTime = new Date(now)
  startTime.setDate(startTime.getDate() - days)
  return { startTime: startTime.toISOString(), endTime: endTime.toISOString() }
}

interface ListOptions {
  projectId: string
  json?: boolean
}

interface CreateOptions {
  projectId: string
  name?: string
  type?: string
  interval?: string
  checkPath?: string
  environmentId?: string
  acceptedStatuses?: string
  failureThreshold?: string
  yes?: boolean
}

interface ShowOptions {
  id: string
  json?: boolean
}

interface RemoveOptions {
  id: string
  force?: boolean
  yes?: boolean
}

interface StatusOptions {
  id: string
  json?: boolean
}

interface HistoryOptions {
  id: string
  json?: boolean
  days?: string
}

export function registerMonitorsCommands(program: Command): void {
  const monitors = program
    .command('monitors')
    .alias('monitoring')
    .description('Manage uptime monitors for status pages')

  monitors
    .command('list')
    .alias('ls')
    .description('List all monitors for a project')
    .requiredOption('--project-id <id>', 'Project ID')
    .option('--json', 'Output in JSON format')
    .action(listMonitorsAction)

  monitors
    .command('create')
    .alias('add')
    .description('Create a new monitor for a project')
    .requiredOption('--project-id <id>', 'Project ID')
    .option('-n, --name <name>', 'Monitor name')
    .option('-t, --type <type>', 'Monitor type (http, tcp, ping)')
    .option('-i, --interval <seconds>', 'Check interval in seconds (60, 300, 600, 900, 1800)')
    .option(
      '--check-path <path>',
      'HTTP health-check path (must start with "/", e.g. /api/healthz). Defaults to "/" for HTTP monitors.',
    )
    .option('--environment-id <id>', 'Environment ID (default: 0 for production)')
    .option(
      '--accepted-statuses <codes>',
      'HTTP codes counted as healthy, e.g. 200 or 2xx,3xx or 200-299,401 (default: any response below 500)',
    )
    .option('--failure-threshold <n>', 'Failed checks in a row before an outage opens, 1 to 10 (default 1)')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(createMonitorAction)

  registerTargetMonitorCommands(monitors)

  monitors
    .command('show')
    .description('Show monitor details and current status')
    .requiredOption('--id <id>', 'Monitor ID')
    .option('--json', 'Output in JSON format')
    .action(showMonitor)

  monitors
    .command('remove')
    .alias('rm')
    .description('Delete a monitor')
    .requiredOption('--id <id>', 'Monitor ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeMonitor)

  monitors
    .command('status')
    .description('Get current status — all monitors for a project, or a single monitor by ID')
    .option('--id <id>', 'Monitor ID (omit to show all monitors for the project)')
    .option('-p, --project <slug>', 'Project slug (auto-detected from .temps/config.json or TEMPS_PROJECT)')
    .option('--json', 'Output in JSON format')
    .action(getMonitorStatusAction)

  monitors
    .command('history')
    .description('Get monitor uptime history')
    .requiredOption('--id <id>', 'Monitor ID')
    .option('--json', 'Output in JSON format')
    .option('--days <days>', 'Number of days to show', '7')
    .action(getMonitorHistory)
}

async function listMonitorsAction(options: ListOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.projectId, 10)
  if (isNaN(id)) {
    failure('Invalid project ID')
    return
  }

  const monitorsData = await withSpinner('Fetching monitors...', async () => {
    const { data, error } = await listMonitors({
      client,
      path: { project_id: id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(monitorsData)
    return
  }

  newline()
  header(`${icons.info} Monitors for Project ${id} (${monitorsData.length})`)

  if (monitorsData.length === 0) {
    info('No monitors configured')
    info(`Run: temps monitors create --project-id ${id} --name my-monitor --type http --interval 300 -y`)
    newline()
    return
  }

  const columns: TableColumn<MonitorResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Type', key: 'monitor_type' },
    { header: 'URL', key: 'monitor_url' },
    { header: 'Interval', accessor: (m) => `${m.check_interval_seconds}s` },
    { header: 'Status', accessor: (m) => m.is_active ? 'active' : 'paused', color: (v) => statusBadge(v === 'active' ? 'active' : 'inactive') },
  ]

  printTable(monitorsData, columns, { style: 'minimal' })
  newline()
}

async function createMonitorAction(options: CreateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  let name: string
  let monitorType: string
  let checkInterval: number
  let environmentId: number

  // Check if automation mode (all required params provided)
  const isAutomation = options.yes && options.name && options.type && options.interval

  if (isAutomation) {
    name = options.name!
    monitorType = options.type!
    checkInterval = parseInt(options.interval!, 10)
    environmentId = options.environmentId ? parseInt(options.environmentId, 10) : 0

    // Validate monitor type
    if (!isValidMonitorType(monitorType)) {
      failure(`Invalid monitor type: ${monitorType}. Available: ${MONITOR_TYPES.join(', ')}`)
      return
    }

    // Validate check interval
    if (!isValidCheckInterval(checkInterval)) {
      const validIntervals = CHECK_INTERVALS.map(c => c.value)
      failure(`Invalid interval: ${checkInterval}. Available: ${validIntervals.join(', ')}`)
      return
    }
  } else {
    // Interactive mode
    name = options.name || await promptText({
      message: 'Monitor name',
      required: true,
    })

    monitorType = options.type || await promptSelect({
      message: 'Monitor type',
      choices: MONITOR_TYPES.map(t => ({
        name: t.toUpperCase(),
        value: t,
      })),
    })

    checkInterval = options.interval
      ? parseInt(options.interval, 10)
      : await promptSelect({
          message: 'Check interval',
          choices: CHECK_INTERVALS,
        }) as number

    // For environment_id, we'd need to list environments - using 0 as default (production)
    environmentId = options.environmentId ? parseInt(options.environmentId, 10) : 0
  }

  // Optional custom health-check path (e.g. /api/healthz).
  const checkPath = normalizeCheckPath(options.checkPath)
  const accepted = acceptedStatuses(options.acceptedStatuses)
  const threshold = failureThreshold(options.failureThreshold)

  const created = await withSpinner('Creating monitor...', async () => {
    const { data, error } = await createMonitor({
      client,
      path: { project_id: projectId },
      body: {
        name,
        monitor_type: monitorType,
        check_interval_seconds: checkInterval,
        environment_id: environmentId,
        ...(checkPath ? { check_path: checkPath } : {}),
        ...(accepted ? { accepted_statuses: accepted } : {}),
        ...(threshold !== undefined ? { failure_threshold: threshold } : {}),
      },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  const unsaved = unsavedFailureThreshold(created.id, threshold, created.failure_threshold)
  if (unsaved) {
    failure(unsaved)
    return
  }
  success(`Monitor "${name}" created successfully`)
  info('The monitor will start checking immediately')
}

async function showMonitor(options: ShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid monitor ID')
    return
  }

  const monitor = await withSpinner('Fetching monitor...', async () => {
    const { data, error } = await getMonitor({
      client,
      path: { monitor_id: id },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Monitor ${options.id} not found`)
    }
    return data
  })

  if (options.json) {
    json(monitor)
    return
  }

  newline()
  header(`${icons.info} ${monitor.name}`)
  keyValue('ID', monitor.id)
  keyValue('Type', monitor.monitor_type)
  keyValue('URL', monitor.monitor_url)
  if (!monitor.check) {
    keyValue('Healthy Status Codes', acceptedStatusesText(monitor.accepted_statuses))
  }
  keyValue('Check Interval', `${monitor.check_interval_seconds} seconds`)
  keyValue('Outage After', failureThresholdText(monitor.failure_threshold))
  keyValue('Status', monitor.is_active ? colors.success('Active') : colors.muted('Paused'))
  keyValue(
    'Next Check',
    monitor.next_check_at ? new Date(monitor.next_check_at).toLocaleString() : colors.muted('Not yet scheduled'),
  )
  keyValue('Project ID', monitor.project_id)
  keyValue('Created', new Date(monitor.created_at).toLocaleString())
  keyValue('Updated', new Date(monitor.updated_at).toLocaleString())
  printLocations(monitor)
  newline()
}

async function removeMonitor(options: RemoveOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid monitor ID')
    return
  }

  // Get monitor details first
  const { data: monitor, error: getError } = await getMonitor({
    client,
    path: { monitor_id: id },
  })

  if (getError || !monitor) {
    failure(`Monitor ${options.id} not found`)
    return
  }

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    const confirmed = await promptConfirm({
      message: `Delete monitor "${monitor.name}"?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Deleting monitor...', async () => {
    const { error } = await deleteMonitor({
      client,
      path: { monitor_id: id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Monitor deleted')
}

/** Resolve project slug → project ID */
async function resolveProjectId(flagValue?: string): Promise<{ id: number; slug: string }> {
  const resolved = await requireProjectSlug(flagValue)
  if (resolved.source !== 'flag') {
    info(`Using project ${colors.bold(resolved.slug)} (from ${resolved.source})`)
  }
  const { data, error } = await getProjectBySlug({
    client,
    path: { slug: resolved.slug },
  })
  if (error || !data) {
    throw new Error(`Project "${resolved.slug}" not found`)
  }
  return { id: data.id, slug: resolved.slug }
}

async function getMonitorStatusAction(options: StatusOptions & { project?: string }): Promise<void> {
  await requireAuth()
  await setupClient()

  // If --id is provided, show single monitor status (original behavior)
  if (options.id) {
    const id = parseInt(options.id, 10)
    if (isNaN(id)) {
      failure('Invalid monitor ID')
      return
    }

    const status = await withSpinner('Fetching status...', async () => {
      const { data, error } = await getCurrentMonitorStatus({
        client,
        path: { monitor_id: id },
      })
      if (error || !data) {
        throw new Error(getErrorMessage(error) ?? 'Failed to get monitor status')
      }
      return data
    })

    if (options.json) {
      json(status)
      return
    }

    newline()
    header(`${icons.info} Monitor Status`)
    keyValue('Current Status', statusColor(status.current_status)(statusText(status)))
    const reason = statusReason(status)
    if (reason) keyValue('Reason', reason)
    if (status.avg_response_time_ms !== null && status.avg_response_time_ms !== undefined) {
      keyValue('Avg Response Time', `${Math.round(status.avg_response_time_ms)}ms`)
    }
    if (status.uptime_percentage !== null && status.uptime_percentage !== undefined) {
      keyValue('Uptime', uptimeColor(status.uptime_percentage)(`${status.uptime_percentage.toFixed(2)}%`))
    }
    if (status.last_check_at) {
      keyValue('Last Check', new Date(status.last_check_at).toLocaleString())
    }
    newline()
    return
  }

  // No --id: show all monitors and their status for the project
  const project = await resolveProjectId(options.project)

  const monitorsData = await withSpinner('Fetching monitors...', async () => {
    const { data, error } = await listMonitors({
      client,
      path: { project_id: project.id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (monitorsData.length === 0) {
    if (options.json) {
      json({ project: project.slug, monitors: [] })
      return
    }
    info('No monitors configured for this project')
    return
  }

  // Fetch current status for each monitor
  const statusResults = await withSpinner('Fetching monitor statuses...', async () => {
    const results = await Promise.allSettled(
      monitorsData.map(async (m) => {
        const { data } = await getCurrentMonitorStatus({
          client,
          path: { monitor_id: m.id },
        })
        return { monitor: m, status: data }
      })
    )
    return results
      .filter((r) => r.status === 'fulfilled')
      .map((r) => (r as PromiseFulfilledResult<{ monitor: MonitorResponse; status: Record<string, unknown> | undefined }>).value)
  })

  if (options.json) {
    json({
      project: project.slug,
      monitors: statusResults.map(({ monitor, status }) => ({
        id: monitor.id,
        name: monitor.name,
        type: monitor.monitor_type,
        url: monitor.monitor_url,
        ...(status as Record<string, unknown>),
      })),
    })
    return
  }

  newline()
  header(`${icons.info} Monitoring Status — ${project.slug}`)
  newline()

  for (const { monitor, status } of statusResults) {
    const s = status as (CheckSummary & { avg_response_time_ms?: number; uptime_percentage?: number; last_check_at?: string }) | null
    const statusIcon = statusColor(s?.current_status)('●')
    const reason = s ? statusReason(s) : null
    const responseTime = s?.avg_response_time_ms != null ? `${Math.round(s.avg_response_time_ms)}ms` : '-'
    const uptime = s?.uptime_percentage !== null && s?.uptime_percentage !== undefined ? `${s.uptime_percentage.toFixed(1)}%` : '-'
    const lastCheck = s?.last_check_at ? new Date(s.last_check_at).toLocaleString() : '-'

    console.log(`  ${statusIcon} ${colors.bold(monitor.name)} (${monitor.monitor_type})`)
    console.log(`    Status: ${statusText(s ?? {})}  |  Response: ${responseTime}  |  Uptime: ${uptime}  |  Last: ${lastCheck}`)
    if (reason) console.log(`    Reason: ${reason}`)
    console.log(`    URL: ${colors.muted(monitor.monitor_url || '-')}`)
    newline()
  }
}

async function getMonitorHistory(options: HistoryOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid monitor ID')
    return
  }

  const days = parseInt(options.days || '7', 10)

  // Calculate start_time and end_time based on days
  const { startTime, endTime } = historyTimeRange(days)

  const history = await withSpinner('Fetching history...', async () => {
    const { data, error } = await getUptimeHistory({
      client,
      path: { monitor_id: id },
      query: {
        days,
        start_time: startTime,
        end_time: endTime,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(history)
    return
  }

  newline()
  header(`${icons.info} Uptime History (Last ${days} days)`)

  if (!history || !history.uptime_data || history.uptime_data.length === 0) {
    info('No history data available')
    newline()
    return
  }

  // Show data points
  for (const entry of history.uptime_data) {
    const statusIcon = statusColor(entry.status)('●')
    const date = new Date(entry.timestamp).toLocaleString()
    const responseTime = entry.response_time_ms != null ? `${entry.response_time_ms}ms` : 'N/A'
    console.log(`  ${statusIcon} ${date}: ${entry.status} (${responseTime})`)
  }
  newline()
}
