// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps apikeys policy`: how long API keys and project tokens may live on
 * this server, and which live ones are outside that or unused.
 */
import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { client, setupClient } from '../../lib/api-client.js'
import {
  getCredentialPolicy,
  getCredentialPolicyReport,
  updateCredentialPolicy,
} from '../../api/sdk.gen.js'
import type {
  CredentialPolicy,
  ReportedCredential,
  UpdateCredentialPolicyRequest,
} from '../../api/types.gen.js'
import { ValidationError } from '../../utils/errors.js'
import { fail } from '../../lib/command-kit.js'
import { withSpinner } from '../../ui/spinner.js'
import { info, json, keyValue, newline, success } from '../../ui/output.js'
import { printTable, type TableColumn } from '../../ui/table.js'

const MAX_DAYS = 3650
const DEFAULT_PAGE_SIZE = 20

export interface PolicySetOptions {
  maxLifetime?: string
  requireExpiry?: boolean
  unusedAfter?: string
  json?: boolean
}

/** A day count, or `null` for `none`. */
function parseDays(flag: string, value: string): number | null {
  if (value.trim().toLowerCase() === 'none') return null
  const days = /^\d+$/.test(value.trim()) ? Number(value) : 0
  if (days < 1 || days > MAX_DAYS) {
    throw new ValidationError(`${flag} takes 1 to ${MAX_DAYS} days, or "none"`)
  }
  return days
}

/** Whether the flags name every limit, so nothing has to be read first. */
export function namesEveryLimit(options: PolicySetOptions): boolean {
  return options.maxLifetime !== undefined && options.requireExpiry !== undefined && options.unusedAfter !== undefined
}

/**
 * The policy to save from the flags over the current one. `current` may be
 * left out only when the flags name every limit: that is how limits the
 * server cannot read are replaced.
 */
export function buildPolicy(current: CredentialPolicy | undefined, options: PolicySetOptions): UpdateCredentialPolicyRequest {
  if (options.maxLifetime === undefined && options.requireExpiry === undefined && options.unusedAfter === undefined) {
    throw new ValidationError('Nothing to change: pass --max-lifetime, --require-expiry, --no-require-expiry or --unused-after')
  }
  if (current === undefined && !namesEveryLimit(options)) {
    throw new ValidationError(REPLACE_HINT)
  }
  return {
    max_lifetime_days:
      options.maxLifetime === undefined ? (current?.max_lifetime_days ?? null) : parseDays('--max-lifetime', options.maxLifetime),
    require_expiry: options.requireExpiry ?? current?.require_expiry ?? false,
    unused_warning_days:
      options.unusedAfter === undefined ? (current?.unused_warning_days ?? null) : parseDays('--unused-after', options.unusedAfter),
  }
}

/**
 * What to send. A change made over limits that were read names them in
 * `replaces`, so the server refuses it when someone stored other limits in
 * between instead of putting the old ones back. One that names every limit
 * read nothing and replaces whatever is stored.
 */
export function policyRequest(current: CredentialPolicy | undefined, options: PolicySetOptions): UpdateCredentialPolicyRequest {
  const policy = buildPolicy(current, options)
  return current === undefined ? policy : { ...policy, replaces: current }
}

const REPLACE_HINT =
  'To replace limits that cannot be read, name all three: --max-lifetime <days|none>, --require-expiry or --no-require-expiry, and --unused-after <days|none>'

/** The command that shows the next page of the report, with the same page size. */
export function nextPageCommand(page: number, pageSize: number): string {
  const size = pageSize === DEFAULT_PAGE_SIZE ? '' : ` --page-size ${pageSize}`
  return `temps apikeys policy report --page ${page + 1}${size}`
}

/** Why the server points a credential out. */
export function reasons(row: Pick<ReportedCredential, 'outside_policy' | 'unused' | 'expires_at'>): string {
  return [
    row.outside_policy && (row.expires_at ? 'lives too long' : 'never expires'),
    row.unused && 'unused',
  ].filter(Boolean).join(', ')
}

function printPolicy(policy: CredentialPolicy): void {
  const days = (value: number | null | undefined, none: string) => (value == null ? none : `${value} days`)
  keyValue('Longest lifetime', days(policy.max_lifetime_days, 'no limit'))
  keyValue('Expiry required', policy.require_expiry || policy.max_lifetime_days != null ? 'yes' : 'no')
  keyValue('Warn when unused for', days(policy.unused_warning_days, 'never'))
}

export function registerPolicyCommands(apikeys: Command): void {
  const policy = apikeys
    .command('policy')
    .description('How long API keys and project tokens may live on this server')

  policy
    .command('show', { isDefault: true })
    .description('Show the limits')
    .option('--json', 'Output in JSON format')
    .action(showPolicy)

  policy
    .command('set')
    .description('Change the limits (instance admin). Existing keys keep working. Naming all three limits replaces them without reading the stored ones')
    .option('--max-lifetime <days>', 'Most days a new key or token may live, or "none"')
    .option('--require-expiry', 'Refuse a new key or token that never expires')
    .option('--no-require-expiry', 'Allow them again')
    .option('--unused-after <days>', 'Point out keys not used for this many days, or "none"')
    .option('--json', 'Output in JSON format')
    .action(setPolicy)

  policy
    .command('report')
    .description('List live keys and tokens outside the limits or unused (instance admin)')
    .option('--page <n>', 'Page number', '1')
    .option('--page-size <n>', 'Rows per page (max 100)', String(DEFAULT_PAGE_SIZE))
    .option('--json', 'Output in JSON format')
    .action(reportPolicy)
}

async function readPolicy(hint?: string): Promise<CredentialPolicy> {
  const { data, error } = await getCredentialPolicy({ client })
  if (error || !data) fail(hint ? `Could not read the key limits. ${hint}` : 'Could not read the key limits', error)
  return data
}

async function showPolicy(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()
  const policy = await withSpinner('Key limits...', () => readPolicy())
  if (options.json) {
    json(policy)
    return
  }
  newline()
  printPolicy(policy)
  newline()
}

async function setPolicy(options: PolicySetOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const saved = await withSpinner('Saving key limits...', async () => {
    // Stored limits that do not parse cannot be read, so a change that names
    // every limit does not read them: it is how they are repaired.
    const current = namesEveryLimit(options) ? undefined : await readPolicy(REPLACE_HINT)
    // When the limits changed meanwhile the server says so, with both sets.
    const { data, error } = await updateCredentialPolicy({ client, body: policyRequest(current, options) })
    if (error || !data) fail('Could not save the key limits', error)
    return data
  })
  if (options.json) {
    json(saved)
    return
  }
  success('Key limits saved')
  printPolicy(saved)
  info('Existing keys keep working. See those outside the limits: temps apikeys policy report')
  newline()
}

async function reportPolicy(options: { page: string; pageSize: string; json?: boolean }): Promise<void> {
  const page = Number(options.page)
  const pageSize = Number(options.pageSize)
  if (!Number.isInteger(page) || page < 1) throw new ValidationError('--page must be a positive number')
  if (!Number.isInteger(pageSize) || pageSize < 1 || pageSize > 100) throw new ValidationError('--page-size takes 1 to 100')
  await requireAuth()
  await setupClient()
  const report = await withSpinner('Looking at keys and tokens...', async () => {
    const { data, error } = await getCredentialPolicyReport({ client, query: { page, page_size: pageSize } })
    if (error || !data) fail('Could not read the report', error)
    return data
  })
  if (options.json) {
    json(report)
    return
  }
  newline()
  if (report.total === 0) {
    success('No key or token is outside the limits or unused')
    return
  }
  info(`${report.total} to look at: ${report.outside_policy} outside the limits, ${report.unused} unused`)
  const date = (value: string | null | undefined) => (value ? new Date(value).toLocaleDateString() : 'Never')
  const columns: TableColumn<ReportedCredential>[] = [
    { header: 'Kind', accessor: (row) => (row.kind === 'project_token' ? 'project token' : 'API key') },
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Name', key: 'name' },
    { header: 'Owner', accessor: (row) => row.user_email ?? '' },
    { header: 'Project', accessor: (row) => row.project_name ?? '' },
    { header: 'Why', accessor: reasons },
    { header: 'Last used', accessor: (row) => date(row.last_used_at) },
    { header: 'Expires', accessor: (row) => date(row.expires_at) },
  ]
  printTable(report.credentials, columns, { style: 'minimal' })
  if (report.total > page * pageSize) info(`More: ${nextPageCommand(page, pageSize)}`)
  newline()
}
