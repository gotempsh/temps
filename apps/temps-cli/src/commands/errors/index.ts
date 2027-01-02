// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth, config, credentials } from '../../config/store.js'
import { setupClient, client, getErrorMessage, normalizeApiUrl } from '../../lib/api-client.js'
import {
  bulkUpdateErrorGroups,
  setErrorGroupAssignee,
  listErrorGroupFingerprints,
  mergeErrorGroups,
  splitErrorGroup,
  unmergeErrorGroup,
  listErrorGroups,
  getErrorGroup,
  updateErrorGroup,
  listErrorEvents,
  getErrorEvent,
  getErrorEventBySdkId,
  getErrorStats,
  getErrorTimeSeries,
  getErrorDashboardStats,
  getCurrentUser,
} from '../../api/sdk.gen.js'
import type { ErrorGroupResponse, ErrorEventResponse, ErrorTimeSeriesDataResponse } from '../../api/types.gen.js'
import { withSpinner, startSpinner, succeedSpinner, failSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'
import { newline, header, icons, json, colors, success, info, warning, keyValue, formatRelativeTime, failure } from '../../ui/output.js'
import { readFile, readdir } from 'node:fs/promises'
import { existsSync, statSync } from 'node:fs'
import { resolve, basename, join } from 'node:path'
import { registerActivityCommands } from './activity.js'
import { registerInboundFilterCommands } from './filters.js'
import { checkIssueType, registerPerformanceCommands } from './performance.js'
import { registerReleaseHealthCommands } from './release-health.js'
import { registerAttachmentCommands } from './attachments.js'
import { registerSourceControlCommands } from './source-control.js'
import { applySavedSearch, loadSavedSearch, registerSavedSearchCommands } from './saved-searches.js'
import { fieldFlags } from '../../lib/endpoint.js'
import { openFile } from '../../lib/files.js'
import { fileForm, isUnreadable } from '../../lib/multipart.js'
import { resolveProjectFlag } from '../../lib/project-id.js'
import { ValidationError } from '../../utils/errors.js'
import type { ListErrorEventsData } from '../../api/types.gen.js'

interface ListOptions {
  /** Set by the preAction hook once `-p` resolved a slug. */
  projectName?: string
  projectId: string
  status?: string
  page?: string
  pageSize?: string
  environmentId?: string
  startDate?: string
  endDate?: string
  sortBy?: string
  sortOrder?: string
  assignee?: string
  search?: string
  savedSearch?: string
  type?: string
  json?: boolean
}

interface AssignOptions {
  projectId: string
  groupId: string
  userId?: string
  teamId?: string
  me?: boolean
  none?: boolean
  json?: boolean
}

/** Body of `PUT .../assignee` from the `errors assign` flags. */
export function buildAssigneeBody(
  options: Pick<AssignOptions, 'userId' | 'teamId' | 'me' | 'none'>,
  currentUserId: number | undefined
): { user_id?: number; team_id?: number } {
  const chosen = [options.userId, options.teamId, options.me, options.none].filter(
    (v) => v !== undefined && v !== false
  )
  if (chosen.length !== 1) {
    throw new Error('Choose exactly one of --user-id, --team-id, --me or --none')
  }
  if (options.none) return {}
  if (options.me) {
    if (currentUserId === undefined) {
      throw new Error('--me needs a signed-in user; use --user-id instead')
    }
    return { user_id: currentUserId }
  }
  const raw = (options.userId ?? options.teamId) as string
  const id = Number(raw)
  if (!Number.isInteger(id) || id <= 0) {
    throw new Error(`Expected a positive numeric id, got "${raw}"`)
  }
  return options.userId !== undefined ? { user_id: id } : { team_id: id }
}

/** Check the `--assignee` list filter before sending it. */
export function checkAssigneeFilter(value: string): string {
  const trimmed = value.trim()
  if (!/^(me|none|user:[0-9]+|team:[0-9]+)$/.test(trimmed)) {
    throw new Error(`--assignee takes me, none, user:<id> or team:<id>; got "${value}"`)
  }
  return trimmed
}

interface ShowOptions {
  projectId: string
  groupId: string
  json?: boolean
}

/** `--ignore-*` flags shared by `errors update` and `errors bulk`. */
export interface IgnoreFlags {
  /** With resolve: stay resolved until an event from a newer release. */
  inNextRelease?: boolean
  /** With resolve: resolved in the release out now. */
  inCurrentRelease?: boolean
  /** With resolve: resolved in this release. */
  inRelease?: string
  ignoreFor?: string
  ignoreUntil?: string
  ignoreCount?: string
  ignoreUsers?: string
  ignoreForever?: boolean
}

interface UpdateOptions extends IgnoreFlags {
  projectId: string
  groupId: string
  status: string
  assignedTo?: string
}

interface BulkOptions extends IgnoreFlags {
  projectId: string
  action: string
  groupIds?: string
  status?: string
  environmentId?: string
  startDate?: string
  endDate?: string
  search?: string
  json?: boolean
}

interface MergeOptions {
  projectId: string
  groupId: string
  sourceGroupIds: string
  json?: boolean
}

interface UnmergeOptions {
  projectId: string
  groupId: string
  json?: boolean
}

interface SplitOptions {
  projectId: string
  groupId: string
  fingerprints: string
  title?: string
  json?: boolean
}

interface FingerprintsOptions {
  projectId: string
  groupId: string
  json?: boolean
}

interface EventsListOptions {
  projectId: string
  groupId: string
  page?: string
  pageSize?: string
  json?: boolean
}

interface EventShowOptions {
  projectId: string
  groupId?: string
  eventId: string
  json?: boolean
}

/** How `errors event` finds an event: by the ID Temps stored it under
 * (with its group), or by the 32-hex-digit ID the SDK returned. */
export type EventLookup =
  | { kind: 'stored'; eventId: number; groupId: number }
  | { kind: 'sdk'; sdkEventId: string }

/** Read `--event-id` (and `--group-id`): a 32-hex-digit SDK event ID, with or
 * without dashes, needs no group; a stored numeric ID needs its group. */
export function parseEventLookup(eventId: string, groupId?: string): EventLookup {
  const trimmed = eventId.trim()
  const hex = trimmed.replace(/-/g, '')
  // Checked first: an SDK ID can be all decimal digits, and no stored ID is
  // 32 digits long.
  if (/^[0-9a-fA-F]{32}$/.test(hex)) {
    return { kind: 'sdk', sdkEventId: hex.toLowerCase() }
  }
  if (!/^\d+$/.test(trimmed)) {
    throw new Error(
      `--event-id must be a stored event ID (a number) or the 32-hex-digit ID the SDK returned, not "${eventId}"`,
    )
  }
  const group = groupId === undefined ? NaN : Number(groupId.trim())
  if (!Number.isInteger(group) || group <= 0) {
    throw new Error('--group-id is required with a stored event ID; an SDK event ID needs no group')
  }
  return { kind: 'stored', eventId: Number(trimmed), groupId: group }
}

/** A group's label: its short ID (`SLUG-12`), or `#id` for a group without one. */
export function groupLabel(group: Pick<ErrorGroupResponse, 'id' | 'short_id'>): string {
  return group.short_id ?? `#${group.id}`
}

interface StatsOptions {
  /** Set by the preAction hook once `-p` resolved a slug. */
  projectName?: string
  projectId: string
  json?: boolean
}

interface TimelineOptions {
  projectId: string
  days?: string
  bucket?: string
  environmentId?: string
  json?: boolean
}

interface DashboardOptions {
  /** Set by the preAction hook once `-p` resolved a slug. */
  projectName?: string
  projectId: string
  days?: string
  compare?: boolean
  json?: boolean
}

const ERROR_STATUSES = ['unresolved', 'resolved', 'ignored']

/** Transitions `temps errors bulk` accepts, as the API names them. */
export const BULK_ERROR_ACTIONS = ['resolve', 'unresolve', 'ignore'] as const

/** Groups one bulk request may name explicitly; mirrors the server's cap. */
export const BULK_ERROR_GROUP_LIMIT = 1000

/** Groups one merge request may absorb; mirrors the server's cap. */
export const MAX_MERGE_SOURCES = 50

/**
 * Parse `--group-ids 12,15,18` into positive integers, rejecting anything
 * that is not a group id so a typo cannot silently widen or narrow the
 * selection.
 */
export function parseGroupIds(raw: string): number[] {
  const ids = raw
    .split(',')
    .map((part) => part.trim())
    .filter((part) => part.length > 0)
    .map((part) => {
      if (!/^[0-9]+$/.test(part)) {
        throw new Error(`Invalid group ID: ${part}`)
      }
      const id = Number.parseInt(part, 10)
      if (id <= 0) {
        throw new Error(`Invalid group ID: ${part}`)
      }
      return id
    })
  const unique = [...new Set(ids)]
  if (unique.length === 0) {
    throw new Error('--group-ids needs at least one group ID')
  }
  if (unique.length > BULK_ERROR_GROUP_LIMIT) {
    throw new Error(
      `--group-ids names ${unique.length} groups; at most ${BULK_ERROR_GROUP_LIMIT} per request`
    )
  }
  return unique
}

/** When an ignored group comes back, as the API takes it. */
export interface IgnoreConditionsBody {
  until?: string
  event_count?: number
  user_count?: number
  forever?: boolean
}

const DURATION_UNITS: Record<string, number> = {
  m: 60_000,
  h: 3_600_000,
  d: 86_400_000,
  w: 604_800_000,
}

function positiveInteger(raw: string, flag: string): number {
  if (!/^[0-9]+$/.test(raw.trim()) || Number.parseInt(raw, 10) <= 0) {
    throw new Error(`${flag} must be a positive whole number, got "${raw}"`)
  }
  return Number.parseInt(raw, 10)
}

/**
 * Turn the `--ignore-*` flags into ignore conditions, or `undefined` when
 * none is given (a plain ignore: the next event reopens the group).
 * `--ignore-for 7d` is resolved against `now` into an absolute time.
 */
export function buildIgnoreConditions(
  flags: IgnoreFlags,
  now: Date = new Date()
): IgnoreConditionsBody | undefined {
  const body: IgnoreConditionsBody = {}
  if (flags.ignoreFor && flags.ignoreUntil) {
    throw new Error('Use either --ignore-for or --ignore-until, not both')
  }
  if (flags.ignoreFor) {
    const match = /^([0-9]+)\s*([mhdw])$/.exec(flags.ignoreFor.trim())
    if (!match) {
      throw new Error(
        `--ignore-for takes a number and a unit (m, h, d, w), such as 30m or 7d; got "${flags.ignoreFor}"`
      )
    }
    const [, digits = '', unit = ''] = match
    const amount = positiveInteger(digits, '--ignore-for')
    const unitMs = DURATION_UNITS[unit] ?? 0
    body.until = new Date(now.getTime() + amount * unitMs).toISOString()
  }
  if (flags.ignoreUntil) {
    const until = new Date(flags.ignoreUntil)
    if (Number.isNaN(until.getTime())) {
      throw new Error(`--ignore-until is not a date: "${flags.ignoreUntil}"`)
    }
    body.until = until.toISOString()
  }
  if (flags.ignoreCount) {
    body.event_count = positiveInteger(flags.ignoreCount, '--ignore-count')
  }
  if (flags.ignoreUsers) {
    body.user_count = positiveInteger(flags.ignoreUsers, '--ignore-users')
  }
  if (flags.ignoreForever) {
    if (Object.keys(body).length > 0) {
      throw new Error('--ignore-forever cannot be combined with the other --ignore-* flags')
    }
    body.forever = true
  }
  return Object.keys(body).length > 0 ? body : undefined
}

/** Register the `--ignore-*` flags on a command. */
function withIgnoreFlags(command: Command): Command {
  return command
    .option('--ignore-for <duration>', 'With ignore: come back after this long (30m, 12h, 7d, 2w)')
    .option('--ignore-until <date>', 'With ignore: come back at this time (ISO 8601)')
    .option('--ignore-count <n>', 'With ignore: come back after this many more occurrences')
    .option('--ignore-users <n>', 'With ignore: come back once this many new users are affected')
    .option('--ignore-forever', 'With ignore: never come back on its own')
    .option(
      '--in-next-release',
      'With resolve: stay resolved until an event arrives from a release newer than the current one'
    )
    .option(
      '--in-current-release',
      'With resolve: resolved in the release out now; an event from a newer release reopens it'
    )
    .option(
      '--in-release <version>',
      'With resolve: resolved in this release; an event from a newer release reopens it'
    )
}

/** Refuse `--in-next-release` with anything but a resolve. */
export function checkInNextRelease(inNextRelease: boolean | undefined, resolving: boolean): void {
  if (inNextRelease && !resolving) {
    throw new Error('--in-next-release goes with resolving (--status resolved or --action resolve)')
  }
}

/**
 * The release a resolve applies to, as request fields. At most one of
 * `--in-next-release`, `--in-current-release` and `--in-release`, and only
 * with a resolve.
 */
export function releaseResolution(
  flags: Pick<IgnoreFlags, 'inNextRelease' | 'inCurrentRelease' | 'inRelease'>,
  resolving: boolean
): { in_next_release: boolean; in_current_release: boolean; in_release?: string } {
  const inRelease = flags.inRelease?.trim() || undefined
  const chosen = [flags.inNextRelease, flags.inCurrentRelease, inRelease !== undefined].filter(Boolean)
  if (chosen.length > 1) {
    throw new Error('Use only one of --in-next-release, --in-current-release and --in-release')
  }
  if (chosen.length === 1 && !resolving) {
    throw new Error(
      'The --in-*-release flags go with resolving (--status resolved or --action resolve)'
    )
  }
  return {
    in_next_release: flags.inNextRelease ?? false,
    in_current_release: flags.inCurrentRelease ?? false,
    in_release: inRelease,
  }
}

// Source map interfaces
interface SourceMapUploadOptions {
  projectId: string
  release: string
  file: string
  filePath?: string
  dist?: string
}

interface SourceMapListOptions {
  projectId: string
  release: string
  json?: boolean
}

interface SourceMapReleasesOptions {
  /** Set by the preAction hook once `-p` resolved a slug. */
  projectName?: string
  projectId: string
  json?: boolean
}

interface SourceMapDeleteReleaseOptions {
  projectId: string
  release: string
}

interface SourceMapDeleteOneOptions {
  projectId: string
  sourceMapId: string
}

// Source map API response shapes
interface SourceMapResponse {
  id: number
  project_id: number
  release: string
  file_path: string
  dist?: string
  size_bytes: number
  checksum?: string
  created_at: string
}

interface SourceMapListResponse {
  source_maps: SourceMapResponse[]
  total: number
}

interface ReleaseListResponse {
  releases: string[]
}

interface SourceFileUploadOptions {
  projectId: string
  release: string
  file?: string
  filePath?: string
  dir?: string
  ext?: string
}

interface SourceFileListOptions {
  projectId: string
  release: string
  json?: boolean
}

interface SourceFileDeleteOptions {
  projectId: string
  release: string
}

// Source file API response shapes
interface SourceFileResponse {
  id: number
  project_id: number
  release: string
  file_path: string
  size_bytes: number
  checksum?: string
  created_at: string
}

interface SourceFileListResponse {
  source_files: SourceFileResponse[]
  total: number
}

/// Default source extensions uploaded by `source-files upload --dir`.
const DEFAULT_SOURCE_EXTS = [
  'go', 'rs', 'py', 'rb', 'js', 'jsx', 'ts', 'tsx', 'java', 'kt',
  'c', 'h', 'cpp', 'cc', 'hpp', 'cs', 'php', 'swift', 'scala', 'ex', 'exs',
]

/// Directory names never walked by `--dir` (deps, build output, VCS metadata).
const SKIP_DIRS = new Set([
  '.git', 'node_modules', 'vendor', 'target', 'dist', 'build',
  '.next', '.nuxt', '.venv', 'venv', '__pycache__', '.temps',
])

interface DeleteResponse {
  deleted: number
}

/** Help for `-p, --project`, the same form the other `errors` commands take. */
const PROJECT_HELP = 'Project slug or ID (default: the linked project)'

/**
 * Resolve `-p, --project` or `--project-id` (a slug or an ID, or the linked
 * project when neither is given) to the numeric ID the actions read from
 * `projectId`. Only for commands that declare both flags.
 */
export async function resolveProjectOptions(command: Command): Promise<void> {
  const longs = new Set(command.options.map((option) => option.long))
  if (!longs.has('--project') || !longs.has('--project-id')) return
  const { project, projectId } = command.opts<{ project?: string; projectId?: string }>()
  if (project !== undefined && projectId !== undefined && project.trim() !== projectId.trim()) {
    throw new ValidationError('Pass -p/--project or --project-id, not both')
  }
  const value = (project ?? projectId)?.trim()
  // An ID needs no lookup; a slug or the linked project does.
  if (value === undefined || !/^\d+$/.test(value)) await setupClient()
  const resolved = await resolveProjectFlag(value)
  command.setOptionValue('projectId', String(resolved.id))
  command.setOptionValue('projectName', resolved.slug)
}

/**
 * The project as output names it: its slug once `-p` resolved one, and the
 * number only when the number is all the user gave.
 */
export function projectLabel(options: { projectId: string | number; projectName?: string }): string {
  const name = options.projectName?.trim()
  return name && name !== String(options.projectId) ? name : `project ${options.projectId}`
}

/** A group's short ID: the project's prefix and the group's number, `SHOP-12`. */
const GROUP_SHORT_ID = /^[A-Za-z0-9][A-Za-z0-9_-]*-\d+$/

/** Help for `--group-id`, which takes a short ID as well as the number. */
const GROUP_HELP = 'Error group ID or short ID (SHOP-12)'

/**
 * Resolve `--group-id` given as a short ID (`SHOP-12`, as the console and
 * commit messages show it) to the group's number. Needs the project, so it
 * runs after {@link resolveProjectOptions}. Only an exact match counts:
 * `SHOP-1` never opens `SHOP-12`.
 */
export async function resolveGroupIdOption(command: Command): Promise<void> {
  if (!command.options.some((option) => option.long === '--group-id')) return
  const { groupId, projectId, projectName } = command.opts<{
    groupId?: string
    projectId?: string
    projectName?: string
  }>()
  const value = groupId?.trim()
  if (value === undefined || /^\d+$/.test(value) || projectId === undefined) return
  if (!GROUP_SHORT_ID.test(value)) {
    throw new ValidationError(`--group-id takes a group number or a short ID such as SHOP-12, not '${value}'`)
  }
  await setupClient()
  const { data, error } = await listErrorGroups({
    client,
    path: { project_id: Number(projectId) },
    query: { search: value, page_size: 5 },
  })
  if (error || !data) {
    throw new Error(getErrorMessage(error) ?? `Could not look up error group ${value}`)
  }
  const wanted = value.toUpperCase()
  const group = data.data.find((candidate) => candidate.short_id?.toUpperCase() === wanted)
  if (!group) throw new ValidationError(`No error group ${wanted} in ${projectLabel({ projectId, projectName })}`)
  command.setOptionValue('groupId', String(group.id))
}

export function registerErrorsCommands(program: Command): void {
  const errors = program
    .command('errors')
    .alias('error')
    .description('Manage error tracking and error groups')
    .hook('preAction', async (_errors, action) => {
      await resolveProjectOptions(action)
      await resolveGroupIdOption(action)
    })

  errors
    .command('list')
    .alias('ls')
    .description('List error groups for a project')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .option('--status <status>', 'Filter by status (unresolved, resolved, ignored)')
    .option('--page <page>', 'Page number')
    .option('--page-size <size>', 'Page size')
    .option('--environment-id <id>', 'Filter by environment ID')
    .option('--start-date <date>', 'Filter by start date (ISO 8601)')
    .option('--end-date <date>', 'Filter by end date (ISO 8601)')
    .option('--sort-by <field>', 'Sort by field (e.g., total_count, last_seen, first_seen)')
    .option('--sort-order <order>', 'Sort order: asc or desc')
    .option('--assignee <who>', 'Only groups assigned to: me (you or your teams), none, user:<id> or team:<id>')
    .option('--search <text>', 'Only groups whose title, type or message contains this text')
    .option('--saved-search <id>', 'Apply a saved search; flags given here override its filters')
    .option('--type <type>', 'Only errors, or only performance issues found in traces: error or performance')
    .option('--json', 'Output in JSON format')
    .action(listErrorGroupsAction)

  errors
    .command('assign')
    .description('Assign an error group to a user or team, or unassign it')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--group-id <id>', GROUP_HELP)
    .option('--user-id <id>', 'Assign to this user')
    .option('--team-id <id>', 'Assign to this team')
    .option('--me', 'Assign to yourself')
    .option('--none', 'Unassign the group')
    .option('--json', 'Output in JSON format')
    .action(assignErrorGroupAction)

  errors
    .command('show')
    .description('Show error group details')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--group-id <id>', GROUP_HELP)
    .option('--json', 'Output in JSON format')
    .action(showErrorGroup)

  withIgnoreFlags(
    errors
      .command('update')
      .description('Update error group status')
      .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
      .requiredOption('--group-id <id>', GROUP_HELP)
      .requiredOption('--status <status>', 'New status (unresolved, resolved, ignored)')
      .option('--assigned-to <email>', 'Assign to the user with this email ("" unassigns); see also errors assign')
  ).action(updateErrorGroupAction)

  const bulk = errors
    .command('bulk')
    .description('Resolve, reopen or ignore many error groups in one request')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--action <action>', `Transition to apply (${BULK_ERROR_ACTIONS.join(', ')})`)
    .option('--group-ids <ids>', `Comma-separated group IDs (at most ${BULK_ERROR_GROUP_LIMIT})`)
    .option('--status <status>', 'Select every group in this status instead of listing IDs')
    .option('--environment-id <id>', 'Select every group of this environment')
    .option('--start-date <date>', 'With --end-date: only groups with events in the window (ISO 8601)')
    .option('--end-date <date>', 'With --start-date: only groups with events in the window (ISO 8601)')
    .option('--search <text>', 'Select groups whose title, type or message contains this text')
    .option('--json', 'Output in JSON format')

  withIgnoreFlags(bulk).action(bulkUpdateErrorGroupsAction)

  errors
    .command('merge')
    .description('Merge other error groups into one surviving group')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--group-id <id>', 'Surviving error group ID or short ID')
    .requiredOption('--source-group-ids <ids>', `Comma-separated group IDs to merge in (at most ${MAX_MERGE_SOURCES})`)
    .option('--json', 'Output in JSON format')
    .action(mergeErrorGroupsAction)

  errors
    .command('unmerge')
    .description('Take an error group back out of the merge it is part of')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--group-id <id>', 'Merged-away error group ID or short ID')
    .option('--json', 'Output in JSON format')
    .action(unmergeErrorGroupAction)

  errors
    .command('split')
    .description('Split fingerprints out of an error group into a new one')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--group-id <id>', GROUP_HELP)
    .requiredOption('--fingerprints <hashes>', 'Comma-separated fingerprint hashes to move out')
    .option('--title <title>', 'Title for the new group')
    .option('--json', 'Output in JSON format')
    .action(splitErrorGroupAction)

  errors
    .command('fingerprints')
    .description('List the fingerprints routing to an error group')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--group-id <id>', GROUP_HELP)
    .option('--json', 'Output in JSON format')
    .action(listErrorGroupFingerprintsAction)

  registerInboundFilterCommands(errors)
  registerActivityCommands(errors)
  registerSavedSearchCommands(errors)
  registerPerformanceCommands(errors)
  registerReleaseHealthCommands(errors)
  registerAttachmentCommands(errors)
  registerSourceControlCommands(errors)

  EVENTS_TAG_FILTER.addTo(
    errors
      .command('events')
      .description('List events in an error group')
      .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
      .requiredOption('--group-id <id>', GROUP_HELP)
      .option('--page <page>', 'Page number')
      .option('--page-size <size>', 'Page size')
      .option('--json', 'Output in JSON format'),
  ).action(listErrorEventsAction)

  errors
    .command('event')
    .description('Show a specific error event, by its stored ID or the ID the SDK returned')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .option('--group-id <id>', 'Error group ID or short ID (needed with a stored event ID)')
    .requiredOption('--event-id <id>', 'Stored event ID, or the 32-hex-digit event ID the SDK returned')
    .option('--json', 'Output in JSON format')
    .action(showErrorEvent)

  errors
    .command('stats')
    .description('Get error statistics for a project')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .option('--json', 'Output in JSON format')
    .action(getErrorStatsAction)

  errors
    .command('timeline')
    .description('Get error time series data')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .option('--days <days>', 'Number of days to show', '7')
    .option('--bucket <bucket>', 'Time bucket size (e.g., "1h", "15m", "1d")', '1h')
    .option('--environment-id <id>', 'Filter chart data to a specific environment ID')
    .option('--json', 'Output in JSON format')
    .action(getErrorTimelineAction)

  errors
    .command('dashboard')
    .description('Get error dashboard statistics')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .option('--days <days>', 'Number of days to show', '7')
    .option('--compare', 'Compare to previous period')
    .option('--json', 'Output in JSON format')
    .action(getErrorDashboardAction)

  // Source maps subcommand group
  const sourcemaps = errors
    .command('sourcemaps')
    .alias('sm')
    .description('Manage source maps for error symbolication')

  sourcemaps
    .command('upload')
    .description('Upload a source map file for a release')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--release <version>', 'Release version (e.g. commit SHA)')
    .requiredOption('--file <path>', 'Path to the .map file')
    .option('--file-path <urlpath>', 'URL path in stack traces (e.g. ~/assets/main.js)')
    .option('--dist <dist>', 'Distribution identifier')
    .action(uploadSourceMap)

  sourcemaps
    .command('list')
    .alias('ls')
    .description('List source maps for a release')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--release <version>', 'Release version')
    .option('--json', 'Output in JSON format')
    .action(listSourceMaps)

  sourcemaps
    .command('releases')
    .description('List all releases that have source maps')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .option('--json', 'Output in JSON format')
    .action(listSourceMapReleases)

  sourcemaps
    .command('delete')
    .description('Delete all source maps for a release')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--release <version>', 'Release version')
    .action(deleteReleaseSourceMaps)

  sourcemaps
    .command('delete-one')
    .description('Delete a specific source map by ID')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--source-map-id <id>', 'Source map ID')
    .action(deleteSourceMap)

  const sourceFiles = errors
    .command('source-files')
    .alias('sf')
    .description('Manage raw source files for native (Go/Rust/…) symbolication')

  sourceFiles
    .command('upload')
    .description('Upload source file(s) for a release (single --file or a --dir tree)')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption(
      '--release <version>',
      'Release version (must match the app\'s SENTRY_RELEASE, e.g. the deployed commit SHA)'
    )
    .option('--file <path>', 'Path to a single source file')
    .option(
      '--file-path <path>',
      'Path as it appears in stack frames (e.g. internal/gateway/main.go); defaults to the file name'
    )
    .option('--dir <root>', 'Upload every source file under this directory, recursively')
    .option(
      '--ext <csv>',
      `Comma-separated extensions to include with --dir (default: ${DEFAULT_SOURCE_EXTS.join(',')})`
    )
    .action(uploadSourceFileAction)

  sourceFiles
    .command('list')
    .alias('ls')
    .description('List uploaded source files for a release')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--release <version>', 'Release version')
    .option('--json', 'Output in JSON format')
    .action(listSourceFilesAction)

  sourceFiles
    .command('delete')
    .description('Delete all source files for a release')
    .option('-p, --project <slug-or-id>', PROJECT_HELP)
    .option('--project-id <slug-or-id>', 'Same as --project')
    .requiredOption('--release <version>', 'Release version')
    .action(deleteSourceFilesAction)
}

async function listErrorGroupsAction(flags: ListOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(flags.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }
  let options = flags
  if (flags.savedSearch) {
    try {
      options = applySavedSearch(flags, await loadSavedSearch(projectId, flags.savedSearch))
    } catch (e) {
      failure(e instanceof Error ? e.message : String(e))
      return
    }
  }

  if (options.status && !ERROR_STATUSES.includes(options.status)) {
    failure(`Invalid status: ${options.status}. Available: ${ERROR_STATUSES.join(', ')}`)
    return
  }

  const environmentId = options.environmentId ? parseInt(options.environmentId, 10) : undefined
  let assignee: string | undefined
  let issueType: string | undefined
  try {
    issueType = options.type ? checkIssueType(options.type) : undefined
    assignee = options.assignee ? checkAssigneeFilter(options.assignee) : undefined
  } catch (e) {
    failure(e instanceof Error ? e.message : String(e))
    return
  }

  const result = await withSpinner('Fetching error groups...', async () => {
    const { data, error } = await listErrorGroups({
      client,
      path: { project_id: projectId },
      query: {
        page: options.page ? parseInt(options.page, 10) : undefined,
        page_size: options.pageSize ? parseInt(options.pageSize, 10) : undefined,
        status: options.status ?? undefined,
        ...(environmentId && { environment_id: environmentId }),
        ...(options.startDate && { start_date: options.startDate }),
        ...(options.endDate && { end_date: options.endDate }),
        ...(options.sortBy && { sort_by: options.sortBy }),
        ...(options.sortOrder && { sort_order: options.sortOrder }),
        ...(assignee && { assignee }),
        ...(options.search && { search: options.search }),
        ...(issueType && { issue_type: issueType }),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  const groups = result?.data ?? []
  const pagination = result?.pagination

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.info} Error Groups for ${projectLabel({ projectId, projectName: flags.projectName })} (${pagination?.total_count ?? groups.length})`)

  if (groups.length === 0) {
    info('No error groups found')
    newline()
    return
  }

  const columns: TableColumn<ErrorGroupResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Short ID', accessor: (g) => g.short_id ?? '-' },
    { header: 'Title', key: 'title', color: (v) => colors.bold(v.length > 50 ? v.slice(0, 50) + '...' : v) },
    { header: 'Type', key: 'error_type' },
    { header: 'Count', accessor: (g) => g.total_count.toString(), color: (v) => parseInt(v, 10) > 100 ? colors.error(v) : v },
    { header: 'Status', key: 'status', color: (v) => statusBadge(v === 'resolved' ? 'success' : v === 'ignored' ? 'inactive' : 'error') },
    { header: 'Assignee', accessor: (g) => g.assignee?.name ?? g.assigned_to ?? '-' },
    { header: 'Last Seen', accessor: (g) => formatRelativeTime(g.last_seen) },
  ]

  printTable(groups, columns, { style: 'minimal' })

  if (pagination && pagination.total_pages > 1) {
    info(`Page ${pagination.page} of ${pagination.total_pages} (${pagination.total_count} total)`)
  }
  newline()
}

async function assignErrorGroupAction(options: AssignOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  const groupId = parseInt(options.groupId, 10)
  if (isNaN(projectId) || isNaN(groupId)) {
    failure('Invalid project or group ID')
    return
  }
  let body: { user_id?: number; team_id?: number }
  try {
    const me = options.me ? await currentUserId() : undefined
    body = buildAssigneeBody(options, me)
  } catch (e) {
    failure(e instanceof Error ? e.message : String(e))
    return
  }

  const result = await withSpinner('Assigning error group...', async () => {
    const { data, error } = await setErrorGroupAssignee({
      client,
      path: { project_id: projectId, group_id: groupId },
      body,
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }
  if (!result.assignee) {
    success(`Error group #${groupId} is unassigned`)
  } else {
    success(`Error group #${groupId} assigned to ${result.assignee.name} (${result.assignee.type} ${result.assignee.id})`)
  }
  if (!result.changed) {
    info('Nothing changed: it already had that assignee')
  }
}

/** The signed-in user's id, for `--me`. */
async function currentUserId(): Promise<number | undefined> {
  const { data } = await getCurrentUser({ client })
  return typeof data?.id === 'number' ? data.id : undefined
}

async function showErrorGroup(options: ShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  const groupId = parseInt(options.groupId, 10)
  if (isNaN(projectId) || isNaN(groupId)) {
    failure('Invalid project or group ID')
    return
  }

  const group = await withSpinner('Fetching error group...', async () => {
    const { data, error } = await getErrorGroup({
      client,
      path: { project_id: projectId, group_id: groupId },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Error group ${options.groupId} not found`)
    }
    return data
  })

  if (options.json) {
    json(group)
    return
  }

  newline()
  header(`${icons.info} Error Group ${groupLabel(group)}`)
  keyValue('ID', group.id.toString())
  if (group.short_id) {
    keyValue('Short ID', group.short_id)
  }
  keyValue('Title', group.title)
  keyValue('Type', group.error_type)
  keyValue('Status', statusBadge(group.status === 'resolved' ? 'success' : group.status === 'ignored' ? 'inactive' : 'error'))
  keyValue('Total Count', group.total_count.toString())
  keyValue('Project ID', group.project_id.toString())

  if (group.message_template) {
    keyValue('Message', group.message_template)
  }
  if (group.assignee) {
    keyValue('Assigned To', `${group.assignee.name} (${group.assignee.type} ${group.assignee.id})`)
  } else if (group.assigned_to) {
    keyValue('Assigned To', group.assigned_to)
  }
  if (group.environment_id !== null && group.environment_id !== undefined) {
    keyValue('Environment ID', group.environment_id.toString())
  }
  if (group.deployment_id !== null && group.deployment_id !== undefined) {
    keyValue('Deployment ID', group.deployment_id.toString())
  }

  keyValue('First Seen', formatRelativeTime(group.first_seen))
  keyValue('Last Seen', formatRelativeTime(group.last_seen))
  keyValue('Created', new Date(group.created_at).toLocaleString())
  keyValue('Updated', new Date(group.updated_at).toLocaleString())
  newline()
}

async function updateErrorGroupAction(options: UpdateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  const groupId = parseInt(options.groupId, 10)
  if (isNaN(projectId) || isNaN(groupId)) {
    failure('Invalid project or group ID')
    return
  }

  if (!ERROR_STATUSES.includes(options.status)) {
    failure(`Invalid status: ${options.status}. Available: ${ERROR_STATUSES.join(', ')}`)
    return
  }
  let ignore: IgnoreConditionsBody | undefined
  try {
    ignore = buildIgnoreConditions(options)
  } catch (e) {
    failure(e instanceof Error ? e.message : String(e))
    return
  }
  if (ignore && options.status !== 'ignored') {
    failure('The --ignore-* flags go with --status ignored')
    return
  }
  let release: ReturnType<typeof releaseResolution>
  try {
    release = releaseResolution(options, options.status === 'resolved')
  } catch (e) {
    failure(e instanceof Error ? e.message : String(e))
    return
  }

  await withSpinner('Updating error group...', async () => {
    const { error } = await updateErrorGroup({
      client,
      path: { project_id: projectId, group_id: groupId },
      body: {
        status: options.status,
        assigned_to: options.assignedTo ?? undefined,
        ignore,
        ...release,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`Error group #${groupId} updated`)
  info(`Status: ${options.status}`)
  if (options.assignedTo) {
    info(`Assigned to: ${options.assignedTo}`)
  }
}

async function bulkUpdateErrorGroupsAction(options: BulkOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }
  if (!BULK_ERROR_ACTIONS.includes(options.action as (typeof BULK_ERROR_ACTIONS)[number])) {
    failure(`Invalid action: ${options.action}. Available: ${BULK_ERROR_ACTIONS.join(', ')}`)
    return
  }
  const hasFilter =
    options.status !== undefined ||
    options.environmentId !== undefined ||
    options.startDate !== undefined ||
    options.endDate !== undefined ||
    options.search !== undefined
  if (options.groupIds && hasFilter) {
    failure('Use either --group-ids or the filter options, not both')
    return
  }
  if (!options.groupIds && !hasFilter) {
    failure('Select groups with --group-ids, or with --status/--search/--environment-id/--start-date/--end-date')
    return
  }
  if (options.status && !ERROR_STATUSES.includes(options.status)) {
    failure(`Invalid status: ${options.status}. Available: ${ERROR_STATUSES.join(', ')}`)
    return
  }

  let ignore: IgnoreConditionsBody | undefined
  try {
    ignore = buildIgnoreConditions(options)
  } catch (e) {
    failure(e instanceof Error ? e.message : String(e))
    return
  }
  if (ignore && options.action !== 'ignore') {
    failure('The --ignore-* flags go with --action ignore')
    return
  }
  let release: ReturnType<typeof releaseResolution>
  try {
    release = releaseResolution(options, options.action === 'resolve')
  } catch (e) {
    failure(e instanceof Error ? e.message : String(e))
    return
  }

  let groupIds: number[] | undefined
  if (options.groupIds) {
    try {
      groupIds = parseGroupIds(options.groupIds)
    } catch (e) {
      failure(e instanceof Error ? e.message : String(e))
      return
    }
  }

  const result = await withSpinner('Updating error groups...', async () => {
    const { data, error } = await bulkUpdateErrorGroups({
      client,
      path: { project_id: projectId },
      body: groupIds
        ? {
            action: options.action as (typeof BULK_ERROR_ACTIONS)[number],
            group_ids: groupIds,
            ignore,
            ...release,
          }
        : {
            action: options.action as (typeof BULK_ERROR_ACTIONS)[number],
            ignore,
            ...release,
            filter: {
              status: options.status,
              environment_id: options.environmentId
                ? parseInt(options.environmentId, 10)
                : undefined,
              start_date: options.startDate,
              end_date: options.endDate,
              search: options.search,
            },
          },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }

  success(`${result.updated} error group${result.updated === 1 ? '' : 's'} ${options.action}d`)
  if (result.skipped > 0) {
    info(`Already in that state: ${result.skipped}`)
  }
  if (result.remaining > 0) {
    info(`Matching groups left for another request: ${result.remaining}`)
  }
}

async function mergeErrorGroupsAction(options: MergeOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  const groupId = parseInt(options.groupId, 10)
  if (isNaN(projectId) || isNaN(groupId)) {
    failure('Invalid project or group ID')
    return
  }
  let sourceGroupIds: number[]
  try {
    sourceGroupIds = parseGroupIds(options.sourceGroupIds)
  } catch (e) {
    failure(e instanceof Error ? e.message : String(e))
    return
  }
  if (sourceGroupIds.includes(groupId)) {
    failure(`Group ${groupId} survives the merge; do not list it in --source-group-ids`)
    return
  }

  const result = await withSpinner('Merging error groups...', async () => {
    const { data, error } = await mergeErrorGroups({
      client,
      path: { project_id: projectId, group_id: groupId },
      body: { source_group_ids: sourceGroupIds },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }
  success(`${result.merged_group_ids.length} error group${result.merged_group_ids.length === 1 ? '' : 's'} merged into #${result.target_group_id}`)
  info(`Fingerprints now routing to #${result.target_group_id}: ${result.moved_fingerprints}`)
  info(`Events accounted for by #${result.target_group_id}: ${result.total_count}`)
}

async function unmergeErrorGroupAction(options: UnmergeOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  const groupId = parseInt(options.groupId, 10)
  if (isNaN(projectId) || isNaN(groupId)) {
    failure('Invalid project or group ID')
    return
  }

  const result = await withSpinner('Unmerging error group...', async () => {
    const { data, error } = await unmergeErrorGroup({
      client,
      path: { project_id: projectId, group_id: groupId },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }
  success(`Error group #${result.group_id} taken out of #${result.target_group_id}`)
  info(`Fingerprints moved back: ${result.moved_fingerprints}`)
}

async function splitErrorGroupAction(options: SplitOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  const groupId = parseInt(options.groupId, 10)
  if (isNaN(projectId) || isNaN(groupId)) {
    failure('Invalid project or group ID')
    return
  }
  const fingerprints = options.fingerprints
    .split(',')
    .map((part) => part.trim())
    .filter((part) => part.length > 0)
  if (fingerprints.length === 0) {
    failure('--fingerprints needs at least one fingerprint hash')
    return
  }

  const result = await withSpinner('Splitting error group...', async () => {
    const { data, error } = await splitErrorGroup({
      client,
      path: { project_id: projectId, group_id: groupId },
      body: { fingerprints, title: options.title },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }
  success(`${result.moved_fingerprints} fingerprint${result.moved_fingerprints === 1 ? '' : 's'} split into #${result.new_group_id}`)
  info('Stored events stay in the original group; future events land in the new one')
}

async function listErrorGroupFingerprintsAction(options: FingerprintsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  const groupId = parseInt(options.groupId, 10)
  if (isNaN(projectId) || isNaN(groupId)) {
    failure('Invalid project or group ID')
    return
  }

  const result = await withSpinner('Loading fingerprints...', async () => {
    const { data, error } = await listErrorGroupFingerprints({
      client,
      path: { project_id: projectId, group_id: groupId },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }
  header(`Fingerprints of error group #${result.group_id}`)
  printTable(result.fingerprints, [
    { header: 'Fingerprint', accessor: (row) => row.fingerprint_hash },
    {
      header: 'Merged from',
      accessor: (row) =>
        row.merged_from_group_id ? `#${row.merged_from_group_id}` : '-',
    },
  ])
  if (result.merged_group_ids.length > 0) {
    info(`Groups merged into this one: ${result.merged_group_ids.map((id) => `#${id}`).join(', ')}`)
  }
}

const EVENTS_TAG_FILTER = fieldFlags<NonNullable<ListErrorEventsData['query']>>(
  {
    tag_key: { kind: 'string', help: 'Only events with this tag (with --tag-value)' },
    tag_value: { kind: 'string', help: 'The value --tag-key must have' },
  },
  'query',
)

async function listErrorEventsAction(options: EventsListOptions): Promise<void> {
  const tags = await EVENTS_TAG_FILTER.read(options)
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  const groupId = parseInt(options.groupId, 10)
  if (isNaN(projectId) || isNaN(groupId)) {
    failure('Invalid project or group ID')
    return
  }

  const result = await withSpinner('Fetching error events...', async () => {
    const { data, error } = await listErrorEvents({
      client,
      path: { project_id: projectId, group_id: groupId },
      query: {
        page: options.page ? parseInt(options.page, 10) : undefined,
        page_size: options.pageSize ? parseInt(options.pageSize, 10) : undefined,
        ...tags,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  const events = result?.data ?? []
  const pagination = result?.pagination

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.info} Error Events for Group #${groupId} (${pagination?.total_count ?? events.length})`)

  if (events.length === 0) {
    info('No error events found')
    newline()
    return
  }

  const columns: TableColumn<ErrorEventResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Source', accessor: (e) => e.source ?? '-' },
    { header: 'Timestamp', accessor: (e) => formatRelativeTime(e.timestamp) },
    { header: 'Created', accessor: (e) => formatRelativeTime(e.created_at) },
  ]

  printTable(events, columns, { style: 'minimal' })

  if (pagination && pagination.total_pages > 1) {
    info(`Page ${pagination.page} of ${pagination.total_pages} (${pagination.total_count} total)`)
  }
  newline()
}

async function showErrorEvent(options: EventShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }
  let lookup: EventLookup
  try {
    lookup = parseEventLookup(options.eventId, options.groupId)
  } catch (e) {
    failure(e instanceof Error ? e.message : String(e))
    return
  }

  const { event, group } = await withSpinner('Fetching error event...', async () => {
    if (lookup.kind === 'sdk') {
      const { data, error } = await getErrorEventBySdkId({
        client,
        path: { project_id: projectId, event_id: lookup.sdkEventId },
      })
      if (error || !data) {
        throw new Error(getErrorMessage(error) ?? `No event with SDK event ID ${lookup.sdkEventId}`)
      }
      return { event: data.event, group: data.group as ErrorGroupResponse | undefined }
    }
    const { data, error } = await getErrorEvent({
      client,
      path: { project_id: projectId, group_id: lookup.groupId, event_id: lookup.eventId },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Error event ${options.eventId} not found`)
    }
    return { event: data, group: undefined as ErrorGroupResponse | undefined }
  })

  if (options.json) {
    json(group ? { event, group } : event)
    return
  }

  newline()
  header(`${icons.info} Error Event #${event.id}`)
  keyValue('Group ID', event.error_group_id.toString())
  if (group) {
    keyValue('Group', `${groupLabel(group)} ${group.title}`)
  }
  keyValue('Source', event.source ?? '-')
  keyValue('Timestamp', new Date(event.timestamp).toLocaleString())
  keyValue('Created', new Date(event.created_at).toLocaleString())

  if (event.data) {
    newline()
    header('Event Data')
    try {
      const dataStr = typeof event.data === 'string' ? event.data : JSON.stringify(event.data, null, 2)
      console.log(dataStr)
    } catch {
      console.log(String(event.data))
    }
  }
  newline()
}

async function getErrorStatsAction(options: StatsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const stats = await withSpinner('Fetching error statistics...', async () => {
    const { data, error } = await getErrorStats({
      client,
      path: { project_id: projectId },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? 'Failed to get error statistics')
    }
    return data
  })

  if (options.json) {
    json(stats)
    return
  }

  newline()
  header(`${icons.info} Error Statistics for ${projectLabel({ projectId, projectName: options.projectName })}`)
  keyValue('Total Groups', stats.total_groups.toString())
  keyValue('Unresolved', colors.error(stats.unresolved_groups.toString()))
  keyValue('Resolved', colors.success(stats.resolved_groups.toString()))
  keyValue('Ignored', colors.muted(stats.ignored_groups.toString()))
  newline()
}

async function getErrorTimelineAction(options: TimelineOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const days = parseInt(options.days || '7', 10)
  const endTime = new Date()
  const startTime = new Date()
  startTime.setDate(startTime.getDate() - days)

  const environmentId = options.environmentId ? parseInt(options.environmentId, 10) : undefined

  const timeSeries = await withSpinner('Fetching error timeline...', async () => {
    const { data, error } = await getErrorTimeSeries({
      client,
      path: { project_id: projectId },
      query: {
        start_time: startTime.toISOString(),
        end_time: endTime.toISOString(),
        bucket: options.bucket,
        ...(environmentId && { environment_id: environmentId }),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(timeSeries)
    return
  }

  newline()
  header(`${icons.info} Error Timeline (Last ${days} days, bucket: ${options.bucket || '1h'})`)

  if (timeSeries.length === 0) {
    info('No error data available for this period')
    newline()
    return
  }

  const columns: TableColumn<ErrorTimeSeriesDataResponse>[] = [
    { header: 'Timestamp', accessor: (e) => new Date(e.timestamp).toLocaleString() },
    { header: 'Errors', accessor: (e) => e.count.toString(), color: (v) => parseInt(v, 10) > 0 ? colors.error(v) : colors.muted(v) },
  ]

  printTable(timeSeries, columns, { style: 'minimal' })
  newline()
}

async function uploadSourceMap(options: SourceMapUploadOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const resolvedPath = resolve(options.file)
  if (!existsSync(resolvedPath)) {
    failure(`File does not exist: ${resolvedPath}`)
    return
  }

  const filename = basename(resolvedPath)
  startSpinner(`Uploading source map: ${filename}...`)

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()
  const uploadUrl = `${apiUrl}/projects/${projectId}/releases/${encodeURIComponent(options.release)}/source-maps`

  try {
    const sourceMap = await openFile(resolvedPath)
    if (!sourceMap) throw new Error(`Not a file: ${resolvedPath}`)

    const response = await fetch(uploadUrl, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${apiKey}`,
      },
      body: fileForm(sourceMap, filename, 'application/json', {
        ...(options.filePath && { file_path: options.filePath }),
        ...(options.dist && { dist: options.dist }),
      }),
    })

    if (!response.ok) {
      const errorText = await response.text()
      failSpinner(`Upload failed: ${response.status}`)
      failure(errorText)
      return
    }

    const result = (await response.json()) as SourceMapResponse
    succeedSpinner(`Source map uploaded (id=${result.id})`)

    newline()
    keyValue('ID', result.id.toString())
    keyValue('Release', result.release)
    keyValue('File Path', result.file_path)
    keyValue('Size', formatBytes(result.size_bytes))
    if (result.dist) keyValue('Dist', result.dist)
    newline()
  } catch (err) {
    failSpinner('Upload failed')
    if (isUnreadable(err)) throw new Error(`${resolvedPath} changed or could no longer be read while it was uploaded; upload it again`, { cause: err })
    throw err
  }
}

/** POST a single raw source file to the native source-files endpoint. */
async function postSourceFile(
  apiUrl: string,
  apiKey: string,
  projectId: number,
  release: string,
  content: Uint8Array,
  filePath: string
): Promise<
  { ok: true; result: SourceFileResponse } | { ok: false; status: number; text: string }
> {
  // api-coverage: POST /projects/{project_id}/releases/{release}/source-files
  const url = `${apiUrl}/projects/${projectId}/releases/${encodeURIComponent(release)}/source-files`
  const formData = new FormData()
  // Copy into a fresh ArrayBuffer-backed view so it satisfies BlobPart.
  formData.append('file', new Blob([new Uint8Array(content)], { type: 'text/plain' }), basename(filePath))
  formData.append('file_path', filePath)

  const response = await fetch(url, {
    method: 'POST',
    headers: { Authorization: `Bearer ${apiKey}` },
    body: formData,
  })
  if (!response.ok) {
    return { ok: false, status: response.status, text: await response.text() }
  }
  return { ok: true, result: (await response.json()) as SourceFileResponse }
}

async function uploadSourceFileAction(options: SourceFileUploadOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }
  if (!options.file && !options.dir) {
    failure('Provide --file <path> for a single file, or --dir <root> to upload a tree')
    return
  }
  if (options.file && options.dir) {
    failure('Use either --file or --dir, not both')
    return
  }

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()
  if (!apiKey) {
    failure('Not authenticated — run `temps auth login` first')
    return
  }

  // Single-file mode.
  if (options.file) {
    const resolvedPath = resolve(options.file)
    if (!existsSync(resolvedPath)) {
      failure(`File does not exist: ${resolvedPath}`)
      return
    }
    const filePath = options.filePath ?? basename(resolvedPath)
    startSpinner(`Uploading source file: ${filePath}...`)
    try {
      const data = await readFile(resolvedPath)
      const res = await postSourceFile(
        apiUrl,
        apiKey,
        projectId,
        options.release,
        new Uint8Array(data.buffer, data.byteOffset, data.byteLength),
        filePath
      )
      if (!res.ok) {
        failSpinner(`Upload failed: ${res.status}`)
        failure(res.text)
        return
      }
      succeedSpinner(`Source file uploaded (id=${res.result.id})`)
      newline()
      keyValue('Release', res.result.release)
      keyValue('File Path', res.result.file_path)
      keyValue('Size', formatBytes(res.result.size_bytes))
      newline()
    } catch (err) {
      failSpinner('Upload failed')
      throw err
    }
    return
  }

  // Directory mode: upload every matching file, keyed by its path relative to
  // the root — which is exactly how a `-trimpath` Go binary (and most native
  // SDKs) report frame filenames.
  const root = resolve(options.dir as string)
  if (!existsSync(root) || !statSync(root).isDirectory()) {
    failure(`Directory does not exist: ${root}`)
    return
  }
  const exts = parseSourceFileExtensions(options.ext)

  const entries = (await readdir(root, { recursive: true })) as string[]
  const relPaths = entries.filter((rel) => {
    if (!matchesSourceFileFilter(rel, exts)) return false
    // Recursive readdir returns directories too; keep only real files.
    try {
      return statSync(join(root, rel)).isFile()
    } catch {
      return false
    }
  })

  if (relPaths.length === 0) {
    failure(`No matching source files under ${root} (extensions: ${[...exts].join(', ')})`)
    return
  }

  startSpinner(`Uploading ${relPaths.length} source file(s) for release "${options.release}"...`)
  let uploaded = 0
  const failures: string[] = []
  for (const rel of relPaths) {
    try {
      const data = await readFile(join(root, rel))
      const res = await postSourceFile(
        apiUrl,
        apiKey,
        projectId,
        options.release,
        new Uint8Array(data.buffer, data.byteOffset, data.byteLength),
        rel
      )
      if (res.ok) uploaded++
      else failures.push(`${rel}: ${res.status} ${res.text}`)
    } catch (err) {
      failures.push(`${rel}: ${getErrorMessage(err)}`)
    }
  }

  if (failures.length > 0) {
    failSpinner(`Uploaded ${uploaded}/${relPaths.length}; ${failures.length} failed`)
    for (const f of failures.slice(0, 10)) warning(f)
  } else {
    succeedSpinner(`Uploaded ${uploaded} source file(s) for release "${options.release}"`)
  }
  newline()
}

async function listSourceFilesAction(options: SourceFileListOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()
  // api-coverage: GET /projects/{project_id}/releases/{release}/source-files
  const url = `${apiUrl}/projects/${projectId}/releases/${encodeURIComponent(options.release)}/source-files`

  const result = await withSpinner('Fetching source files...', async () => {
    const response = await fetch(url, {
      headers: { Authorization: `Bearer ${apiKey}` },
    })
    if (!response.ok) {
      const errorText = await response.text()
      throw new Error(`Request failed (${response.status}): ${errorText}`)
    }
    return response.json() as Promise<SourceFileListResponse>
  })

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.info} Source Files for Release "${options.release}" (${result.total})`)

  if (result.source_files.length === 0) {
    info('No source files found for this release')
    newline()
    return
  }

  const columns: TableColumn<SourceFileResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'File Path', key: 'file_path' },
    { header: 'Size', accessor: (m) => formatBytes(m.size_bytes) },
    { header: 'Uploaded', accessor: (m) => formatRelativeTime(m.created_at) },
  ]
  printTable(result.source_files, columns, { style: 'minimal' })
  newline()
}

async function deleteSourceFilesAction(options: SourceFileDeleteOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()
  // api-coverage: DELETE /projects/{project_id}/releases/{release}/source-files
  const url = `${apiUrl}/projects/${projectId}/releases/${encodeURIComponent(options.release)}/source-files`

  const result = await withSpinner('Deleting source files...', async () => {
    const response = await fetch(url, {
      method: 'DELETE',
      headers: { Authorization: `Bearer ${apiKey}` },
    })
    if (!response.ok) {
      const errorText = await response.text()
      throw new Error(`Request failed (${response.status}): ${errorText}`)
    }
    return response.json() as Promise<{ deleted: number }>
  })

  success(`Deleted ${result.deleted} source file(s) for release "${options.release}"`)
  newline()
}

async function listSourceMaps(options: SourceMapListOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()
  const url = `${apiUrl}/projects/${projectId}/releases/${encodeURIComponent(options.release)}/source-maps`

  const result = await withSpinner('Fetching source maps...', async () => {
    const response = await fetch(url, {
      headers: { Authorization: `Bearer ${apiKey}` },
    })
    if (!response.ok) {
      const errorText = await response.text()
      throw new Error(`Request failed (${response.status}): ${errorText}`)
    }
    return response.json() as Promise<SourceMapListResponse>
  })

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.info} Source Maps for Release "${options.release}" (${result.total})`)

  if (result.source_maps.length === 0) {
    info('No source maps found for this release')
    newline()
    return
  }

  const columns: TableColumn<SourceMapResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'File Path', key: 'file_path' },
    { header: 'Dist', accessor: (m) => m.dist ?? '-' },
    { header: 'Size', accessor: (m) => formatBytes(m.size_bytes) },
    { header: 'Uploaded', accessor: (m) => formatRelativeTime(m.created_at) },
  ]

  printTable(result.source_maps, columns, { style: 'minimal' })
  newline()
}

async function listSourceMapReleases(options: SourceMapReleasesOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()
  // api-coverage: GET /projects/{project_id}/source-map-releases
  const url = `${apiUrl}/projects/${projectId}/source-map-releases`

  const result = await withSpinner('Fetching releases...', async () => {
    const response = await fetch(url, {
      headers: { Authorization: `Bearer ${apiKey}` },
    })
    if (!response.ok) {
      const errorText = await response.text()
      throw new Error(`Request failed (${response.status}): ${errorText}`)
    }
    return response.json() as Promise<ReleaseListResponse>
  })

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.info} Releases with Source Maps for ${projectLabel({ projectId, projectName: options.projectName })}`)

  if (result.releases.length === 0) {
    info('No releases with source maps found')
    newline()
    return
  }

  for (const release of result.releases) {
    info(`  ${colors.bold(release)}`)
  }
  newline()
}

async function deleteReleaseSourceMaps(options: SourceMapDeleteReleaseOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()
  const url = `${apiUrl}/projects/${projectId}/releases/${encodeURIComponent(options.release)}/source-maps`

  const result = await withSpinner(`Deleting source maps for release "${options.release}"...`, async () => {
    const response = await fetch(url, {
      method: 'DELETE',
      headers: { Authorization: `Bearer ${apiKey}` },
    })
    if (!response.ok) {
      const errorText = await response.text()
      throw new Error(`Request failed (${response.status}): ${errorText}`)
    }
    return response.json() as Promise<DeleteResponse>
  })

  success(`Deleted ${result.deleted} source map(s) for release "${options.release}"`)
}

async function deleteSourceMap(options: SourceMapDeleteOneOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  const sourceMapId = parseInt(options.sourceMapId, 10)
  if (isNaN(projectId) || isNaN(sourceMapId)) {
    failure('Invalid project ID or source map ID')
    return
  }

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()
  const url = `${apiUrl}/projects/${projectId}/source-maps/${sourceMapId}`

  await withSpinner(`Deleting source map #${sourceMapId}...`, async () => {
    const response = await fetch(url, {
      method: 'DELETE',
      headers: { Authorization: `Bearer ${apiKey}` },
    })
    if (!response.ok && response.status !== 204) {
      const errorText = await response.text()
      throw new Error(`Request failed (${response.status}): ${errorText}`)
    }
  })

  success(`Source map #${sourceMapId} deleted`)
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`
}

/** Normalize a `--ext` CSV (or fall back to defaults) into a lookup set of bare, lowercased extensions. */
export function parseSourceFileExtensions(extCsv: string | undefined): Set<string> {
  return new Set(
    (extCsv ? extCsv.split(',') : DEFAULT_SOURCE_EXTS)
      .map((e) => e.trim().replace(/^\./, '').toLowerCase())
      .filter(Boolean)
  )
}

/** Whether a `--dir`-relative path should be uploaded: right extension, and not under a skipped directory at any depth. */
export function matchesSourceFileFilter(rel: string, exts: Set<string>): boolean {
  if (rel.split(/[/\\]/).some((seg) => SKIP_DIRS.has(seg))) return false
  const ext = rel.split('.').pop()?.toLowerCase() ?? ''
  return exts.has(ext)
}

async function getErrorDashboardAction(options: DashboardOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const days = parseInt(options.days || '7', 10)
  const endTime = new Date()
  const startTime = new Date()
  startTime.setDate(startTime.getDate() - days)

  const dashboard = await withSpinner('Fetching dashboard statistics...', async () => {
    const { data, error } = await getErrorDashboardStats({
      client,
      path: { project_id: projectId },
      query: {
        start_time: startTime.toISOString(),
        end_time: endTime.toISOString(),
        compare_to_previous: options.compare ?? null,
      },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? 'Failed to get dashboard statistics')
    }
    return data
  })

  if (options.json) {
    json(dashboard)
    return
  }

  newline()
  header(`${icons.info} Error Dashboard for ${projectLabel({ projectId, projectName: options.projectName })} (Last ${days} days)`)
  keyValue('Period', `${new Date(dashboard.start_time).toLocaleDateString()} - ${new Date(dashboard.end_time).toLocaleDateString()}`)
  keyValue('Total Errors', dashboard.total_errors.toString())
  keyValue('Error Groups', dashboard.error_groups.toString())

  if (options.compare) {
    newline()
    header('Comparison to Previous Period')
    keyValue('Previous Period Errors', dashboard.total_errors_previous_period.toString())
    keyValue('Previous Period Groups', dashboard.error_groups_previous_period.toString())

    const changePercent = dashboard.total_errors_change_percent
    const changeStr = changePercent >= 0 ? `+${changePercent.toFixed(1)}%` : `${changePercent.toFixed(1)}%`
    const changeColor = changePercent > 0 ? colors.error : changePercent < 0 ? colors.success : colors.muted
    keyValue('Change', changeColor(changeStr))

    if (dashboard.comparison_start_time && dashboard.comparison_end_time) {
      keyValue('Comparison Period', `${new Date(dashboard.comparison_start_time).toLocaleDateString()} - ${new Date(dashboard.comparison_end_time).toLocaleDateString()}`)
    }
  }
  newline()
}
