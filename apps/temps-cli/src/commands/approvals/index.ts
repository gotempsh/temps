// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  cancelApprovalRequest,
  getApprovalRequest,
  getApprovalSettings,
  getApprovalsStatus,
  listApprovalRequests,
  updateApprovalSettings,
} from '../../api/sdk.gen.js'
import type {
  ApprovalListStatus,
  ApprovalPersonResponse,
  ApprovalRequestResponse,
  ApprovalSettingsResponse,
  UpdateApprovalSettingsRequest,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, type TableColumn } from '../../ui/table.js'
import {
  colors,
  formatRelativeTime,
  header,
  icons,
  info,
  json,
  keyValue,
  newline,
  success,
} from '../../ui/output.js'

interface ListOptions {
  status?: string
  projectId?: string
  page?: string
  pageSize?: string
  json?: boolean
}

interface IdOptions {
  id: string
  json?: boolean
}

interface JsonOptions {
  json?: boolean
}

interface SettingsSetOptions {
  enabled?: string
  approverMfaMinAgeHours?: string
  requestTtlHours?: string
  json?: boolean
}

const LIST_STATUSES: readonly ApprovalListStatus[] = ['pending', 'decided', 'all']

/**
 * Second-person approvals (ADR-136). Approving and rejecting need a browser
 * session with a second factor, so they are done in the console; from here
 * a request can be followed and the requester can cancel it.
 */
export function registerApprovalsCommands(program: Command): void {
  const approvals = program
    .command('approvals')
    .description('Changes waiting for a second person, and the approval settings')

  approvals
    .command('status')
    .description('Whether approvals are on, and what waits')
    .option('--json', 'Output in JSON format')
    .action(statusAction)

  approvals
    .command('list')
    .alias('ls')
    .description('List approval requests, newest first')
    .option('--status <status>', 'pending, decided or all', 'pending')
    .option('--project-id <id>', 'Only requests about this project')
    .option('--page <n>', 'Page number', '1')
    .option('--page-size <n>', 'Requests per page (at most 100)', '20')
    .option('--json', 'Output in JSON format')
    .action(listAction)

  approvals
    .command('show')
    .description('Show one approval request')
    .requiredOption('--id <id>', 'Approval request ID')
    .option('--json', 'Output in JSON format')
    .action(showAction)

  approvals
    .command('cancel')
    .description('Cancel a request you made that is still waiting')
    .requiredOption('--id <id>', 'Approval request ID')
    .option('--json', 'Output in JSON format')
    .action(cancelAction)

  const settings = approvals
    .command('settings')
    .description('Show the approval settings')
    .option('--json', 'Output in JSON format')
    .action(settingsShowAction)

  settings
    .command('set')
    .description(
      'Change the approval settings; while approvals are on, the change itself waits for approval',
    )
    .option('--enabled <bool>', 'true or false')
    .option('--approver-mfa-min-age-hours <n>', 'How long an approver must have had a second factor and the administrator role')
    .option('--request-ttl-hours <n>', 'How long a request waits before it expires')
    .option('--json', 'Output in JSON format')
    .action(settingsSetAction)
}

// ============================================================================
// Helpers
// ============================================================================

/**
 * What the caller can do about a request, in the console. A request whose
 * credential was revoked, or that a workload's own token asked for, can be
 * rejected but not approved.
 */
export function decisionHint(request: {
  can_decide: boolean
  can_approve: boolean
}): string | undefined {
  if (!request.can_decide) return undefined
  return request.can_approve
    ? 'Approve or reject it in the console: Settings → Approvals'
    : 'It cannot be approved (the credential that asked no longer stands); reject it in the console: Settings → Approvals'
}

/**
 * Every field the held request sets, which the server lists only for someone
 * who can decide it. Secrets keep their name and hide their value.
 */
export function requestFieldLines(
  request: Pick<ApprovalRequestResponse, 'request_fields'>,
): Array<[string, string]> {
  return (request.request_fields ?? []).map((field) => [
    field.name,
    field.masked ? `${field.value} (secret, hidden)` : field.value,
  ])
}

/** A positive whole number from a flag, or an error naming the flag. */
export function parsePositiveInt(value: string, flag: string): number {
  const parsed = Number(value)
  if (!Number.isInteger(parsed) || parsed < 1) {
    throw new Error(`${flag} must be a whole number of at least 1, got '${value}'`)
  }
  return parsed
}

/**
 * A whole number of zero or more from a flag, or an error naming the flag.
 * The enrolment age may be zero: the server accepts it.
 */
export function parseNonNegativeInt(value: string, flag: string): number {
  const parsed = Number(value)
  if (value.trim() === '' || !Number.isInteger(parsed) || parsed < 0) {
    throw new Error(`${flag} must be a whole number of 0 or more, got '${value}'`)
  }
  return parsed
}

/** The list filter from `--status`, or an error listing the accepted values. */
export function parseListStatus(value: string): ApprovalListStatus {
  const status = LIST_STATUSES.find((candidate) => candidate === value)
  if (!status) {
    throw new Error(`--status must be one of ${LIST_STATUSES.join(', ')}, got '${value}'`)
  }
  return status
}

/** `true`/`false` from a flag, or an error naming the flag. */
export function parseBool(value: string, flag: string): boolean {
  if (value === 'true') return true
  if (value === 'false') return false
  throw new Error(`${flag} must be true or false, got '${value}'`)
}

/**
 * The settings to send: the stored ones with only the flags given changed,
 * since the server takes the whole record. Nothing given is an error, so a
 * bare `settings set` never re-saves (and, while on, never holds) a no-op.
 */
export function settingsUpdate(
  current: ApprovalSettingsResponse,
  options: SettingsSetOptions,
): UpdateApprovalSettingsRequest {
  if (
    options.enabled === undefined &&
    options.approverMfaMinAgeHours === undefined &&
    options.requestTtlHours === undefined
  ) {
    throw new Error(
      'Nothing to change: pass --enabled, --approver-mfa-min-age-hours or --request-ttl-hours',
    )
  }
  return {
    enabled:
      options.enabled === undefined ? current.enabled : parseBool(options.enabled, '--enabled'),
    approver_mfa_min_age_hours:
      options.approverMfaMinAgeHours === undefined
        ? current.approver_mfa_min_age_hours
        : parseNonNegativeInt(options.approverMfaMinAgeHours, '--approver-mfa-min-age-hours'),
    request_ttl_hours:
      options.requestTtlHours === undefined
        ? current.request_ttl_hours
        : parsePositiveInt(options.requestTtlHours, '--request-ttl-hours'),
  }
}

/** A person as shown in a table: name, falling back to email. */
export function formatPerson(person: ApprovalPersonResponse | null | undefined): string {
  return person ? person.name || person.email : '-'
}

// ============================================================================
// Commands
// ============================================================================

async function statusAction(options: JsonOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const status = await withSpinner('Fetching approvals status...', async () => {
    const { data, error } = await getApprovalsStatus({ client })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })

  if (options.json) {
    json(status)
    return
  }

  newline()
  header(`${icons.info} Approvals`)
  keyValue('On', status.configured ? 'yes' : 'no')
  if (status.reason) keyValue('Why not', status.reason)
  keyValue('Waiting for my decision', status.awaiting_my_decision)
  keyValue('My requests waiting', status.my_pending)
  keyValue('I can decide', status.can_decide ? 'yes, in the console' : 'no')
  newline()
}

async function listAction(options: ListOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const query = {
    status: parseListStatus(options.status ?? 'pending'),
    project_id: options.projectId
      ? parsePositiveInt(options.projectId, '--project-id')
      : undefined,
    page: parsePositiveInt(options.page ?? '1', '--page'),
    page_size: parsePositiveInt(options.pageSize ?? '20', '--page-size'),
  }

  const page = await withSpinner('Fetching approval requests...', async () => {
    const { data, error } = await listApprovalRequests({ client, query })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })

  if (options.json) {
    json(page)
    return
  }

  newline()
  header(`${icons.info} Approval requests (${page.total})`)
  if (page.items.length === 0) {
    info('No requests')
    newline()
    return
  }

  const columns: TableColumn<ApprovalRequestResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Change', key: 'summary', color: (v) => colors.bold(v) },
    { header: 'Status', key: 'status' },
    { header: 'Requested by', accessor: (r) => formatPerson(r.requested_by) },
    { header: 'Asked', accessor: (r) => formatRelativeTime(new Date(r.created_at)) },
  ]
  printTable(page.items, columns, { style: 'minimal' })
  if (page.total_pages > 1) info(`Page ${page.page} of ${page.total_pages}`)
  newline()
}

async function showAction(options: IdOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const id = parsePositiveInt(options.id, '--id')

  const request = await withSpinner('Fetching approval request...', async () => {
    const { data, error } = await getApprovalRequest({ client, path: { id } })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })

  if (options.json) {
    json(request)
    return
  }
  printRequest(request)
}

async function cancelAction(options: IdOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const id = parsePositiveInt(options.id, '--id')

  const request = await withSpinner('Cancelling approval request...', async () => {
    const { data, error } = await cancelApprovalRequest({ client, path: { id } })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })

  if (options.json) {
    json(request)
    return
  }
  success(`Cancelled request #${request.id}: ${request.summary}`)
}

async function settingsShowAction(options: JsonOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const settings = await fetchSettings()
  if (options.json) {
    json(settings)
    return
  }

  newline()
  header(`${icons.info} Approval settings`)
  keyValue('On', settings.enabled ? 'yes' : 'no')
  keyValue('Approver second factor at least', `${settings.approver_mfa_min_age_hours}h old`)
  keyValue('Requests expire after', `${settings.request_ttl_hours}h`)
  keyValue('Other people who could approve', settings.other_eligible_approvers)
  newline()
}

/**
 * `settings` and `settings set` both take `--json`, and the parent keeps the
 * flag wherever it is written, so read it from the parent too.
 */
export function wantsJson(command: Pick<Command, 'optsWithGlobals'>): boolean {
  return command.optsWithGlobals<JsonOptions>().json === true
}

async function settingsSetAction(options: SettingsSetOptions, command: Command): Promise<void> {
  await requireAuth()
  await setupClient()

  const current = await fetchSettings()
  const body = settingsUpdate(current, options)

  const saved = await withSpinner('Saving approval settings...', async () => {
    const { data, error } = await updateApprovalSettings({ client, body })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })

  if (wantsJson(command)) {
    json(saved)
    return
  }
  // While approvals are on, the server holds the change instead and answers
  // with the request to approve, which surfaces as the error above.
  success(`Approvals are ${saved.enabled ? 'on' : 'off'}`)
}

async function fetchSettings(): Promise<ApprovalSettingsResponse> {
  return withSpinner('Fetching approval settings...', async () => {
    const { data, error } = await getApprovalSettings({ client })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
}

function printRequest(request: ApprovalRequestResponse): void {
  newline()
  header(`${icons.info} Approval request #${request.id}`)
  keyValue('Change', colors.bold(request.summary))
  keyValue('Action', request.action)
  keyValue('Status', request.status)
  keyValue('Requested by', formatPerson(request.requested_by))
  keyValue('Credential', request.requester_kind)
  keyValue('Asked', new Date(request.created_at).toLocaleString())
  if (request.status === 'pending') {
    keyValue('Expires', new Date(request.expires_at).toLocaleString())
  }
  if (request.decided_by) keyValue('Decided by', formatPerson(request.decided_by))
  if (request.decision_note) keyValue('Note', request.decision_note)
  if (request.error) keyValue('Error', request.error)
  for (const detail of request.details) {
    keyValue(detail.label, detail.value)
  }
  const fields = requestFieldLines(request)
  if (fields.length > 0) {
    newline()
    header('What the request sets')
    for (const [name, value] of fields) keyValue(name, value)
  }
  const hint = decisionHint(request)
  if (hint) info(hint)
  newline()
}
