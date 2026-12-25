// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import {
  activateApiKey,
  createApiKey,
  deactivateApiKey,
  deleteApiKey,
  getApiKey,
  getApiKeyPermissions,
  listApiKeys,
  updateApiKey
} from '../../api/sdk.gen.js'
import type { ApiKeyResponse, ListApiKeysData } from '../../api/types.gen.js'
import { fieldFlags } from '../../lib/endpoint.js'
import { requireAuth } from '../../config/store.js'
import { client, getErrorMessage, latestExpiryAllowed, serverLifetimeLimit, setupClient } from '../../lib/api-client.js'
import { colors, header, icons, info, json, keyValue, newline, success, warning, failure, cancelled } from '../../ui/output.js'
import { promptConfirm, promptSelect, promptText } from '../../ui/prompts.js'
import { withSpinner } from '../../ui/spinner.js'
import { reasons, registerLimitsCommand } from './limits.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'

// Matches crates/temps-auth/src/permissions.rs's Role enum exactly -- the
// backend's Role::from_str only ever accepts these strings and 400s
// ("Invalid role type") on anything else, including the "developer"/"viewer"/
// "readonly" values this list previously offered.
const ROLE_TYPES = ['admin', 'platform_admin', 'user', 'reader', 'api_reader', 'custom', 'metrics_ingest']

/** Days-from-now -> ISO expiry, or null if the input isn't a positive integer. */
export function computeExpiryIso(daysInput: string, from: Date = new Date()): string | null {
  const days = parseInt(daysInput, 10)
  if (isNaN(days) || days <= 0) {
    return null
  }
  const expiry = new Date(from)
  expiry.setDate(expiry.getDate() + days)
  return expiry.toISOString()
}

/**
 * An expiry the server refused as too late: later than that of the API key
 * this CLI is signed in with, or than the server's longest lifetime.
 */
class ExpiryTooLateError extends Error {
  constructor(
    reason: string,
    /** The latest expiry the server accepts for this key. */
    readonly latest: string,
    /** The server's longest lifetime in days, when that is what refused it. */
    readonly serverLimitDays: number | null,
  ) {
    super(
      serverLimitDays === null
        ? `${reason}. ${longestExpiryHint(latest)}, or create the key in the console`
        : // The console is held to the same limit, so it is no way around it.
          `${reason}. The longest --expires-in this server allows is ${serverLimitDays}`,
    )
  }

  /** Whose limit it was, for the question that offers the longest life instead. */
  get limitedBy(): string {
    return this.serverLimitDays === null ? 'this login' : 'this server'
  }
}

/** Which `--expires-in` a login whose own key ends at `latest` can ask for. */
export function longestExpiryHint(latest: string, now: Date = new Date()): string {
  const days = Math.floor((new Date(latest).getTime() - now.getTime()) / (24 * 60 * 60 * 1000))
  return days >= 1
    ? `The longest --expires-in this login allows is ${days}`
    : 'Leave out --expires-in for a key that ends with this login'
}

/**
 * The role type to send for a key with `permissions`. An explicit permission
 * list makes a custom key: a predefined role carries its own permissions, and
 * the server refuses a list sent with one instead of dropping it.
 */
export function roleTypeForPermissions(roleType: string, permissions: string[] | null): string {
  return permissions && permissions.length > 0 ? 'custom' : roleType
}

export type Parsed<T> = { ok: true; value: T } | { ok: false; error: string }

/** The permissions named by `--permissions`: every entry non-blank. */
export function parsePermissionsFlag(value: string): Parsed<string[]> {
  const permissions = value.split(',').map(p => p.trim())
  if (permissions.some(p => p === '')) {
    return { ok: false, error: '--permissions has an empty entry; list permission names separated by commas' }
  }
  return { ok: true, value: permissions }
}

/**
 * The permissions picked by number from `available` (1-based). Every entry
 * must be one of the listed numbers: a key is never created from part of a
 * selection, nor with the role's own permissions when the user asked to choose.
 */
export function parsePermissionSelection(input: string, available: string[]): Parsed<string[]> {
  const entries = input.split(',').map(s => s.trim())
  if (entries.every(e => e === '')) {
    return { ok: false, error: 'No permissions selected; enter at least one number from the list' }
  }
  const invalid = entries.filter(e => !/^\d+$/.test(e) || Number(e) < 1 || Number(e) > available.length)
  if (invalid.length > 0) {
    return {
      ok: false,
      error: `Not on the list: ${invalid.map(e => `"${e}"`).join(', ')}; enter numbers from 1 to ${available.length}`,
    }
  }
  return { ok: true, value: [...new Set(entries.map(e => available[Number(e) - 1]!))] }
}

/** The server refuses a longer list. */
export const MAX_ALLOWED_CIDRS = 32

/**
 * The source networks named by `--allowed-cidrs` / `--set`: IP addresses or
 * CIDRs separated by commas, every entry non-blank. The server checks each
 * one and answers with the canonical form it stored.
 */
export function parseAllowedCidrsFlag(value: string, flag = '--allowed-cidrs'): Parsed<string[]> {
  const entries = value.split(',').map(e => e.trim())
  if (entries.some(e => e === '')) {
    return { ok: false, error: `${flag} has an empty entry; list IP addresses or CIDRs separated by commas, e.g. 203.0.113.0/24,2001:db8::/32` }
  }
  const unique = [...new Set(entries)]
  if (unique.length > MAX_ALLOWED_CIDRS) {
    return { ok: false, error: `${flag} lists ${unique.length} networks; a key lists at most ${MAX_ALLOWED_CIDRS}` }
  }
  return { ok: true, value: unique }
}

/** How a key's allowed networks print. */
export function allowedFrom(allowed?: string[] | null): string {
  return allowed && allowed.length > 0 ? allowed.join(', ') : 'Any address'
}

export function groupPermissionsByCategory<T extends { category?: string | null }>(
  permissions: T[],
): Map<string, T[]> {
  const categories = new Map<string, T[]>()
  for (const perm of permissions) {
    const cat = perm.category || 'Other'
    if (!categories.has(cat)) {
      categories.set(cat, [])
    }
    categories.get(cat)!.push(perm)
  }
  return categories
}

function parsePositiveId(value?: string): number | null {
  if (!value || !/^\d+$/.test(value)) return null
  const id = Number(value)
  return id > 0 && id <= 2147483647 ? id : null
}

export function parseApiKeyScope(project?: string, environment?: string): { project_id: number | null, environment_id: number | null } | null {
  const projectId = parsePositiveId(project)
  const environmentId = parsePositiveId(environment)
  if ((project !== undefined && projectId === null) || (environment !== undefined && (environmentId === null || projectId === null))) return null
  return {project_id: projectId, environment_id: environmentId}
}

interface CreateOptions {
  ownerUserId?: string
  projectId?: string
  environmentId?: string
  name?: string
  role?: string
  expiresIn?: string
  permissions?: string
  allowedCidrs?: string
  yes?: boolean
}

interface NetworksOptions {
  id: string
  set: string
  json?: boolean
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

interface ActivateDeactivateOptions {
  id: string
}

export function registerApiKeysCommands(program: Command): void {
  const apikeys = program
    .command('apikeys')
    .alias('keys')
    .description('Manage API keys for programmatic access')

  const list = apikeys
    .command('list')
    .alias('ls')
    .description('List all API keys')
    .option('--json', 'Output in JSON format')
  LIST_QUERY.addTo(list).action(listApiKeysAction)

  apikeys
    .command('create')
    .alias('add')
    .description('Create a new API key')
    .option('-n, --name <name>', 'API key name')
    .option('-r, --role <role>', 'Role type (admin, platform_admin, user, reader, api_reader, custom, metrics_ingest)')
    .option('-e, --expires-in <days>', 'Expires in N days (default: 90, or when this login expires if that is sooner)')
    .option('--allowed-cidrs <cidrs>', 'Comma-separated IP addresses or CIDRs the key is accepted from (default: those of the key you sign in with, or any address)')
    .option('-p, --permissions <permissions>', 'Comma-separated list of the key\'s exact permissions (the key uses the custom role)')
    .option('--owner-user-id <id>', 'Issue for another active user (instance admin and explicit permissions required)')
    .option('--project-id <id>', 'Confine to one project’s deployment and environment APIs')
    .option('--environment-id <id>', 'Confine to one environment (requires --project-id)')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(createApiKeyAction)

  apikeys
    .command('show')
    .description('Show API key details')
    .requiredOption('--id <id>', 'API key ID')
    .option('--json', 'Output in JSON format')
    .action(showApiKey)

  apikeys
    .command('remove')
    .alias('rm')
    .description('Delete an API key')
    .requiredOption('--id <id>', 'API key ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeApiKey)

  apikeys
    .command('activate')
    .description('Activate a deactivated API key')
    .requiredOption('--id <id>', 'API key ID')
    .action(activateApiKeyAction)

  apikeys
    .command('deactivate')
    .description('Deactivate an API key')
    .requiredOption('--id <id>', 'API key ID')
    .action(deactivateApiKeyAction)

  apikeys
    .command('networks')
    .description('Narrow the source networks an API key is accepted from (widen or clear them in the console)')
    .requiredOption('--id <id>', 'API key ID')
    .requiredOption('--set <cidrs>', 'Comma-separated IP addresses or CIDRs, all within the ones it has now')
    .option('--json', 'Output in JSON format')
    .action(setApiKeyNetworks)

  apikeys
    .command('permissions')
    .description('List available API key permissions')
    .option('--json', 'Output in JSON format')
    .action(listPermissions)

  registerLimitsCommand(apikeys)
}

const LIST_QUERY = fieldFlags<NonNullable<ListApiKeysData['query']>>({ page: 'int', page_size: { kind: 'int', help: 'Keys per page (max 100)' } }, 'query')

async function listApiKeysAction(options: { json?: boolean }): Promise<void> {
  const query = await LIST_QUERY.read(options)
  await requireAuth()
  await setupClient()

  const keysData = await withSpinner('Fetching API keys...', async () => {
    const { data, error } = await listApiKeys({ client, query })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  const keys = keysData?.api_keys ?? []
  const total = keysData?.total ?? keys.length

  if (options.json) {
    json(keys)
    return
  }

  newline()
  header(
    total > keys.length
      ? `${icons.info} API Keys (${keys.length} of ${total}; use --page for more)`
      : `${icons.info} API Keys (${total})`
  )

  if (keys.length === 0 && total > 0) {
    // The account has keys; the requested page is past the last one. Use the
    // page size the server applied (default 20, clamped to 1..100) so the
    // suggested page really has rows.
    const pageSize = Math.min(100, Math.max(1, query?.page_size ?? 20))
    const lastPage = Math.max(1, Math.ceil(total / pageSize))
    info(`Page ${query?.page ?? 1} is empty: ${total} keys fit on ${lastPage} page${lastPage === 1 ? '' : 's'} of ${pageSize}`)
    info(`Run: temps apikeys list --page ${lastPage}${query?.page_size !== undefined ? ` --page-size ${pageSize}` : ''}`)
    newline()
    return
  }

  if (keys.length === 0) {
    info('No API keys found')
    info('Run: temps apikeys create --name my-key --role user -y')
    newline()
    return
  }

  const columns: TableColumn<ApiKeyResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Prefix', key: 'key_prefix' },
    { header: 'Role', key: 'role_type' },
    // The server's status: an enabled key past its expiry is `expired`.
    { header: 'Status', key: 'status', color: (v) => statusBadge(v) },
    { header: 'Note', accessor: reasons },
    { header: 'Last Used', accessor: (k) => k.last_used_at ? new Date(k.last_used_at).toLocaleDateString() : 'Never' },
    { header: 'Expires', accessor: (k) => k.expires_at ? new Date(k.expires_at).toLocaleDateString() : 'Never' },
  ]

  printTable(keys, columns, { style: 'minimal' })
  newline()
}

async function createApiKeyAction(options: CreateOptions): Promise<void> {
  const scope = parseApiKeyScope(options.projectId, options.environmentId)
  if (!scope) {
    failure('Use positive project/environment IDs; --environment-id requires --project-id')
    process.exitCode = 1
    return
  }
  const ownerUserId = parsePositiveId(options.ownerUserId)
  if (options.ownerUserId !== undefined && ownerUserId === null) {
    failure('--owner-user-id must be a positive user ID')
    process.exitCode = 1
    return
  }
  await requireAuth()
  await setupClient()

  let name: string
  let roleType: string
  let expiresAt: string | null = null
  let selectedPermissions: string[] | null = null
  let allowedCidrs: string[] | undefined

  if (options.allowedCidrs !== undefined) {
    const parsed = parseAllowedCidrsFlag(options.allowedCidrs)
    if (!parsed.ok) {
      failure(parsed.error)
      process.exitCode = 1
      return
    }
    allowedCidrs = parsed.value
  }

  // An explicit --permissions list is the key's permissions in either mode.
  if (options.permissions !== undefined) {
    const parsed = parsePermissionsFlag(options.permissions)
    if (!parsed.ok) {
      failure(parsed.error)
      process.exitCode = 1
      return
    }
    selectedPermissions = parsed.value
  }

  // Check if automation mode (all required params provided)
  const isAutomation = options.yes && options.name && options.role

  if (isAutomation) {
    name = options.name!
    roleType = options.role!

    // Validate role type
    if (!ROLE_TYPES.includes(roleType)) {
      failure(`Invalid role type: ${roleType}. Available: ${ROLE_TYPES.join(', ')}`)
      return
    }

    // Handle expiration
    if (options.expiresIn) {
      const iso = computeExpiryIso(options.expiresIn)
      if (iso === null) {
        failure('Invalid expiration days')
        return
      }
      expiresAt = iso
    }
  } else {
    // Interactive mode
    name = options.name || await promptText({
      message: 'API key name',
      required: true,
    })

    roleType = options.role || await promptSelect({
      message: 'Role type',
      choices: ROLE_TYPES.map(r => ({
        name: r.charAt(0).toUpperCase() + r.slice(1),
        value: r,
      })),
    })

    const hasExpiry = await promptConfirm({
      message: 'Choose when the key expires? (otherwise in 90 days, or when this login expires if that is sooner)',
      default: false,
    })

    if (hasExpiry) {
      const expiryDays = await promptSelect({
        message: 'Expires in',
        choices: [
          { name: '7 days', value: '7' },
          { name: '30 days', value: '30' },
          { name: '90 days', value: '90' },
          { name: '1 year', value: '365' },
        ],
      })
      const expiry = new Date()
      expiry.setDate(expiry.getDate() + parseInt(expiryDays, 10))
      expiresAt = expiry.toISOString()
    }

    // Get available permissions, unless --permissions already named them.
    const { data: permissionsData } = selectedPermissions
      ? { data: undefined }
      : await getApiKeyPermissions({ client })
    const permissionsList = permissionsData?.permissions ?? []

    if (!selectedPermissions && permissionsList.length > 0) {
      const useCustomPermissions = await promptConfirm({
        message: 'Customize permissions? (otherwise all permissions for role will be granted)',
        default: false,
      })

      if (useCustomPermissions) {
        info('\nAvailable permissions:')
        permissionsList.forEach((p, i) => console.log(`  ${i + 1}. ${p.name} - ${p.description}`))
        newline()

        const permInput = await promptText({
          message: 'Enter permission numbers (comma-separated)',
          default: '',
        })

        const picked = parsePermissionSelection(permInput, permissionsList.map(p => p.name))
        if (!picked.ok) {
          failure(`${picked.error}. No API key was created.`)
          process.exitCode = 1
          return
        }
        selectedPermissions = picked.value
      }
    }
  }

  // An explicit permission list is the key's exact permissions, which only
  // the custom role carries; a predefined role brings its own and the server
  // refuses both together. Applies to --permissions and to the prompt alike.
  const pickedRole = roleType
  roleType = roleTypeForPermissions(roleType, selectedPermissions)
  if (roleType !== pickedRole) {
    info(`Using the custom role: the key gets exactly the permissions listed, not those of the ${pickedRole} role`)
  }

  const create = (expires: string | null) =>
    withSpinner('Creating API key...', async () => {
      const { data, error } = await createApiKey({
        client,
        body: {
          ...scope,
          ...(ownerUserId === null ? {} : { owner_user_id: ownerUserId }),
          name,
          role_type: roleType,
          expires_at: expires,
          permissions: selectedPermissions,
          ...(allowedCidrs === undefined ? {} : { allowed_cidrs: allowedCidrs }),
        },
      })
      if (error) {
        const latest = latestExpiryAllowed(error)
        if (latest !== null) throw new ExpiryTooLateError(getErrorMessage(error), latest, serverLifetimeLimit(error))
        throw new Error(getErrorMessage(error))
      }
      return data
    })

  let result: Awaited<ReturnType<typeof create>>
  try {
    result = await create(expiresAt)
  } catch (error) {
    // A key this login creates never outlives the login's own key, nor the
    // server's longest lifetime. Asked for by its date: without one the
    // server gives 90 days, however long the login lasts or the limit is.
    if (!(error instanceof ExpiryTooLateError) || isAutomation) throw error
    warning(error.message)
    const asLongAsAllowed = await promptConfirm({
      message: `Create it with the longest life ${error.limitedBy} allows instead?`,
      default: true,
    })
    if (!asLongAsAllowed) {
      cancelled()
      return
    }
    result = await create(error.latest)
  }

  if (result) {
    newline()
    success('API key created successfully')
    newline()
    header('Your API Key')
    console.log(colors.warning('⚠️  Store this key securely - it will not be shown again!'))
    newline()
    console.log(`  ${colors.bold(result.api_key)}`)
    newline()
    keyValue('ID', result.id)
    keyValue('Name', result.name)
    if (ownerUserId !== null) keyValue('Owner User ID', ownerUserId)
    keyValue('Role', result.role_type)
    keyValue('Scope', result.project_id ? `Project #${result.project_id}${result.environment_id ? ` / Environment #${result.environment_id}` : ''}` : 'Account-wide')
    keyValue('Prefix', result.key_prefix)
    if (result.expires_at) {
      keyValue('Expires', new Date(result.expires_at).toLocaleString())
    }
    keyValue('Allowed from', allowedFrom(result.allowed_cidrs))
    // A server from before source networks ignores the list it was sent.
    if (allowedCidrs !== undefined && !result.allowed_cidrs?.length) {
      warning(
        'The server did not restrict this key to --allowed-cidrs: it works from any address. ' +
          `The server is older than this option; if that is not acceptable, remove the key with: temps apikeys remove --id ${result.id}`,
      )
    }
    newline()
  }
}

async function setApiKeyNetworks(options: NetworksOptions): Promise<void> {
  const id = parsePositiveId(options.id)
  if (id === null) {
    failure('Invalid API key ID')
    process.exitCode = 1
    return
  }
  const parsed = parseAllowedCidrsFlag(options.set, '--set')
  if (!parsed.ok) {
    failure(parsed.error)
    process.exitCode = 1
    return
  }
  await requireAuth()
  await setupClient()

  const key = await withSpinner('Updating API key...', async () => {
    const { data, error } = await updateApiKey({
      client,
      path: { id },
      // The CLI signs in with an API key, which may only narrow a list: the
      // server refuses a wider one, and an empty one, which would clear it.
      body: { allowed_cidrs: parsed.value },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `API key ${options.id} not found`)
    }
    // A server from before source networks ignores the field and answers 200
    // without it. The key still works from anywhere: never report otherwise.
    if (!data.allowed_cidrs?.length) {
      throw new Error(
        `The server did not restrict API key "${data.name}": it still works from any address. ` +
          'The server is older than this command; upgrade it, then set the networks again.',
      )
    }
    return { ...data, allowed_cidrs: data.allowed_cidrs }
  })

  if (options.json) {
    json(key)
    return
  }
  success(`API key "${key.name}" is now accepted only from ${key.allowed_cidrs.join(', ')}`)
}

async function showApiKey(options: ShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid API key ID')
    return
  }

  const key = await withSpinner('Fetching API key...', async () => {
    const { data, error } = await getApiKey({
      client,
      path: { id },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `API key ${options.id} not found`)
    }
    return data
  })

  if (options.json) {
    json(key)
    return
  }

  newline()
  header(`${icons.info} ${key.name}`)
  keyValue('ID', key.id)
  keyValue('Prefix', key.key_prefix)
  if (key.created_by_user_id != null) keyValue('Created by User ID', key.created_by_user_id)
  keyValue('Role', key.role_type)
  keyValue('Status', statusBadge(key.status))
  if (key.permissions && key.permissions.length > 0) {
    keyValue('Permissions', key.permissions.join(', '))
  }
  keyValue('Created', new Date(key.created_at).toLocaleString())
  keyValue('Last Used', key.last_used_at ? new Date(key.last_used_at).toLocaleString() : colors.muted('Never'))
  keyValue('Expires', key.expires_at ? new Date(key.expires_at).toLocaleString() : colors.muted('Never'))
  keyValue('Allowed from', allowedFrom(key.allowed_cidrs))
  newline()
}

async function removeApiKey(options: RemoveOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid API key ID')
    return
  }

  // Get key details first
  const { data: key, error: getError } = await getApiKey({
    client,
    path: { id },
  })

  if (getError || !key) {
    failure(`API key ${options.id} not found`)
    return
  }

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    warning('This action cannot be undone!')
    const confirmed = await promptConfirm({
      message: `Delete API key "${key.name}"?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Deleting API key...', async () => {
    const { error } = await deleteApiKey({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('API key deleted')
}

async function activateApiKeyAction(options: ActivateDeactivateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid API key ID')
    return
  }

  await withSpinner('Activating API key...', async () => {
    const { error } = await activateApiKey({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('API key activated')
}

async function deactivateApiKeyAction(options: ActivateDeactivateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid API key ID')
    return
  }

  await withSpinner('Deactivating API key...', async () => {
    const { error } = await deactivateApiKey({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('API key deactivated')
  info('The key will stop working immediately')
}

async function listPermissions(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  const permissionsData = await withSpinner('Fetching permissions...', async () => {
    const { data, error } = await getApiKeyPermissions({ client })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  const permissions = permissionsData?.permissions ?? []

  if (options.json) {
    json(permissions)
    return
  }

  newline()
  header(`${icons.info} Available Permissions (${permissions.length})`)

  if (permissions.length === 0) {
    info('No permissions available')
    newline()
    return
  }

  const categories = groupPermissionsByCategory(permissions)

  for (const [category, perms] of categories) {
    console.log(`\n  ${colors.bold(category)}:`)
    for (const perm of perms) {
      console.log(`    ${colors.muted(perm.name)} - ${perm.description}`)
    }
  }
  newline()
}
