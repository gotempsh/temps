// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  listNotificationProviders,
  createSlackProvider,
  createNotificationProvider,
  getNotificationProvider,
  deleteNotificationProvider as deleteProvider2,
  testNotificationProvider as testProvider2,
  updateNotificationProvider as updateProvider2,
  updateSlackProvider,
  updateNotificationEmailProvider,
  createTelegramProvider,
  updateTelegramProvider,
  listNotificationRoutes,
  createNotificationRoute,
  getNotificationRoute,
  updateNotificationRoute,
  deleteNotificationRoute,
  getNotificationDeliveryCoverage,
} from '../../api/sdk.gen.js'
import type { NotificationProviderResponse, NotificationRoute } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'
import { promptText, promptPassword, promptSelect, promptConfirm, promptNumber, promptCheckbox } from '../../ui/prompts.js'
import { newline, header, icons, json, colors, success, info, warning, keyValue, failure, cancelled } from '../../ui/output.js'
import { addCredentialSources } from '../../lib/value-source.js'
import { fieldFlags } from '../../lib/endpoint.js'
import type { ListNotificationProvidersData, ListNotificationRoutesData } from '../../api/types.gen.js'

const SEVERITIES = ['debug', 'info', 'warning', 'error', 'critical', 'emergency'] as const

interface RouteListOptions {
  json?: boolean
}

interface RouteShowOptions {
  id: string
  json?: boolean
}

interface RouteCreateOptions {
  name?: string
  minSeverity?: string
  maxSeverity?: string
  providerIds?: string
  projects?: string
  sources?: string
  enabled?: string
  json?: boolean
  yes?: boolean
}

interface RouteUpdateOptions {
  id: string
  name?: string
  minSeverity?: string
  maxSeverity?: string
  providerIds?: string
  projects?: string
  sources?: string
  enabled?: string
  expectedUpdatedAt?: string
  json?: boolean
}

interface RouteRemoveOptions {
  id: string
  force?: boolean
  yes?: boolean
}

export function parseProviderIds(value: string): number[] {
  return value
    .split(',')
    .map((id) => id.trim())
    .filter((id) => id.length > 0)
    .map((id) => parseInt(id, 10))
}

/** Parses `--projects`: project IDs, each optionally narrowed as `project:environment`. */
export function parseRouteProjects(
  value: string
): { project_id: number; environment_id?: number }[] {
  return value
    .split(',')
    .map((item) => item.trim())
    .filter((item) => item.length > 0)
    .map((item) => {
      const [project, environment, extra] = item.split(':').map((part) => part.trim())
      const projectId = Number(project)
      const environmentId = environment === undefined ? undefined : Number(environment)
      if (
        extra !== undefined ||
        !Number.isInteger(projectId) ||
        projectId <= 0 ||
        (environmentId !== undefined && (!Number.isInteger(environmentId) || environmentId <= 0))
      ) {
        throw new Error(`Invalid --projects entry "${item}": use <project_id> or <project_id>:<environment_id>`)
      }
      return environmentId === undefined
        ? { project_id: projectId }
        : { project_id: projectId, environment_id: environmentId }
    })
}

/** Parses `--sources`: notification kinds, comma-separated; the server validates the names. */
export function parseRouteSources(value: string): string[] {
  return value
    .split(',')
    .map((source) => source.trim())
    .filter((source) => source.length > 0)
}

const ROUTE_PROJECTS_HELP =
  'Comma-separated project IDs to forward, each optionally narrowed to an environment as <project_id>:<environment_id>'
const ROUTE_SOURCES_HELP =
  'Comma-separated notification kinds to forward: uptime, http_check, cron_monitor, error_tracking, metric_alert, deployment, platform'

interface AddOptions {
  type?: string
  name?: string
  webhookUrl?: string
  channel?: string
  // Email SMTP options
  smtpHost?: string
  smtpPort?: string
  username?: string
  password?: string
  fromAddress?: string
  fromName?: string
  toAddresses?: string
  // Webhook options
  url?: string
  method?: string
  header?: string[]
  // Telegram options
  botToken?: string
  chatId?: string
  topicId?: string
  yes?: boolean
}

interface UpdateOptions {
  id: string
  name?: string
  enabled?: string
  /** Set by --use-for-account-email / --no-use-for-account-email; unset leaves it. */
  useForAccountEmail?: boolean
  // Slack options
  webhookUrl?: string
  channel?: string
  // Email SMTP options
  smtpHost?: string
  smtpPort?: string
  username?: string
  password?: string
  fromAddress?: string
  fromName?: string
  toAddresses?: string
  // Webhook options
  url?: string
  method?: string
  header?: string[]
  // Telegram options
  botToken?: string
  chatId?: string
  topicId?: string
  json?: boolean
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

interface TestOptions {
  id: string
}

interface EnableDisableOptions {
  id: string
  json?: boolean
}

interface CurrentSlackConfig {
  webhook_url?: string
  channel?: string | null
}

interface SlackProviderConfig {
  webhook_url: string
  channel?: string | null
}

interface CurrentEmailConfig {
  smtp_host?: string
  smtp_port?: number
  username?: string
  password?: string
  from_address?: string
  from_name?: string | null
  to_addresses?: string[]
}

interface EmailProviderConfig {
  smtp_host: string
  smtp_port: number
  username: string
  password: string
  from_address: string
  from_name?: string | null
  to_addresses: string[]
}

interface WebhookProviderConfig {
  url?: string
  method?: string
  headers?: Record<string, string>
  timeout_secs?: number
}

interface CurrentTelegramConfig {
  bot_token?: string
  chat_id?: string | number
  message_thread_id?: number | null
}

interface TelegramProviderConfig {
  bot_token: string
  chat_id: string
  message_thread_id: number | null
}

/**
 * What the server treats as "keep the stored bot token" on update. The token is
 * masked as this value in normal API responses, so the CLI never has to know it.
 */
/**
 * Whether a route returned by the server carries the project and source
 * filters. A server older than them answers without both fields, having
 * dropped the filters from the request and saved a route for every project
 * and every source.
 */
export function routeHasFilters(route: unknown): boolean {
  if (route === null || typeof route !== 'object') return false
  const candidate = route as { project_filter?: unknown; sources?: unknown; projects?: unknown }
  return typeof candidate.project_filter === 'boolean' && Array.isArray(candidate.sources) && Array.isArray(candidate.projects)
}

export const ROUTE_FILTERS_UNSUPPORTED =
  'This Temps server does not support filtering notification routes by project or source. Upgrade the server, or leave out --projects and --sources.'

const EXPECTED_VERSION_UNSUPPORTED =
  'This Temps server does not check --expected-updated-at, so it would apply the change even if someone else saved the route since. Upgrade the server, or leave out --expected-updated-at.'

/** A notification source no server accepts, sent only to ask whether route filters exist. */
export const ROUTE_FILTER_PROBE_SOURCE = 'cli-route-filter-probe'

/** The problem type a server with route filters answers an unknown source with. */
const NOTIFICATION_ROUTE_PROBLEM_TYPE = 'https://temps.sh/probs/notification-route'

export type RouteFilterSupport =
  | { kind: 'supported' }
  | { kind: 'unsupported' }
  | { kind: 'unknown'; reason: string }

/**
 * Asks the server, without changing anything, whether it stores route
 * project and source filters. Coverage takes a `source` on a server with
 * filters, which refuses an unknown one with a route problem; a server
 * without them ignores the parameter and answers, or has no coverage
 * endpoint at all. Anything else (no read permission, an outage) is unknown.
 */
export async function probeRouteFilterSupport(): Promise<RouteFilterSupport> {
  const { error, response } = await getNotificationDeliveryCoverage({
    client,
    query: { severity: 'info', source: ROUTE_FILTER_PROBE_SOURCE },
  })
  const status = response?.status
  if (status === undefined) {
    return { kind: 'unknown', reason: getErrorMessage(error) }
  }
  if ((status >= 200 && status < 300) || status === 404) {
    return { kind: 'unsupported' }
  }
  const problemType =
    error !== null && typeof error === 'object' && 'type' in error ? (error as { type?: unknown }).type : undefined
  if (status === 400 && problemType === NOTIFICATION_ROUTE_PROBLEM_TYPE) {
    return { kind: 'supported' }
  }
  return { kind: 'unknown', reason: `${status}: ${getErrorMessage(error)}` }
}

export const KEEP_STORED_SECRET = '***'

/**
 * Takes out of service a route a server without route filters created for
 * every project: removes it, or else disables it. Returns what was done, for
 * the error the caller raises.
 */
async function withdrawUnfilteredRoute(id: number, enabled: boolean): Promise<string> {
  const { error: deleteError } = await deleteNotificationRoute({ client, path: { id } })
  if (!deleteError) {
    return `The unfiltered route ${id} it created was removed.`
  }
  if (!enabled) {
    return `The unfiltered route ${id} it created is disabled; remove it with: temps notifications routes remove --id ${id}`
  }
  const { error: disableError } = await updateNotificationRoute({ client, path: { id }, body: { enabled: false } })
  return disableError
    ? `The route ${id} it created forwards every project and could not be removed or disabled (${getErrorMessage(disableError) ?? 'no response'}): remove it with: temps notifications routes remove --id ${id}`
    : `The unfiltered route ${id} it created was disabled; remove it with: temps notifications routes remove --id ${id}`
}

/** Parses --enabled; returns 'invalid' rather than throwing so the caller keeps its warn-and-exit UX. */
export function parseEnabledFlag(value: string | undefined): boolean | undefined | 'invalid' {
  if (value === undefined) return undefined
  if (value === 'true') return true
  if (value === 'false') return false
  return 'invalid'
}

export function hasSlackConfigChanges(options: { webhookUrl?: string; channel?: string }): boolean {
  return options.webhookUrl !== undefined || options.channel !== undefined
}

export function hasEmailConfigChanges(options: {
  smtpHost?: string
  smtpPort?: string
  username?: string
  password?: string
  fromAddress?: string
  fromName?: string
  toAddresses?: string
}): boolean {
  return options.smtpHost !== undefined || options.smtpPort !== undefined
    || options.username !== undefined || options.password !== undefined
    || options.fromAddress !== undefined || options.fromName !== undefined
    || options.toAddresses !== undefined
}

export function hasWebhookConfigChanges(options: { url?: string; method?: string; header?: string[] }): boolean {
  return options.url !== undefined || options.method !== undefined || options.header !== undefined
}

/** The placeholder the server returns in place of stored secret values (MASKED_CONFIG_VALUE in temps-notifications). */
const MASKED_VALUE = '***'

/** Collects repeated --header flags into a list (commander passes the previous value as the second argument). */
export function collectHeaderFlag(value: string, previous: string[] = []): string[] {
  return [...previous, value]
}

function trimOptionalWhitespace(text: string): string {
  return text.replace(/^[ \t]+|[ \t]+$/g, '')
}

/** Parses repeated --header "Name: value" flags into a headers map; names must be unique (case-insensitive). */
export function parseHeaderFlags(
  values: string[] | undefined,
): { headers: Record<string, string> | undefined } | { error: string } {
  if (values === undefined) return { headers: undefined }
  // Errors never repeat the raw flag: it may hold a credential, and CLI output often ends up in CI logs.
  const entries: [string, string][] = []
  const seen = new Set<string>()
  for (const [index, raw] of values.entries()) {
    const position = `--header #${index + 1}`
    const colon = raw.indexOf(':')
    if (colon === -1) {
      return { error: `Invalid ${position}. Use the form "Name: value"` }
    }
    // Only spaces and tabs around a field are optional whitespace in HTTP; a stray CR/LF must reach the check below.
    const name = trimOptionalWhitespace(raw.slice(0, colon))
    const value = trimOptionalWhitespace(raw.slice(colon + 1))
    if (!/^[A-Za-z0-9!#$%&'*+.^_`|~-]+$/.test(name)) {
      return { error: `Invalid header name in ${position}. Use the form "Name: value"` }
    }
    if (value === '') {
      return { error: `${position} has no value` }
    }
    if (value === MASKED_VALUE) {
      return { error: `${position} is the hidden placeholder ${MASKED_VALUE}; enter the real value` }
    }
    // reqwest (http::HeaderValue) rejects control characters other than tab, and DEL. The server stores such a
    // value anyway and every delivery then fails.
    if (/[\x00-\x08\x0a-\x1f\x7f]/.test(value)) {
      return { error: `${position} has a value with control characters (such as a newline), which HTTP headers do not allow` }
    }
    const key = name.toLowerCase()
    if (seen.has(key)) {
      return { error: `${position} repeats the name of an earlier --header` }
    }
    seen.add(key)
    entries.push([name, value])
  }
  // fromEntries defines own properties, so a header named "__proto__" is kept instead of being dropped.
  return { headers: Object.fromEntries(entries) }
}

/**
 * Adds a --header hint to the server's refusal to restore hidden values after a destination change.
 * The CLI cannot tell up front whether the URL really changed: the server masks the stored URL in its responses.
 */
export function withHeaderHint(message: string, options: { header?: string[] }): string {
  if (options.header !== undefined || !message.includes('must be entered again')) return message
  return `${message}. Pass each header again with --header "Name: value".`
}

export function hasTelegramConfigChanges(options: {
  botToken?: string
  chatId?: string
  topicId?: string
}): boolean {
  return options.botToken !== undefined || options.chatId !== undefined || options.topicId !== undefined
}

/**
 * Parses --topic-id (a Telegram forum topic, sent as `message_thread_id`).
 * An empty string means "no topic" (null); anything that is not a positive
 * integer is reported as 'invalid' so the caller can explain it.
 */
export function parseTopicId(value: string | undefined): number | null | undefined | 'invalid' {
  if (value === undefined) return undefined
  const trimmed = value.trim()
  if (trimmed === '') return null
  if (!/^\d+$/.test(trimmed)) return 'invalid'
  const parsed = Number(trimmed)
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : 'invalid'
}

/** Whether --chat-id names a different chat from the stored one. */
export function telegramChatChanges(chatId: string | undefined, current: CurrentTelegramConfig | null): boolean {
  if (chatId === undefined) return false
  return chatId.trim() !== String(current?.chat_id ?? '').trim()
}

/**
 * Merges --bot-token/--chat-id/--topic-id over the provider's existing config.
 * The bot token is never read back: when --bot-token is omitted the masked
 * placeholder is sent, which the server resolves to the stored token.
 * A topic ID only means something inside its own forum chat, so moving to
 * another chat without --topic-id clears the stored topic.
 */
export function buildTelegramConfigUpdate(
  options: { botToken?: string; chatId?: string },
  topicId: number | null | undefined,
  current: CurrentTelegramConfig | null,
): TelegramProviderConfig {
  const keptTopic = telegramChatChanges(options.chatId, current) ? null : (current?.message_thread_id ?? null)
  return {
    bot_token: options.botToken ?? KEEP_STORED_SECRET,
    chat_id: options.chatId ?? (current?.chat_id !== undefined ? String(current.chat_id) : ''),
    message_thread_id: topicId !== undefined ? topicId : keptTopic,
  }
}

/** Merges --webhook-url/--channel over the provider's existing config so unspecified fields survive a partial update. */
export function buildSlackConfigUpdate(
  options: { webhookUrl?: string; channel?: string },
  current: CurrentSlackConfig | null,
): SlackProviderConfig {
  return {
    webhook_url: options.webhookUrl ?? current?.webhook_url ?? '',
    channel: options.channel !== undefined ? (options.channel || null) : (current?.channel ?? null),
  }
}

/** Merges SMTP flags over the provider's existing config so unspecified fields survive a partial update. */
export function buildEmailConfigUpdate(
  options: {
    smtpHost?: string
    smtpPort?: string
    username?: string
    password?: string
    fromAddress?: string
    fromName?: string
    toAddresses?: string
  },
  current: CurrentEmailConfig | null,
): EmailProviderConfig {
  return {
    smtp_host: options.smtpHost ?? current?.smtp_host ?? '',
    smtp_port: options.smtpPort ? parseInt(options.smtpPort, 10) : (current?.smtp_port ?? 587),
    username: options.username ?? current?.username ?? '',
    password: options.password ?? current?.password ?? '',
    from_address: options.fromAddress ?? current?.from_address ?? '',
    from_name: options.fromName !== undefined ? (options.fromName || null) : (current?.from_name ?? null),
    to_addresses: options.toAddresses
      ? options.toAddresses.split(',').map((a) => a.trim())
      : (current?.to_addresses ?? []),
  }
}

/**
 * Merges --url/--method/--header over the provider's existing config so unspecified fields survive a partial update.
 * Supplied headers replace the stored set; without them the stored (hidden) values are sent back unchanged.
 */
export function buildWebhookConfigUpdate(
  options: { url?: string; method?: string; headers?: Record<string, string> },
  current: WebhookProviderConfig | null,
): WebhookProviderConfig {
  return {
    url: options.url ?? current?.url ?? '',
    method: options.method ?? current?.method ?? 'POST',
    headers: options.headers ?? current?.headers ?? {},
    timeout_secs: current?.timeout_secs ?? 30,
  }
}

export function registerNotificationsCommands(program: Command): void {
  const notifications = program
    .command('notifications')
    .alias('notify')
    .description('Manage notification providers (Slack, Email, Webhook, Telegram, etc.)')

  PROVIDER_LIST_QUERY.addTo(
    notifications
      .command('list')
      .alias('ls')
      .description('List configured notification providers')
      .option('--json', 'Output in JSON format'),
  ).action(listProviders)

  const addCommand = notifications
    .command('add')
    .description('Add a new notification provider')
    .option('-t, --type <type>', 'Provider type (slack, email, webhook, telegram)')
    .option('-n, --name <name>', 'Provider name')
    .option('-w, --webhook-url <url>', 'Webhook URL (for slack)')
    .option('-c, --channel <channel>', 'Channel name (for slack, optional)')
    .option('--smtp-host <host>', 'SMTP host (for email)')
    .option('--smtp-port <port>', 'SMTP port (for email)')
    .option('--username <username>', 'SMTP username (for email)')
    .option('--password <password>', 'SMTP password (for email)')
    .option('--from-address <address>', 'From email address (for email)')
    .option('--from-name <name>', 'From display name (for email, optional)')
    .option('--to-addresses <addresses>', 'Comma-separated recipient addresses (for email)')
    .option('--url <url>', 'Webhook URL (for webhook)')
    .option('--method <method>', 'HTTP method: POST, PUT, PATCH (for webhook, default: POST)')
    .option('--header <header>', 'Request header "Name: value" (for webhook, repeatable)', collectHeaderFlag)
    .option('--bot-token <token>', 'Bot token from @BotFather (for telegram)')
    .option('--chat-id <id>', 'Chat ID, e.g. -1001234567890 or @channelname (for telegram)')
    .option('--topic-id <id>', 'Forum topic ID (for telegram, optional)')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(addProvider)
  addCredentialSources(addCommand, [
    { flag: 'webhook-url', what: 'the Slack webhook URL' },
    { flag: 'password', what: 'the SMTP password' },
    { flag: 'bot-token', what: 'the Telegram bot token' },
  ])

  const updateCommand = notifications
    .command('update')
    .description('Update a notification provider')
    .requiredOption('--id <id>', 'Provider ID')
    .option('-n, --name <name>', 'New provider name')
    .option('--enabled <enabled>', 'Enable or disable (true/false)')
    .option('-w, --webhook-url <url>', 'Webhook URL (for slack)')
    .option('-c, --channel <channel>', 'Channel name (for slack)')
    .option('--smtp-host <host>', 'SMTP host (for email)')
    .option('--smtp-port <port>', 'SMTP port (for email)')
    .option('--username <username>', 'SMTP username (for email)')
    .option('--password <password>', 'SMTP password (for email)')
    .option('--from-address <address>', 'From email address (for email)')
    .option('--from-name <name>', 'From display name (for email)')
    .option('--to-addresses <addresses>', 'Comma-separated recipient addresses (for email)')
    .option('--url <url>', 'Webhook URL (for webhook)')
    .option('--method <method>', 'HTTP method: POST, PUT, PATCH (for webhook)')
    .option('--header <header>', 'Request header "Name: value" (for webhook, repeatable; replaces the stored headers)', collectHeaderFlag)
    .option('--bot-token <token>', 'Bot token from @BotFather (for telegram)')
    .option('--chat-id <id>', 'Chat ID, e.g. -1001234567890 or @channelname (for telegram)')
    .option('--topic-id <id>', 'Forum topic ID (for telegram; empty string clears it)')
    .option('--use-for-account-email', 'Send password reset and email verification through this email provider (administrators only)')
    .option('--no-use-for-account-email', 'Stop sending account emails through this email provider (administrators only)')
    .option('--json', 'Output in JSON format')
    .option('-y, --yes', 'Skip confirmation prompts')
    .action(updateProvider)
  addCredentialSources(updateCommand, [
    { flag: 'webhook-url', what: 'the Slack webhook URL' },
    { flag: 'password', what: 'the SMTP password' },
    { flag: 'bot-token', what: 'the Telegram bot token' },
  ])

  notifications
    .command('enable')
    .description('Enable a notification provider')
    .requiredOption('--id <id>', 'Provider ID')
    .option('--json', 'Output in JSON format')
    .action(enableProvider)

  notifications
    .command('disable')
    .description('Disable a notification provider')
    .requiredOption('--id <id>', 'Provider ID')
    .option('--json', 'Output in JSON format')
    .action(disableProvider)

  notifications
    .command('show')
    .description('Show notification provider details')
    .requiredOption('--id <id>', 'Provider ID')
    .option('--json', 'Output in JSON format')
    .action(showProvider)

  notifications
    .command('remove')
    .alias('rm')
    .description('Remove a notification provider')
    .requiredOption('--id <id>', 'Provider ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeProvider)

  notifications
    .command('test')
    .description('Send a test notification')
    .requiredOption('--id <id>', 'Provider ID')
    .action(testProviderAction)

  const routes = notifications
    .command('routes')
    .description('Manage severity-based notification routes (which providers receive which severities)')

  ROUTE_LIST_QUERY.addTo(
    routes
      .command('list')
      .alias('ls')
      .description('List notification routes')
      .option('--json', 'Output in JSON format'),
  ).action(listRoutes)

  routes
    .command('show')
    .description('Show notification route details')
    .requiredOption('--id <id>', 'Route ID')
    .option('--json', 'Output in JSON format')
    .action(showRoute)

  routes
    .command('create')
    .description('Create a notification route')
    .option('-n, --name <name>', 'Route name')
    .option('--min-severity <severity>', `Minimum severity: ${SEVERITIES.join(', ')}`)
    .option('--max-severity <severity>', `Maximum severity: ${SEVERITIES.join(', ')}`)
    .option('--provider-ids <ids>', 'Comma-separated notification provider IDs')
    .option('--projects <projects>', `${ROUTE_PROJECTS_HELP} (default: every project)`)
    .option('--sources <sources>', `${ROUTE_SOURCES_HELP} (default: every kind)`)
    .option('--enabled <enabled>', 'Enable or disable (true/false, default: true)')
    .option('--json', 'Output in JSON format')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(createRoute)

  routes
    .command('update')
    .description('Update a notification route')
    .requiredOption('--id <id>', 'Route ID')
    .option('-n, --name <name>', 'New route name')
    .option('--min-severity <severity>', `Minimum severity: ${SEVERITIES.join(', ')}`)
    .option('--max-severity <severity>', `Maximum severity: ${SEVERITIES.join(', ')}`)
    .option('--provider-ids <ids>', 'Comma-separated notification provider IDs (replaces the current set)')
    .option('--projects <projects>', `${ROUTE_PROJECTS_HELP}; replaces the current filter, "" forwards every project`)
    .option('--sources <sources>', `${ROUTE_SOURCES_HELP}; replaces the current filter, "" forwards every kind`)
    .option('--enabled <enabled>', 'Enable or disable (true/false)')
    .option('--expected-updated-at <time>', 'Change the route only if it was last saved at this time (its updated_at in `routes show --json`); refused when someone saved it since')
    .option('--json', 'Output in JSON format')
    .action(updateRoute)

  routes
    .command('remove')
    .alias('rm')
    .description('Remove a notification route')
    .requiredOption('--id <id>', 'Route ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeRoute)
}

const PROVIDER_LIST_QUERY = fieldFlags<NonNullable<ListNotificationProvidersData['query']>>(
  {
    sort_by: { kind: 'string', help: 'Sort column (default created_at)' },
    sort_order: { kind: 'string', help: 'Sort direction', values: ['asc', 'desc'] },
  },
  'query',
)

async function listProviders(options: { json?: boolean }): Promise<void> {
  const query = await PROVIDER_LIST_QUERY.read(options)
  await requireAuth()
  await setupClient()

  const providers = await withSpinner('Fetching notification providers...', async () => {
    const { data, error } = await listNotificationProviders({ client, query })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(providers)
    return
  }

  newline()
  header(`${icons.info} Notification Providers (${providers.length})`)

  if (providers.length === 0) {
    info('No notification providers configured')
    info('Run: temps notifications add --type slack --name my-slack --webhook-url <url> -y')
    newline()
    return
  }

  const columns: TableColumn<NotificationProviderResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Type', key: 'provider_type' },
    { header: 'Status', accessor: (p) => p.enabled ? 'enabled' : 'disabled', color: (v) => statusBadge(v === 'enabled' ? 'active' : 'inactive') },
  ]

  printTable(providers, columns, { style: 'minimal' })
  newline()
}

async function addProvider(options: AddOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const providerType = options.type || await promptSelect({
    message: 'Notification provider type',
    choices: [
      { name: 'Slack', value: 'slack' },
      { name: 'Email (SMTP)', value: 'email' },
      { name: 'Webhook', value: 'webhook' },
      { name: 'Telegram', value: 'telegram' },
    ],
  })

  switch (providerType) {
    case 'slack':
      await addSlackProvider(options)
      break
    case 'email':
      await addEmailProvider(options)
      break
    case 'webhook':
      await addWebhookProvider(options)
      break
    case 'telegram':
      await addTelegramProvider(options)
      break
    default:
      warning(`Invalid provider type: ${providerType}. Supported: slack, email, webhook, telegram`)
  }
}

/**
 * A new provider usually starts with a route for every notification. When the
 * server gave it another one, or none, it says so in `route_notice`: without
 * it the provider would look ready while it receives less, or nothing.
 */
function reportStartingRoute(provider: Pick<NotificationProviderResponse, 'route_notice'> | undefined): void {
  if (provider?.route_notice) {
    warning(provider.route_notice)
  }
}

async function addSlackProvider(options: AddOptions): Promise<void> {
  let name: string
  let webhookUrl: string
  let channel: string | null = null

  const isAutomation = options.yes && options.name && options.webhookUrl

  if (isAutomation) {
    name = options.name!
    webhookUrl = options.webhookUrl!
    channel = options.channel || null
  } else {
    name = options.name || await promptText({
      message: 'Provider name',
      default: 'slack-notifications',
      required: true,
    })

    info('\nYou need a Slack Incoming Webhook URL.')
    info('Create one at: https://api.slack.com/messaging/webhooks')
    newline()

    webhookUrl = options.webhookUrl || await promptPassword({
      message: 'Webhook URL',
    })

    channel = options.channel || await promptText({
      message: 'Channel name (optional)',
      default: '',
    }) || null
  }

  const created = await withSpinner('Creating Slack notification provider...', async () => {
    const { data, error } = await createSlackProvider({
      client,
      body: {
        name,
        config: {
          webhook_url: webhookUrl,
          channel,
        },
        enabled: true,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success('Slack notification provider created successfully')
  reportStartingRoute(created)
  info('Run: temps notifications test --id <id> to send a test notification')
}

async function addEmailProvider(options: AddOptions): Promise<void> {
  let name: string
  let smtpHost: string
  let smtpPort: number
  let username: string
  let smtpPassword: string
  let fromAddress: string
  let fromName: string | null = null
  let toAddresses: string[]

  const isAutomation = options.yes && options.name && options.smtpHost && options.smtpPort
    && options.username && options.password && options.fromAddress && options.toAddresses

  if (isAutomation) {
    name = options.name!
    smtpHost = options.smtpHost!
    smtpPort = parseInt(options.smtpPort!, 10)
    username = options.username!
    smtpPassword = options.password!
    fromAddress = options.fromAddress!
    fromName = options.fromName || null
    toAddresses = options.toAddresses!.split(',').map((a) => a.trim())
  } else {
    name = options.name || await promptText({
      message: 'Provider name',
      default: 'email-notifications',
      required: true,
    })

    smtpHost = options.smtpHost || await promptText({
      message: 'SMTP host',
      required: true,
    })

    smtpPort = options.smtpPort
      ? parseInt(options.smtpPort, 10)
      : await promptNumber('SMTP port', { default: 587, min: 1, max: 65535 })

    username = options.username || await promptText({
      message: 'SMTP username',
      required: true,
    })

    smtpPassword = options.password || await promptPassword({
      message: 'SMTP password',
    })

    fromAddress = options.fromAddress || await promptText({
      message: 'From email address',
      required: true,
    })

    const fromNameInput = options.fromName ?? await promptText({
      message: 'From display name (optional)',
      default: '',
    })
    fromName = fromNameInput || null

    const toAddressesInput = options.toAddresses || await promptText({
      message: 'Recipient email addresses (comma-separated)',
      required: true,
    })
    toAddresses = toAddressesInput.split(',').map((a) => a.trim())
  }

  const created = await withSpinner('Creating Email notification provider...', async () => {
    const { data, error } = await createNotificationProvider({
      client,
      body: {
        name,
        provider_type: 'email',
        config: {
          smtp_host: smtpHost,
          smtp_port: smtpPort,
          username,
          password: smtpPassword,
          from_address: fromAddress,
          from_name: fromName,
          to_addresses: toAddresses,
        },
        enabled: true,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success('Email notification provider created successfully')
  reportStartingRoute(created)
  info('Run: temps notifications test --id <id> to send a test notification')
}

async function addWebhookProvider(options: AddOptions): Promise<void> {
  const parsedHeaders = parseHeaderFlags(options.header)
  if ('error' in parsedHeaders) {
    throw new Error(parsedHeaders.error)
  }

  let name: string
  let url: string
  let method: string

  const isAutomation = options.yes && options.name && options.url

  if (isAutomation) {
    name = options.name!
    url = options.url!
    method = options.method || 'POST'
  } else {
    name = options.name || await promptText({
      message: 'Provider name',
      default: 'webhook-notifications',
      required: true,
    })

    url = options.url || await promptText({
      message: 'Webhook URL',
      required: true,
    })

    method = options.method || await promptSelect({
      message: 'HTTP method',
      choices: [
        { name: 'POST', value: 'POST' },
        { name: 'PUT', value: 'PUT' },
        { name: 'PATCH', value: 'PATCH' },
      ],
    })
  }

  const created = await withSpinner('Creating Webhook notification provider...', async () => {
    const { data, error } = await createNotificationProvider({
      client,
      body: {
        name,
        provider_type: 'webhook',
        config: {
          url,
          method,
          headers: parsedHeaders.headers ?? {},
          timeout_secs: 30,
        },
        enabled: true,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success('Webhook notification provider created successfully')
  reportStartingRoute(created)
  info('Run: temps notifications test --id <id> to send a test notification')
}

export async function addTelegramProvider(options: AddOptions): Promise<void> {
  const parsedTopic = parseTopicId(options.topicId)
  if (parsedTopic === 'invalid') {
    throw new Error('Invalid value for --topic-id. Use the numeric forum topic ID, e.g. 42')
  }

  let name: string
  let botToken: string
  let chatId: string
  let topicId: number | null = parsedTopic ?? null

  const isAutomation = options.yes && options.name && options.botToken && options.chatId

  if (isAutomation) {
    name = options.name!
    botToken = options.botToken!
    chatId = options.chatId!
  } else {
    name = options.name || await promptText({
      message: 'Provider name',
      default: 'telegram-notifications',
      required: true,
    })

    info('\nYou need a Telegram bot token and the chat it should post to.')
    info('Create a bot with @BotFather (https://t.me/BotFather), then add it to your chat.')
    newline()

    botToken = options.botToken || await promptPassword({
      message: 'Bot token',
    })

    chatId = options.chatId || await promptText({
      message: 'Chat ID (e.g. -1001234567890 or @channelname)',
      required: true,
    })

    if (options.topicId === undefined) {
      const topicInput = await promptText({
        message: 'Forum topic ID (optional)',
        default: '',
      })
      const parsed = parseTopicId(topicInput)
      if (parsed === 'invalid') {
        throw new Error('Invalid forum topic ID. Use the numeric topic ID, e.g. 42')
      }
      topicId = parsed ?? null
    }
  }

  const created = await withSpinner('Creating Telegram notification provider...', async () => {
    const { data, error } = await createTelegramProvider({
      client,
      body: {
        name,
        config: {
          bot_token: botToken,
          chat_id: chatId,
          message_thread_id: topicId,
        },
        enabled: true,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success('Telegram notification provider created successfully')
  reportStartingRoute(created)
  info('Run: temps notifications test --id <id> to send a test notification')
}

async function updateProvider(options: UpdateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  // Fetch current provider to detect type
  const provider = await withSpinner('Fetching provider...', async () => {
    const { data, error } = await getNotificationProvider({
      client,
      path: { id },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Provider ${options.id} not found`)
    }
    return data
  })

  const providerType = provider.provider_type

  // Parse enabled flag if provided
  const parsedEnabled = parseEnabledFlag(options.enabled)
  if (parsedEnabled === 'invalid') {
    failure('Invalid value for --enabled. Use "true" or "false"')
    return
  }
  const enabled = parsedEnabled

  // A server older than the account email provider choice ignores the field
  // and would report success: refuse before sending anything, other changes
  // in the same call included.
  const useForAccountEmail = options.useForAccountEmail
  if (useForAccountEmail !== undefined && !supportsAccountEmailChoice(provider)) {
    failure(ACCOUNT_EMAIL_UNSUPPORTED)
    return
  }
  // Only email providers carry account email; the server would refuse it for
  // any other type, so say so before sending anything.
  if (useForAccountEmail !== undefined && providerType !== 'email') {
    failure(`--use-for-account-email applies to email providers only; provider ${id} is ${providerType}`)
    return
  }

  // Check if any type-specific config options were provided
  const hasSlackConfig = hasSlackConfigChanges(options)
  const hasEmailConfig = hasEmailConfigChanges(options)
  const hasWebhookConfig = hasWebhookConfigChanges(options)
  const hasTelegramConfig = hasTelegramConfigChanges(options)

  // Route to type-specific update if config changes are provided
  if (providerType === 'slack' && hasSlackConfig) {
    await updateSlackProviderAction(id, provider, options, enabled)
  } else if (providerType === 'email' && hasEmailConfig) {
    await updateEmailProviderAction(id, provider, options, enabled)
  } else if (providerType === 'webhook' && hasWebhookConfig) {
    await updateWebhookProviderAction(id, provider, options, enabled)
  } else if (providerType === 'telegram' && hasTelegramConfig) {
    await updateTelegramProviderAction(id, provider, options, enabled)
  } else {
    // Generic update (name, enabled and/or use for account emails only)
    const updated = await withSpinner('Updating provider...', async () => {
      const { data, error } = await updateProvider2({
        client,
        path: { id },
        body: {
          name: options.name ?? undefined,
          enabled: enabled ?? undefined,
          use_for_account_email: useForAccountEmail,
        },
      })
      if (error) {
        throw new Error(getErrorMessage(error))
      }
      return data
    })

    if (!accountEmailChoiceApplied(`Provider ${id} was saved`, useForAccountEmail, updated)) return

    if (options.json && updated) {
      json(updated)
      return
    }

    success(`Provider "${updated?.name ?? provider.name}" updated successfully`)
  }
}

/** Said when the server predates choosing the account email provider. */
export const ACCOUNT_EMAIL_UNSUPPORTED =
  'This server does not support choosing the account email provider; upgrade the server first.'

/** Whether the server knows the account email choice: it reports it on every provider. */
export function supportsAccountEmailChoice(provider: unknown): boolean {
  return (
    typeof provider === 'object' &&
    provider !== null &&
    typeof (provider as { use_for_account_email?: unknown }).use_for_account_email === 'boolean'
  )
}

/**
 * Whether the saved provider carries the account email choice that was asked
 * for. A reply without it, or with another value, means the server did not
 * apply it: report a failure rather than success. `outcome` says what did
 * happen, e.g. `Provider 7 was saved`, so the operator knows the rest of the
 * request took effect.
 */
export function accountEmailChoiceApplied(
  outcome: string,
  requested: boolean | undefined,
  saved: unknown,
): boolean {
  if (requested === undefined) return true
  if (!supportsAccountEmailChoice(saved)) {
    failure(`${outcome}, but the server did not report the account email choice. ${ACCOUNT_EMAIL_UNSUPPORTED}`)
    return false
  }
  const applied = (saved as { use_for_account_email: boolean }).use_for_account_email
  if (applied !== requested) {
    failure(
      `${outcome}, but the server left it ${applied ? 'marked' : 'unmarked'} for account emails; ` +
        `--${requested ? '' : 'no-'}use-for-account-email was not applied.`,
    )
    return false
  }
  return true
}

async function updateSlackProviderAction(
  id: number,
  provider: NotificationProviderResponse,
  options: UpdateOptions,
  enabled?: boolean,
): Promise<void> {
  const currentConfig = provider.config as { webhook_url?: string; channel?: string | null } | null

  const updated = await withSpinner('Updating Slack provider...', async () => {
    const { data, error } = await updateSlackProvider({
      client,
      path: { id },
      body: {
        name: options.name ?? undefined,
        enabled: enabled ?? undefined,
        config: buildSlackConfigUpdate(options, currentConfig),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json && updated) {
    json(updated)
    return
  }

  success(`Slack provider "${updated?.name ?? provider.name}" updated successfully`)
}

async function updateEmailProviderAction(
  id: number,
  provider: NotificationProviderResponse,
  options: UpdateOptions,
  enabled?: boolean,
): Promise<void> {
  const currentConfig = provider.config as {
    smtp_host?: string
    smtp_port?: number
    username?: string
    password?: string
    from_address?: string
    from_name?: string | null
    to_addresses?: string[]
  } | null

  const updated = await withSpinner('Updating Email provider...', async () => {
    const { data, error } = await updateNotificationEmailProvider({
      client,
      path: { id },
      body: {
        name: options.name ?? undefined,
        enabled: enabled ?? undefined,
        use_for_account_email: options.useForAccountEmail,
        config: buildEmailConfigUpdate(options, currentConfig),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (!accountEmailChoiceApplied(`Provider ${id} was saved`, options.useForAccountEmail, updated)) return

  if (options.json && updated) {
    json(updated)
    return
  }

  success(`Email provider "${updated?.name ?? provider.name}" updated successfully`)
}

async function updateWebhookProviderAction(
  id: number,
  provider: NotificationProviderResponse,
  options: UpdateOptions,
  enabled?: boolean,
): Promise<void> {
  const currentConfig = provider.config as {
    url?: string
    method?: string
    headers?: Record<string, string>
    timeout_secs?: number
  } | null

  const parsedHeaders = parseHeaderFlags(options.header)
  if ('error' in parsedHeaders) {
    throw new Error(parsedHeaders.error)
  }

  const updated = await withSpinner('Updating Webhook provider...', async () => {
    const { data, error } = await updateProvider2({
      client,
      path: { id },
      body: {
        name: options.name ?? undefined,
        enabled: enabled ?? undefined,
        config: buildWebhookConfigUpdate({ ...options, headers: parsedHeaders.headers }, currentConfig),
      },
    })
    if (error) {
      throw new Error(withHeaderHint(getErrorMessage(error), options))
    }
    return data
  })

  if (options.json && updated) {
    json(updated)
    return
  }

  success(`Webhook provider "${updated?.name ?? provider.name}" updated successfully`)
}

export async function updateTelegramProviderAction(
  id: number,
  provider: NotificationProviderResponse,
  options: UpdateOptions,
  enabled?: boolean,
): Promise<void> {
  const topicId = parseTopicId(options.topicId)
  if (topicId === 'invalid') {
    throw new Error('Invalid value for --topic-id. Use the numeric forum topic ID, e.g. 42, or "" to clear it')
  }
  const currentConfig = provider.config as CurrentTelegramConfig | null

  const updated = await withSpinner('Updating Telegram provider...', async () => {
    const { data, error } = await updateTelegramProvider({
      client,
      path: { id },
      body: {
        name: options.name ?? undefined,
        enabled: enabled ?? undefined,
        config: buildTelegramConfigUpdate(options, topicId, currentConfig),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json && updated) {
    json(updated)
    return
  }

  success(`Telegram provider "${updated?.name ?? provider.name}" updated successfully`)
  if (topicId === undefined && currentConfig?.message_thread_id != null && telegramChatChanges(options.chatId, currentConfig)) {
    info(`Cleared forum topic ${currentConfig.message_thread_id}: it belonged to the previous chat. Pass --topic-id to post to a topic in the new one.`)
  }
}

async function enableProvider(options: EnableDisableOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  const updated = await withSpinner('Enabling provider...', async () => {
    const { data, error } = await updateProvider2({
      client,
      path: { id },
      body: {
        enabled: true,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json && updated) {
    json(updated)
    return
  }

  success(`Provider "${updated?.name}" enabled`)
}

async function disableProvider(options: EnableDisableOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  const updated = await withSpinner('Disabling provider...', async () => {
    const { data, error } = await updateProvider2({
      client,
      path: { id },
      body: {
        enabled: false,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json && updated) {
    json(updated)
    return
  }

  success(`Provider "${updated?.name}" disabled`)
}

async function showProvider(options: ShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  const provider = await withSpinner('Fetching provider...', async () => {
    const { data, error } = await getNotificationProvider({
      client,
      path: { id },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Provider ${options.id} not found`)
    }
    return data
  })

  if (options.json) {
    json(provider)
    return
  }

  newline()
  header(`${icons.info} ${provider.name}`)
  keyValue('ID', provider.id)
  keyValue('Type', provider.provider_type)
  keyValue('Status', provider.enabled ? colors.success('enabled') : colors.muted('disabled'))
  keyValue('Created', new Date(provider.created_at).toLocaleString())
  keyValue('Updated', new Date(provider.updated_at).toLocaleString())
  newline()
}

async function removeProvider(options: RemoveOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  // Get provider details first
  const { data: provider, error: getError } = await getNotificationProvider({
    client,
    path: { id },
  })

  if (getError || !provider) {
    failure(`Provider ${options.id} not found`)
    return
  }

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    const confirmed = await promptConfirm({
      message: `Remove notification provider "${provider.name}" (${provider.provider_type})?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Removing provider...', async () => {
    const { error } = await deleteProvider2({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Notification provider removed')
}

async function testProviderAction(options: TestOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  await withSpinner('Sending test notification...', async () => {
    const { error } = await testProvider2({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Test notification sent successfully!')
  info('Check your notification channel for the test message')
}

function routeColumns(): TableColumn<NotificationRoute>[] {
  return [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Range', accessor: (r) => `${r.min_severity} → ${r.max_severity}` },
    { header: 'Providers', accessor: (r) => r.provider_ids.join(', ') || '(none)' },
    { header: 'Status', accessor: (r) => r.enabled ? 'enabled' : 'disabled', color: (v) => statusBadge(v === 'enabled' ? 'active' : 'inactive') },
  ]
}

const ROUTE_LIST_QUERY = fieldFlags<NonNullable<ListNotificationRoutesData['query']>>(
  {
    sort_by: { kind: 'string', help: 'Sort column (default created_at)' },
    sort_order: { kind: 'string', help: 'Sort direction', values: ['asc', 'desc'] },
  },
  'query',
)

async function listRoutes(options: RouteListOptions): Promise<void> {
  const query = await ROUTE_LIST_QUERY.read(options)
  await requireAuth()
  await setupClient()

  const routesPage = await withSpinner('Fetching notification routes...', async () => {
    const { data, error } = await listNotificationRoutes({ client, query: { page: 1, page_size: 100, ...query } })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })
  const items = routesPage?.items ?? []

  if (options.json) {
    json(items)
    return
  }

  newline()
  header(`${icons.info} Notification Routes (${items.length})`)

  if (items.length === 0) {
    info('No notification routes configured')
    info('Run: temps notifications routes create --name "Critical alerts" --min-severity critical --max-severity emergency --provider-ids <id> -y')
    newline()
    return
  }

  printTable(items, routeColumns(), { style: 'minimal' })
  newline()
}

/**
 * The projects a route forwards, as `routes show` prints them. Projects the
 * caller cannot access are left out by the server; when the route has any,
 * the text says so (as the console does), without their IDs.
 */
export function routeProjectsText(
  route: Pick<NotificationRoute, 'project_filter' | 'projects'> & { has_hidden_projects?: boolean },
): string {
  if (!route.project_filter) return 'all'
  const shown = route.projects
    .map((row) => (row.environment_id == null ? `${row.project_id}` : `${row.project_id}:${row.environment_id}`))
    .join(', ')
  if (route.has_hidden_projects) {
    return shown ? `${shown}, and projects you cannot access` : 'projects you cannot access'
  }
  return shown || '(deleted: forwards nothing)'
}

async function showRoute(options: RouteShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid route ID')
    return
  }

  const route = await withSpinner('Fetching route...', async () => {
    const { data, error } = await getNotificationRoute({ client, path: { id } })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Route ${options.id} not found`)
    }
    return data
  })

  if (options.json) {
    json(route)
    return
  }

  // A server older than route filters returns neither `projects` nor
  // `sources`: its routes forward every project and every source.
  const projects = route.projects ?? []
  const sources = route.sources ?? []
  newline()
  header(`${icons.info} ${route.name}`)
  keyValue('ID', route.id)
  keyValue('Severity range', `${route.min_severity} → ${route.max_severity}`)
  keyValue('Providers', (route.provider_ids ?? []).join(', ') || '(none)')
  keyValue('Projects', routeProjectsText({ ...route, projects }))
  keyValue('Sources', sources.join(', ') || 'all')
  keyValue('Status', route.enabled ? colors.success('enabled') : colors.muted('disabled'))
  keyValue('Created', new Date(route.created_at).toLocaleString())
  keyValue('Updated', new Date(route.updated_at).toLocaleString())
  newline()
}

/** Resolves --provider-ids, or interactively prompts using the currently configured providers. */
async function resolveProviderIds(options: { providerIds?: string; yes?: boolean }): Promise<number[]> {
  if (options.providerIds) {
    return parseProviderIds(options.providerIds)
  }
  if (options.yes) {
    throw new Error('--provider-ids is required with -y/--yes')
  }

  const { data: providers, error } = await listNotificationProviders({ client })
  if (error) {
    throw new Error(getErrorMessage(error))
  }
  if (!providers || providers.length === 0) {
    throw new Error('No notification providers configured. Run: temps notifications add')
  }

  const selected = await promptCheckbox<number>({
    message: 'Providers to deliver to this route',
    choices: providers.map((p) => ({
      name: `${p.name} (${p.provider_type}, ${p.enabled ? 'enabled' : 'disabled'})`,
      value: p.id,
    })),
    required: true,
  })
  return selected
}

async function createRoute(options: RouteCreateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const isAutomation = options.yes && options.name && options.minSeverity && options.maxSeverity && options.providerIds

  const name = options.name || await promptText({
    message: 'Route name',
    required: true,
  })

  const minSeverity = options.minSeverity || (isAutomation ? undefined : await promptSelect({
    message: 'Minimum severity',
    choices: SEVERITIES.map((s) => ({ name: s, value: s })),
    default: 'debug',
  }))
  if (!minSeverity) {
    failure('--min-severity is required with -y/--yes')
    return
  }

  const maxSeverity = options.maxSeverity || (isAutomation ? undefined : await promptSelect({
    message: 'Maximum severity',
    choices: SEVERITIES.map((s) => ({ name: s, value: s })),
    default: 'emergency',
  }))
  if (!maxSeverity) {
    failure('--max-severity is required with -y/--yes')
    return
  }

  const providerIds = await resolveProviderIds(options)

  const parsedEnabled = parseEnabledFlag(options.enabled)
  if (parsedEnabled === 'invalid') {
    failure('Invalid value for --enabled. Use "true" or "false"')
    return
  }

  const projects = options.projects ? parseRouteProjects(options.projects) : undefined
  const sources = options.sources ? parseRouteSources(options.sources) : undefined
  const filtered = (projects?.length ?? 0) > 0 || (sources?.length ?? 0) > 0
  const enabled = parsedEnabled ?? true

  const created = await withSpinner('Creating notification route...', async () => {
    // A server without route filters would drop them and save a route for
    // every project, so a filtered route is never sent enabled to a server
    // not known to store them. Known: one call with the final state. Unknown
    // (the key may not read routes): created disabled, enabled once the
    // server returned the filters it stored.
    const support: RouteFilterSupport = filtered ? await probeRouteFilterSupport() : { kind: 'supported' }
    if (support.kind === 'unsupported') {
      throw new Error(`${ROUTE_FILTERS_UNSUPPORTED} Nothing was created.`)
    }
    const confirmed = support.kind === 'supported'
    const { data, error } = await createNotificationRoute({
      client,
      body: {
        name,
        min_severity: minSeverity,
        max_severity: maxSeverity,
        provider_ids: providerIds,
        projects,
        sources,
        enabled: confirmed ? enabled : false,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    if (!filtered || !data) {
      return data
    }
    if (!routeHasFilters(data)) {
      // The server dropped the filters. Unconfirmed, the route it saved is
      // disabled; confirmed, the server changed under the probe.
      throw new Error(`${ROUTE_FILTERS_UNSUPPORTED} ${await withdrawUnfilteredRoute(data.id, data.enabled)}`)
    }
    if (confirmed || !enabled) {
      return data
    }
    // Enabled only as it was created: naming the version the server returned
    // makes it refuse when someone changed the route in between (lifted its
    // filters, say), instead of enabling whatever it is by now.
    const { data: enabledRoute, error: enableError } = await updateNotificationRoute({
      client,
      path: { id: data.id },
      body: { enabled: true, expected_updated_at: data.updated_at },
    })
    if (enableError || !enabledRoute) {
      throw new Error(
        // The version is in the command too: run after someone changed the
        // route, it is refused again instead of enabling a route whose
        // filters may be gone. Reached only when the server could not be
        // asked what it supports, usually because this key may not read
        // routes, and both commands need to read them.
        `Route ${data.id} was created disabled, with its filters, and could not be enabled (${getErrorMessage(enableError) ?? 'no response'}). Check it with: temps notifications routes show --id ${data.id}. If it is still disabled and as you created it, enable it with: temps notifications routes update --id ${data.id} --enabled true --expected-updated-at ${data.updated_at}. Both need a key or login that can read notification routes.`
      )
    }
    if (!routeHasFilters(enabledRoute)) {
      throw new Error(`${ROUTE_FILTERS_UNSUPPORTED} ${await withdrawUnfilteredRoute(enabledRoute.id, enabledRoute.enabled)}`)
    }
    return enabledRoute
  })

  if (options.json && created) {
    json(created)
    return
  }

  success(`Notification route "${created?.name ?? name}" created successfully`)
}

async function updateRoute(options: RouteUpdateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid route ID')
    return
  }

  const parsedEnabled = parseEnabledFlag(options.enabled)
  if (parsedEnabled === 'invalid') {
    failure('Invalid value for --enabled. Use "true" or "false"')
    return
  }

  const filtersRequested = options.projects !== undefined || options.sources !== undefined
  const updated = await withSpinner('Updating notification route...', async () => {
    // A server without route filters would drop them and apply the rest
    // (destinations, enabled) to a route for every project: change nothing
    // unless the server is known to store them. The same server ignores the
    // version the change is meant for, and would apply it to whatever the
    // route is by now.
    if (filtersRequested || options.expectedUpdatedAt !== undefined) {
      const support = await probeRouteFilterSupport()
      if (support.kind === 'unsupported') {
        throw new Error(
          `${filtersRequested ? ROUTE_FILTERS_UNSUPPORTED : EXPECTED_VERSION_UNSUPPORTED} Route ${id} was not changed.`
        )
      }
      if (support.kind === 'unknown') {
        throw new Error(
          `Could not confirm that this Temps server supports ${filtersRequested ? 'route filters' : '--expected-updated-at'} (${support.reason}). Route ${id} was not changed; checking needs permission to read notification routes.`
        )
      }
    }
    const { data, error } = await updateNotificationRoute({
      client,
      path: { id },
      body: {
        name: options.name ?? undefined,
        min_severity: options.minSeverity ?? undefined,
        max_severity: options.maxSeverity ?? undefined,
        provider_ids: options.providerIds ? parseProviderIds(options.providerIds) : undefined,
        projects: options.projects !== undefined ? parseRouteProjects(options.projects) : undefined,
        sources: options.sources !== undefined ? parseRouteSources(options.sources) : undefined,
        enabled: parsedEnabled ?? undefined,
        expected_updated_at: options.expectedUpdatedAt ?? undefined,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    if (!filtersRequested || !data || routeHasFilters(data)) {
      return data
    }
    // The server confirmed route filters, then dropped them (it changed
    // under the probe) and saved the rest: the route forwards every project,
    // possibly to new destinations. Disable it rather than leave it
    // delivering what it was meant to narrow.
    if (!data.enabled) {
      throw new Error(`${ROUTE_FILTERS_UNSUPPORTED} Route ${data.id} is disabled; its other changes were saved.`)
    }
    const { error: disableError } = await updateNotificationRoute({
      client,
      path: { id: data.id },
      body: { enabled: false },
    })
    throw new Error(
      disableError
        ? `${ROUTE_FILTERS_UNSUPPORTED} Route ${data.id} still forwards every project and could not be disabled: ${getErrorMessage(disableError) ?? 'no response'}. Disable it with: temps notifications routes update --id ${data.id} --enabled false`
        : `${ROUTE_FILTERS_UNSUPPORTED} Route ${data.id} was disabled so it does not forward every project; its other changes were saved.`
    )
  })

  if (options.json && updated) {
    json(updated)
    return
  }

  success(`Notification route "${updated?.name ?? options.id}" updated successfully`)
}

async function removeRoute(options: RouteRemoveOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid route ID')
    return
  }

  const { data: route, error: getError } = await getNotificationRoute({ client, path: { id } })
  if (getError || !route) {
    failure(`Route ${options.id} not found`)
    return
  }

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    const confirmed = await promptConfirm({
      message: `Remove notification route "${route.name}"?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Removing route...', async () => {
    const { error } = await deleteNotificationRoute({ client, path: { id } })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Notification route removed')
}
