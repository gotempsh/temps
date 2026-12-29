// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { registerRestoreCommands } from './restore.js'
import { registerImportDataCommands } from './import-data.js'
import { registerWalHealthCommands } from './wal-health.js'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  listServices,
  createService,
  getService,
  getServiceBySlug,
  getServiceClusterDns,
  deleteService,
  startService,
  stopService,
  retryCluster,
  getServiceTypes,
  getServiceTypeParameters,
  listServiceProjects,
  updateService,
  upgradeService,
  repointContinuousArchiveSource,
  importExternalService,
  linkServiceToProject,
  unlinkServiceFromProject,
  getServiceEnvironmentVariables,
  getServiceEnvironmentVariable,
  getProjectBySlug,
  externalServiceMetricsGetRange,
  externalServiceMetricsGetLatest,
  externalServiceMetricsStatus,
  externalServiceMetricsByDatabase,
  externalServiceMetricsToggle,
  externalServiceMetricsGetAlertRules,
  externalServiceMetricsCreateAlertRule,
  externalServiceMetricsUpdateAlertRule,
  externalServiceMetricsDeleteAlertRule,
} from '../../api/sdk.gen.js'
import type {
  CreatableServiceTypeRoute,
  ExternalServiceInfo,
  RemovalWithKeptVolumes,
  ServiceClusterDnsStatus,
  ServiceTypeRoute,
  ServiceAlertRuleResponse,
  MetricDataPoint,
} from '../../api/types.gen.js'
import { requireProjectSlug } from '../../config/resolve-project.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'
import { sanitizeTerminalText } from '../../ui/terminal.js'
import { promptText, promptSelect, promptConfirm } from '../../ui/prompts.js'
import { newline, header, icons, json, colors, success, info, warning, keyValue, failure, cancelled } from '../../ui/output.js'
import { parseIntegerFlag } from '../../lib/command-kit.js'
import { ValidationError } from '../../utils/errors.js'
import type { ClusterMemberRequest, DatabaseProvisioningMode } from '../../api/types.gen.js'

const SERVICE_TYPE_LABELS: Record<ServiceTypeRoute, string> = {
  postgres: 'PostgreSQL',
  mongodb: 'MongoDB',
  mariadb: 'MariaDB',
  redis: 'Redis',
  s3: 'MinIO (S3)',
  kv: 'KV',
  blob: 'Blob',
  minio: 'MinIO',
  rustfs: 'RustFS',
}

// Default parameters for each service type when using automation mode (-y)
// These match the backend's required fields + sensible defaults
const SERVICE_TYPE_DEFAULTS: Record<string, Record<string, unknown>> = {
  postgres: { database: 'myapp', username: 'postgres' },
  mongodb: { database: 'myapp', username: 'mongoadmin' },
  redis: {},
  s3: {},
}

// JSON Schema → interactive prompt parameters
interface SchemaProperty {
  type?: string | string[]
  description?: string
  default?: unknown
  example?: unknown
  enum?: string[]
}

interface JsonSchema {
  type?: string
  title?: string
  properties?: Record<string, SchemaProperty>
  required?: string[]
  readonly?: string[]
}

interface PromptParam {
  name: string
  label: string
  description?: string
  default_value?: unknown
  required: boolean
  readonly: boolean
  enum_values?: string[]
  param_type: string
}

/**
 * The scalar type of a schema property: the first non-null entry of a
 * `["string", "null"]` style union, `string` when untyped.
 */
function scalarSchemaType(type: string | string[] | undefined): string {
  if (Array.isArray(type)) return type.find((t) => t !== 'null') ?? 'string'
  return type ?? 'string'
}

export function schemaToPromptParams(schema: JsonSchema): PromptParam[] {
  if (!schema?.properties) return []
  const required = new Set(schema.required ?? [])
  const readonly = new Set(schema.readonly ?? [])
  return (
    Object.entries(schema.properties)
      // Object-valued parameters (the `env` overrides map) cannot be answered
      // with a single text prompt; they have dedicated flags (--env).
      .filter(([, prop]) => scalarSchemaType(prop.type) !== 'object')
      .map(([name, prop]) => ({
        name,
        label: name.replace(/_/g, ' ').replace(/\b\w/g, c => c.toUpperCase()),
        description: prop.description,
        default_value: prop.default ?? prop.example,
        required: required.has(name),
        readonly: readonly.has(name),
        enum_values: prop.enum,
        // Nullable unions (`["integer", "null"]`) keep being answered as
        // text, as before; only the object filter above reads through them.
        param_type: typeof prop.type === 'string' ? prop.type : 'string',
      }))
  )
}

/**
 * Parse repeatable --set key=value pairs into a Record.
 * Supports type coercion: numbers → number, true/false → boolean, rest → string.
 */
export function parseSetPairs(pairs: string[]): Record<string, unknown> {
  const result: Record<string, unknown> = {}
  for (const pair of pairs) {
    const eqIdx = pair.indexOf('=')
    if (eqIdx === -1) {
      throw new Error(`Invalid parameter "${pair}". Expected format: key=value`)
    }
    const key = pair.slice(0, eqIdx).trim()
    const raw = pair.slice(eqIdx + 1)
    if (!key) {
      throw new Error(`Invalid parameter "${pair}". Key cannot be empty`)
    }
    // Type coercion
    if (raw === 'true') result[key] = true
    else if (raw === 'false') result[key] = false
    else if (raw === '0') result[key] = 0
    else if (raw !== '' && !isNaN(Number(raw)) && !raw.startsWith('0')) result[key] = Number(raw)
    else result[key] = raw
  }
  return result
}

/** Collect repeatable --set values into an array */
function collectSet(value: string, previous: string[]): string[] {
  return previous.concat([value])
}

interface CreateOptions {
  type?: string
  name?: string
  set?: string[]
  env?: string[]
  backend?: string
  bucket?: string[]
  node?: string
  topology?: string
  member?: string[]
  yes?: boolean
}

const S3_BACKENDS = ['rustfs', 'garage']
const S3_SERVICE_TYPES = ['s3', 'blob']

/**
 * Fold --backend / repeatable --bucket into the service parameters. They are
 * only meaningful for S3-compatible services, and win over a conflicting
 * --set so the dedicated flag is never silently ignored.
 */
export function applyS3Flags(
  serviceType: string,
  parameters: Record<string, unknown>,
  options: { backend?: string; bucket?: string[] }
): Record<string, unknown> {
  const backend = options.backend?.trim().toLowerCase()
  const buckets = (options.bucket ?? []).map((b) => b.trim()).filter((b) => b !== '')
  if (!backend && buckets.length === 0) return parameters
  if (!S3_SERVICE_TYPES.includes(serviceType)) {
    throw new Error(
      `--backend and --bucket only apply to S3-compatible services (${S3_SERVICE_TYPES.join(', ')}), not "${serviceType}"`
    )
  }
  const result = { ...parameters }
  if (backend) {
    if (!S3_BACKENDS.includes(backend)) {
      throw new Error(`Unknown --backend "${options.backend}". Available: ${S3_BACKENDS.join(', ')}`)
    }
    result.backend = backend
  }
  if (buckets.length > 0) {
    result.buckets = buckets
  }
  return result
}

/**
 * Build the `env` parameter (container environment overrides) from
 * repeatable --env KEY=VALUE, --unset-env KEY and --clear-env.
 *
 * The server merges `env` into the stored overrides: a value sets a variable,
 * null removes it, and `env: null` clears every override. Returns undefined
 * when no flag was given, so the stored overrides are left alone. Values are
 * always sent as strings (no --set style coercion: `0123` stays `0123`).
 */
export function buildEnvOverrides(options: {
  env?: string[]
  unsetEnv?: string[]
  clearEnv?: boolean
}): Record<string, string | null> | null | undefined {
  const env = options.env ?? []
  const unset = options.unsetEnv ?? []
  if (options.clearEnv) {
    if (env.length > 0 || unset.length > 0) {
      throw new Error('--clear-env cannot be combined with --env or --unset-env')
    }
    return null
  }
  if (env.length === 0 && unset.length === 0) return undefined
  // Null prototype, so a name such as `__proto__` or `constructor` is an
  // ordinary own key rather than a prototype lookup or setter.
  const result: Record<string, string | null> = Object.create(null)
  // Errors name the argument's position, never its text: a mistyped
  // `--env API_TOKEN:value` would otherwise print the secret to the
  // terminal or a CI log.
  for (const [index, pair] of env.entries()) {
    const eqIdx = pair.indexOf('=')
    if (eqIdx === -1) {
      throw new Error(`Invalid --env #${index + 1}: expected KEY=VALUE`)
    }
    const key = pair.slice(0, eqIdx).trim()
    if (!key) {
      throw new Error(`Invalid --env #${index + 1}: the key before "=" is empty`)
    }
    result[key] = pair.slice(eqIdx + 1)
  }
  for (const raw of unset) {
    const key = raw.trim()
    if (!key) {
      throw new Error('--unset-env needs a variable name')
    }
    if (Object.hasOwn(result, key)) {
      throw new Error(`"${key}" is both set with --env and removed with --unset-env`)
    }
    result[key] = null
  }
  return result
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

interface StartStopOptions {
  id: string
}

interface RetryOptions {
  id: string
  member?: string[]
}

interface ProjectsOptions {
  id: string
  json?: boolean
}

interface UpdateOptions {
  id: string
  name?: string
  set?: string[]
  env?: string[]
  unsetEnv?: string[]
  clearEnv?: boolean
}

interface UpgradeOptions {
  id: string
  version?: string
}

interface RepointContinuousArchiveSourceOptions {
  id: string
  s3Source: string
}

interface ImportOptions {
  type?: string
  name?: string
  containerId?: string
  set?: string[]
  version?: string
  yes?: boolean
}

interface LinkOptions {
  id: string
  project?: string
  databaseMode?: string
  databaseName?: string
  envAlias?: string[]
}

interface UnlinkOptions {
  id: string
  project?: string
  force?: boolean
  yes?: boolean
}

interface EnvOptions {
  id: string
  project?: string
  json?: boolean
}

interface EnvVarOptions {
  id: string
  project?: string
  var: string
  json?: boolean
}

/** Resolve project slug (from flag, .temps/config.json, env, global) → project ID */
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

export function registerServicesCommands(program: Command): void {
  const services = program
    .command('services')
    .alias('svc')
    .description('Manage external services (databases, caches, storage)')

  services
    .command('list')
    .alias('ls')
    .description('List all external services')
    .option('--json', 'Output in JSON format')
    .action(listServicesAction)

  services
    .command('create')
    .alias('add')
    .description('Create a new external service')
    .option('-t, --type <type>', 'Service type (postgres, mongodb, redis, s3)')
    .option('-n, --name <name>', 'Service name')
    .option('-s, --set <key=value>', 'Set a parameter (repeatable)', collectSet, [])
    .option(
      '-e, --env <KEY=VALUE>',
      'Container environment override (repeatable, e.g. TZ=Europe/Madrid). Variables Temps manages (credentials, ports, data paths, proxies, TEMPS_*) are refused with the reason',
      collectSet,
      [],
    )
    .option('--backend <backend>', 'S3 storage engine: rustfs (default) or garage (s3/blob only)')
    .option('--bucket <name>', 'Bucket to create (repeatable, s3/blob only; the first is S3_BUCKET)', collectSet, [])
    .option('--node <id>', 'Worker node to run the service on (default: the control plane)')
    .option('--topology <topology>', 'standalone (default) or cluster (highly available, several members)')
    .option(
      '--member <role[@node]>',
      'With --topology cluster: a member, monitor, primary or replica, optionally on a node id (repeatable; exactly one monitor)',
      collectSet,
      [],
    )
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(createServiceAction)

  services
    .command('show')
    .description('Show service details')
    .requiredOption('--id <id>', 'Service ID')
    .option('--json', 'Output in JSON format')
    .action(showService)

  services
    .command('remove')
    .alias('rm')
    .description('Remove a service')
    .requiredOption('--id <id>', 'Service ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeService)

  services
    .command('start')
    .description('Start a stopped service')
    .requiredOption('--id <id>', 'Service ID')
    .action(startServiceAction)

  services
    .command('stop')
    .description('Stop a running service')
    .requiredOption('--id <id>', 'Service ID')
    .action(stopServiceAction)

  services
    .command('retry')
    .description('Retry creating a cluster service whose creation failed')
    .requiredOption('--id <id>', 'Service ID')
    .option(
      '--member <role[@node]>',
      'Members to create instead of the original ones: monitor, primary or replica, optionally on a node id (repeatable)',
      collectSet,
      [],
    )
    .action(retryServiceAction)

  const typesCmd = services
    .command('types')
    .description('List available service types')
    .option('--json', 'Output in JSON format')
    .action(listServiceTypes)

  typesCmd
    .command('info <type>')
    .description('Show parameters schema for a service type (useful for automation)')
    .option('--json', 'Output as raw JSON schema (default)')
    .action(showServiceTypeInfo)

  services
    .command('projects')
    .description('List projects linked to a service')
    .requiredOption('--id <id>', 'Service ID')
    .option('--json', 'Output in JSON format')
    .action(listLinkedProjects)

  services
    .command('update')
    .description('Update a service')
    .requiredOption('--id <id>', 'Service ID')
    .option('-n, --name <name>', 'Docker image name (e.g., postgres:18-alpine)')
    .option('-s, --set <key=value>', 'Set a parameter (repeatable)', collectSet, [])
    .option(
      '-e, --env <KEY=VALUE>',
      'Set a container environment override (repeatable, e.g. TZ=Europe/Madrid). Temps recreates a container on the control plane to apply it, and refuses when the new one would not see its data. It does not recreate one on a worker node',
      collectSet,
      [],
    )
    .option('--unset-env <KEY>', 'Remove a container environment override (repeatable)', collectSet, [])
    .option('--clear-env', 'Remove every container environment override')
    .action(updateServiceAction)

  services
    .command('upgrade')
    .description('Upgrade a service to a newer version')
    .requiredOption('--id <id>', 'Service ID')
    .option('-v, --version <version>', 'Docker image to upgrade to (e.g., postgres:18-alpine)')
    .action(upgradeServiceAction)

  services
    .command('repoint-continuous-archive-source')
    .description(
      "Repoint a Postgres/MariaDB service's continuous archiving (WAL-G, or MariaDB's binlog " +
        'shipper) to a different S3 source. Data archived before this call stays under the ' +
        'previous source and will no longer be verifiable or replayable once archiving points ' +
        'at the new one.',
    )
    .requiredOption('--id <id>', 'Service ID')
    .requiredOption('--s3-source <id>', 'S3 source ID to point continuous archiving at')
    .action(repointContinuousArchiveSourceAction)

  services
    .command('import')
    .description('Import an existing external service')
    .option('-t, --type <type>', 'Service type (postgres, mongodb, redis, s3)')
    .option('-n, --name <name>', 'Service name')
    .option('--container-id <id>', 'Container ID or name to import')
    .option('-s, --set <key=value>', 'Set a parameter (repeatable)', collectSet, [])
    .option('--version <version>', 'Optional version override')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(importServiceAction)

  services
    .command('link')
    .description('Link a service to a project')
    .requiredOption('--id <id>', 'Service ID')
    .option('-p, --project <slug>', 'Project slug (auto-detected from .temps/config.json)')
    .option(
      '--database-mode <mode>',
      'Which database deployments get: project (one per project), project_environment (one per environment) or custom',
    )
    .option('--database-name <name>', 'With --database-mode custom: the exact database name')
    .option(
      '--env-alias <APP_NAME=INJECTED_NAME>',
      'Also inject a variable under the name the app reads, e.g. DATABASE_URL=POSTGRES_URL (repeatable)',
      (value: string, previous: string[] = []) => [...previous, value],
    )
    .action(linkServiceAction)

  services
    .command('unlink')
    .description('Unlink a service from a project')
    .requiredOption('--id <id>', 'Service ID')
    .option('-p, --project <slug>', 'Project slug (auto-detected from .temps/config.json)')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(unlinkServiceAction)

  services
    .command('connect <name>')
    .description('Get connection info for a service by name or slug')
    .option('-p, --project <slug>', 'Project slug (auto-detected from .temps/config.json)')
    .option('--json', 'Output in JSON format')
    .action(connectAction)

  services
    .command('env')
    .description('Show environment variables for a linked service')
    .requiredOption('--id <id>', 'Service ID')
    .option('-p, --project <slug>', 'Project slug (auto-detected from .temps/config.json)')
    .option('--json', 'Output in JSON format')
    .action(envAction)

  services
    .command('env-var')
    .description('Get a specific environment variable')
    .requiredOption('--id <id>', 'Service ID')
    .option('-p, --project <slug>', 'Project slug (auto-detected from .temps/config.json)')
    .requiredOption('--var <name>', 'Environment variable name')
    .option('--json', 'Output in JSON format')
    .action(envVarAction)

  services
    .command('logs')
    .description('View persisted logs for an external service')
    .requiredOption('--id <id>', 'Service ID')
    .option(
      '--from <datetime>',
      'Start of time range. ISO 8601 timestamp or a relative duration like "1h", "24h", "7d" (default: 24h ago)',
    )
    .option(
      '--to <datetime>',
      'End of time range. ISO 8601 timestamp (default: now)',
    )
    .option(
      '-l, --level <levels>',
      'Comma-separated log levels to include: ERROR,WARN,INFO,DEBUG,TRACE',
    )
    .option(
      '-n, --tail <lines>',
      'Maximum number of log lines to fetch (default: 200, max: 1000)',
      '200',
    )
    .option('-t, --text <query>', 'Filter log lines by text (case-insensitive)')
    .option('--json', 'Output raw JSON instead of formatted lines')
    .action(serviceLogsAction)

  services
    .command('slow-queries')
    .description('Show slowest PostgreSQL queries from pg_stat_statements')
    .requiredOption('--id <id>', 'Service ID')
    .option('--page <n>', 'Page number (1-based, default: 1)', '1')
    .option('--page-size <n>', 'Rows per page (1–100, default: 20)', '20')
    .option(
      '--sort-by <column>',
      'Sort column: calls, total_exec_time_ms, mean_exec_time_ms, rows, cache_hit_ratio (default: mean_exec_time_ms)',
    )
    .option('--sort-order <order>', 'Sort direction: asc or desc (default: desc)')
    .option('--json', 'Output raw JSON instead of a formatted table')
    .action(serviceSlowQueriesAction)

  services
    .command('enable-pg-stat-statements')
    .description(
      'Enable pg_stat_statements on a standalone Postgres service by restarting its container (drops active connections briefly)',
    )
    .requiredOption('--id <id>', 'Service ID')
    .option('-y, --yes', 'Skip the restart confirmation prompt (for automation)')
    .action(serviceEnablePgStatStatementsAction)

  const metrics = services
    .command('metrics')
    .description('Resource and engine metrics for a database/cache/storage service')

  metrics
    .command('latest')
    .description('Show the most recent value of every tracked metric')
    .requiredOption('--id <id>', 'Service ID')
    .option('--json', 'Output in JSON format')
    .action(serviceMetricsLatestAction)

  metrics
    .command('range')
    .description('Show a time-series range for a single metric')
    .requiredOption('--id <id>', 'Service ID')
    .requiredOption('-m, --metric <name>', 'Metric name, e.g. "pg.connections_active"')
    .option('-r, --range <window>', 'Time window: 1h, 6h, 24h, 7d (default: 24h)')
    .option('--json', 'Output raw JSON instead of a formatted table')
    .action(serviceMetricsRangeAction)

  metrics
    .command('status')
    .description('Show when metrics were last received for a service')
    .requiredOption('--id <id>', 'Service ID')
    .option('--json', 'Output in JSON format')
    .action(serviceMetricsStatusAction)

  metrics
    .command('by-database')
    .description('Per-database metric breakdown (PostgreSQL services only)')
    .requiredOption('--id <id>', 'Service ID')
    .option('--json', 'Output in JSON format')
    .action(serviceMetricsByDatabaseAction)

  metrics
    .command('enable')
    .description('Enable metric collection for a service (seeds default alert rules)')
    .requiredOption('--id <id>', 'Service ID')
    .action(serviceMetricsEnableAction)

  metrics
    .command('disable')
    .description('Disable metric collection for a service')
    .requiredOption('--id <id>', 'Service ID')
    .action(serviceMetricsDisableAction)

  const alertRules = metrics
    .command('alert-rules')
    .description('Manage monitoring alert rules for a service')

  alertRules
    .command('list')
    .alias('ls')
    .description('List alert rules for a service')
    .requiredOption('--id <id>', 'Service ID')
    .option('--json', 'Output in JSON format')
    .action(serviceMetricsAlertRulesListAction)

  alertRules
    .command('create')
    .alias('add')
    .description('Create an alert rule for a service')
    .requiredOption('--id <id>', 'Service ID')
    .requiredOption('-n, --name <name>', 'Alert rule name')
    .requiredOption('-m, --metric <name>', 'Metric name, e.g. "pg.connections_active"')
    .requiredOption('-c, --comparator <op>', 'Comparator: >, <, >=, <=')
    .requiredOption('-t, --threshold <n>', 'Threshold value that triggers the alert')
    .option('-s, --severity <level>', 'warning or critical (default: warning)')
    .option('--for-duration <secs>', 'Seconds the breach must persist before firing (default: 0)')
    .option('--disabled', 'Create the rule disabled')
    .option('--json', 'Output in JSON format')
    .action(serviceMetricsAlertRulesCreateAction)

  alertRules
    .command('update')
    .description('Update an existing alert rule')
    .requiredOption('--id <id>', 'Service ID')
    .requiredOption('--rule-id <id>', 'Alert rule ID')
    .option('-n, --name <name>', 'Alert rule name')
    .option('-m, --metric <name>', 'Metric name')
    .option('-c, --comparator <op>', 'Comparator: >, <, >=, <=')
    .option('-t, --threshold <n>', 'Threshold value')
    .option('-s, --severity <level>', 'warning or critical')
    .option('--for-duration <secs>', 'Seconds the breach must persist before firing')
    .option('--enable', 'Enable the rule')
    .option('--disable', 'Disable the rule')
    .option('--json', 'Output in JSON format')
    .action(serviceMetricsAlertRulesUpdateAction)

  alertRules
    .command('remove')
    .alias('rm')
    .description('Delete an alert rule')
    .requiredOption('--id <id>', 'Service ID')
    .requiredOption('--rule-id <id>', 'Alert rule ID')
    .option('-y, --yes', 'Skip confirmation prompt')
    .action(serviceMetricsAlertRulesRemoveAction)

  // Restore-related commands: capabilities, list backups on an S3 source,
  // kick off a restore (in-place / clone / PITR), show / list runs.
  registerRestoreCommands(services)
  registerImportDataCommands(services)

  // Live WAL / archive_command diagnostics for PostgreSQL services.
  registerWalHealthCommands(services)
}

async function listServicesAction(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  const services = await withSpinner('Fetching services...', async () => {
    const { data, error } = await listServices({ client })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(services)
    return
  }

  newline()
  header(`${icons.info} External Services (${services.length})`)

  if (services.length === 0) {
    info('No external services configured')
    info('Run: temps services create --type postgres --name my-db')
    newline()
    return
  }

  const columns: TableColumn<ExternalServiceInfo>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Type', accessor: (s) => SERVICE_TYPE_LABELS[s.service_type] || s.service_type },
    { header: 'Version', accessor: (s) => s.version || '-' },
    { header: 'Status', key: 'status', color: (v) => statusBadge(v) },
  ]

  printTable(services, columns, { style: 'minimal' })
  newline()
}

const CLUSTER_ROLES = ['monitor', 'primary', 'replica']

/** `--node`, `--topology` and `--member` as request fields, checked before anything is sent. */
export function servicePlacement(options: Pick<CreateOptions, 'node' | 'topology' | 'member'>): {
  node_id?: number
  topology?: string
  members?: ClusterMemberRequest[]
} {
  const placement: { node_id?: number; topology?: string; members?: ClusterMemberRequest[] } = {}
  if (options.node !== undefined) placement.node_id = parseIntegerFlag(options.node, '--node', 1)
  if (options.topology !== undefined) {
    if (options.topology !== 'standalone' && options.topology !== 'cluster') {
      throw new ValidationError(`--topology must be standalone or cluster, got "${options.topology}"`)
    }
    placement.topology = options.topology
  }
  const members = options.member ?? []
  if (members.length > 0) {
    if (placement.topology !== 'cluster') throw new ValidationError('--member needs --topology cluster')
    placement.members = members.map((value) => {
      const [role, node] = value.split('@')
      if (!role || !CLUSTER_ROLES.includes(role)) {
        throw new ValidationError(`--member ${value}: the role must be one of ${CLUSTER_ROLES.join(', ')}`)
      }
      return node === undefined ? { role } : { role, node_id: parseIntegerFlag(node, `--member ${value}`, 1) }
    })
  }
  return placement
}

async function createServiceAction(options: CreateOptions): Promise<void> {
  const placement = servicePlacement(options)
  await requireAuth()
  await setupClient()

  // Get available service types
  const types = await withSpinner('Fetching service types...', async () => {
    const { data, error } = await getServiceTypes({ client })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (types.length === 0) {
    failure('No service types available')
    return
  }

  let serviceType: CreatableServiceTypeRoute
  let name: string
  let parameters: Record<string, unknown> = {}

  const hasSetParams = options.set && options.set.length > 0
  const hasS3Flags = Boolean(options.backend) || (options.bucket?.length ?? 0) > 0
  const hasEnvFlags = (options.env?.length ?? 0) > 0

  // Automation mode: -y with type+name, OR type+name+set (explicit params = no need for -y)
  const isAutomation = (options.yes && options.type && options.name) ||
    (options.type && options.name && (hasSetParams || hasS3Flags || hasEnvFlags))

  if (isAutomation) {
    // Validate service type
    if (!types.includes(options.type as ServiceTypeRoute)) {
      failure(`Invalid service type: ${options.type}. Available: ${types.join(', ')}`)
      return
    }
    serviceType = options.type as CreatableServiceTypeRoute
    name = options.name!

    // Parse --set key=value pairs if provided, otherwise use smart defaults
    if (hasSetParams) {
      try {
        parameters = parseSetPairs(options.set!)
      } catch (e) {
        failure((e as Error).message)
        return
      }
    } else {
      // Apply default parameters for this service type (e.g., database/username for postgres)
      parameters = { ...(SERVICE_TYPE_DEFAULTS[serviceType] ?? {}) }
    }
    try {
      parameters = applyS3Flags(serviceType, parameters, options)
      const env = buildEnvOverrides({ env: options.env })
      if (env) {
        parameters.env = env
      }
    } catch (e) {
      failure((e as Error).message)
      return
    }
  } else {
    // Interactive mode — use --type and --name if provided, prompt for the rest
    if (options.type) {
      if (!types.includes(options.type as ServiceTypeRoute)) {
        failure(`Invalid service type: ${options.type}. Available: ${types.join(', ')}`)
        return
      }
      serviceType = options.type as CreatableServiceTypeRoute
      info(`Service type: ${colors.bold(SERVICE_TYPE_LABELS[serviceType] || serviceType)}`)
    } else {
      serviceType = await promptSelect({
        message: 'Service type',
        choices: types.map(t => ({
          name: SERVICE_TYPE_LABELS[t] || t,
          value: t,
        })),
      }) as CreatableServiceTypeRoute
    }

    if (options.name) {
      name = options.name
    } else {
      name = await promptText({
        message: 'Service name',
        default: `my-${serviceType}`,
        required: true,
      })
    }

    // Get parameters schema for the service type (returns JSON Schema)
    try {
      parameters = applyS3Flags(serviceType, parameters, options)
      const env = buildEnvOverrides({ env: options.env })
      if (env) {
        parameters.env = env
      }
    } catch (e) {
      failure((e as Error).message)
      return
    }

    // Describe the engine the user asked for, so defaults match what is created
    const { data: typeInfo } = await getServiceTypeParameters({
      client,
      path: { service_type: serviceType },
      query: parameters.backend ? { backend: String(parameters.backend) } : undefined,
    })

    const schema = typeInfo as JsonSchema | undefined
    const promptParams = schemaToPromptParams(schema ?? {})
    // Only show user-configurable params (skip readonly ones the backend auto-generates,
    // and anything already supplied through a dedicated flag)
    const configurableParams = promptParams.filter(
      p => (!p.readonly || p.required) && !(p.name in parameters)
    )

    if (configurableParams.length > 0) {
      info(`\nConfigure ${SERVICE_TYPE_LABELS[serviceType] || serviceType} parameters:`)
      newline()

      for (const param of configurableParams) {
        // Skip non-required params that have defaults — use the default automatically
        if (param.default_value !== undefined && !param.required) {
          const useDefault = await promptConfirm({
            message: `${param.label}${param.description ? ` (${param.description})` : ''}: Use default "${param.default_value}"?`,
            default: true,
          })
          if (useDefault) {
            parameters[param.name] = param.default_value
            continue
          }
        }

        let value: string | undefined

        if (param.enum_values && param.enum_values.length > 0) {
          value = await promptSelect({
            message: param.label,
            choices: param.enum_values.map((v: string) => ({ name: v, value: v })),
          })
        } else {
          value = await promptText({
            message: `${param.label}${param.description ? ` (${param.description})` : ''}`,
            default: param.default_value?.toString() ?? '',
            required: param.required,
          })
        }

        if (value) {
          if (param.param_type === 'integer' || param.param_type === 'number') {
            parameters[param.name] = parseInt(value, 10)
          } else if (param.param_type === 'boolean') {
            parameters[param.name] = value.toLowerCase() === 'true'
          } else {
            parameters[param.name] = value
          }
        }
      }
    }
  }

  await withSpinner(`Creating ${SERVICE_TYPE_LABELS[serviceType] || serviceType} service...`, async () => {
    const { error } = await createService({
      client,
      body: {
        name,
        service_type: serviceType,
        parameters,
        ...placement,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`${SERVICE_TYPE_LABELS[serviceType] || serviceType} service "${name}" created successfully`)
  info('The service is starting up...')
  info('Run: temps services list to check the status')
}

async function showService(options: ShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  const details = await withSpinner('Fetching service details...', async () => {
    const { data, error } = await getService({
      client,
      path: { id },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Service ${options.id} not found`)
    }
    return data
  })

  if (options.json) {
    json(details)
    return
  }

  const service = details.service
  newline()
  header(`${icons.info} ${service.name}`)
  keyValue('ID', service.id)
  keyValue('Type', SERVICE_TYPE_LABELS[service.service_type] || service.service_type)
  keyValue('Version', service.version || 'N/A')
  keyValue('Status', statusBadge(service.status))
  for (const line of failureHint(service)) info(line)
  if (service.connection_info) {
    keyValue('Connection', colors.muted(service.connection_info))
  }
  const [dnsHeadline, ...dnsDetails] = clusterDnsHint(await readClusterDns(id))
  if (dnsHeadline !== undefined) {
    warning(dnsHeadline)
    for (const line of dnsDetails) info(line)
  }
  keyValue('Created', new Date(service.created_at).toLocaleString())
  keyValue('Updated', new Date(service.updated_at).toLocaleString())
  if (service.continuous_archive_s3_source_id != null) {
    keyValue('Continuous archive S3 source', String(service.continuous_archive_s3_source_id))
    if (service.continuous_archive_pinned_at) {
      keyValue('  pinned at', new Date(service.continuous_archive_pinned_at).toLocaleString())
    }
    info('Change with: temps services repoint-continuous-archive-source --id <id> --s3-source <id>')
  }

  if (details.current_parameters && Object.keys(details.current_parameters).length > 0) {
    newline()
    header('Parameters')
    for (const [key, value] of Object.entries(details.current_parameters)) {
      keyValue(key, value)
    }
  }
  newline()
}

async function removeService(options: RemoveOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  // Get service details first
  const { data: details, error: getError } = await getService({
    client,
    path: { id },
  })

  if (getError || !details) {
    failure(`Service ${options.id} not found`)
    return
  }

  const service = details.service
  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    warning(`This will permanently delete the service and all its data!`)
    const confirmed = await promptConfirm({
      message: `Remove service "${service.name}" (${SERVICE_TYPE_LABELS[service.service_type] || service.service_type})?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  const removal = await withSpinner('Removing service...', async () => {
    const { data, error } = await deleteService({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success('Service removed')
  for (const line of keptVolumeLines(removal)) warning(line)
}

/**
 * One line for each data volume of a cluster that its removal left on its host.
 * Nothing in Temps lists them afterwards. An ordinary removal has no body.
 */
export function keptVolumeLines(removal: RemovalWithKeptVolumes | void | null): string[] {
  return (removal?.kept_volumes ?? []).map((volume) => {
    const place = volume.node_id == null ? 'the control plane' : `node ${volume.node_id}`
    return sanitizeTerminalText(`Volume ${volume.volume_name} was left on ${place}. ${volume.reason}`)
  })
}

async function startServiceAction(options: StartStopOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  await withSpinner('Starting service...', async () => {
    const { error } = await startService({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Service started')
  info(`Run: temps services show --id ${options.id} to check the status`)
}

/**
 * What a failed service says about its failure, and for a cluster how to
 * retry it. The status itself is shown as the server reports it: `creating`
 * and `failed` used to both read as "pending".
 */
/**
 * Whether the service's container resolves overlay addresses, or `undefined`
 * when that cannot be read: `show` still prints the rest.
 */
async function readClusterDns(id: number): Promise<ServiceClusterDnsStatus | undefined> {
  const { data, error } = await getServiceClusterDns({ client, path: { id } })
  if (error || !data) return undefined
  return data
}

/**
 * The warning `show` prints for a container that cannot resolve overlay
 * addresses: the server's reason (naming the service and the node), then
 * what fixes it. Empty when there is nothing to fix.
 */
export function clusterDnsHint(status: ServiceClusterDnsStatus | undefined): string[] {
  if (!status) return []
  const reason = sanitizeTerminalText(status.reason ?? '')
  switch (status.state) {
    case 'created_before_cluster_dns':
      return [reason, ...clusterDnsFix(status)]
    case 'ready':
    case 'disabled':
    case 'not_needed':
    case 'unknown':
      return []
  }
}

/**
 * The fix line for a container without the cluster resolver, per server
 * `action`. With no action the server's reason says what to do: it sends none
 * when a new container would not see the data, or when that was not checked.
 */
function clusterDnsFix(status: ServiceClusterDnsStatus): string[] {
  switch (status.action) {
    case 'stop_and_start_service':
      return [
        `Fix: stop and start the service to recreate the container (data is kept): temps services stop --id ${status.service_id}, then temps services start --id ${status.service_id}.`,
      ]
    case 'recreate_container':
      return [
        'Fix: recreate the container, mounting its existing data volume at the same path, with the same PGDATA. Restarting it (temps services stop, then start) keeps the old resolver. Dump the database first.',
      ]
    case null:
    case undefined:
      return []
  }
}

export function failureHint(service: Pick<ExternalServiceInfo, 'id' | 'status' | 'error_message' | 'topology'>): string[] {
  if (service.status !== 'failed') return []
  const lines: string[] = []
  if (service.error_message) lines.push(`Error: ${sanitizeTerminalText(service.error_message)}`)
  if (service.topology === 'cluster') lines.push(`Run: temps services retry --id ${service.id} to create it again`)
  return lines
}

async function retryServiceAction(options: RetryOptions): Promise<void> {
  const id = parseIntegerFlag(options.id, '--id', 1)
  // Checked before any request, like `create`.
  const { members } = servicePlacement({ topology: 'cluster', member: options.member })

  await requireAuth()
  await setupClient()

  await withSpinner('Retrying cluster creation...', async () => {
    const { error } = await retryCluster({
      client,
      path: { id },
      // Without members the server reuses the ones recorded for the service.
      body: members && members.length > 0 ? { members } : {},
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Cluster creation restarted')
  info(`Run: temps services show --id ${id} to follow it`)
}

async function stopServiceAction(options: StartStopOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  await withSpinner('Stopping service...', async () => {
    const { error } = await stopService({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Service stopped')
}

async function listServiceTypes(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  const types = await withSpinner('Fetching service types...', async () => {
    const { data, error } = await getServiceTypes({ client })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(types)
    return
  }

  newline()
  header(`${icons.info} Available Service Types`)

  for (const t of types) {
    console.log(`  ${colors.bold(SERVICE_TYPE_LABELS[t] || t)} ${colors.muted(`(${t})`)}`)
  }
  newline()
  info(`Run ${colors.bold('services types info <type>')} to see parameters for a specific type`)
}

/** Build an example `services create` command using --set flags with all schema defaults */
export function buildExampleCommand(type: string, schema?: JsonSchema): string {
  const setParts: string[] = []
  if (schema?.properties) {
    for (const [key, prop] of Object.entries(schema.properties)) {
      // Skip params with null defaults (auto-generated like password, port)
      if (prop.default === null || prop.default === undefined) continue
      setParts.push(`--set ${key}=${prop.default}`)
    }
  }
  const setsStr = setParts.length > 0 ? ` ${setParts.join(' ')}` : ''
  return `bunx @temps-sdk/cli services create -t ${type} -n my-${type}${setsStr}`
}

async function showServiceTypeInfo(type: string): Promise<void> {
  await requireAuth()
  await setupClient()

  const { data, error } = await getServiceTypeParameters({
    client,
    path: { service_type: type as ServiceTypeRoute },
  })

  if (error) {
    failure(`Failed to get parameters for "${type}": ${getErrorMessage(error)}`)
    return
  }

  const schema = data as JsonSchema | undefined
  if (!schema?.properties) {
    json({ type, parameters: {}, defaults: SERVICE_TYPE_DEFAULTS[type] ?? {} })
    return
  }

  // Build a clean output for agents: each parameter with its metadata
  const params: Record<string, {
    type: string | string[]
    description?: string
    required: boolean
    readonly: boolean
    default?: unknown
    example?: unknown
  }> = {}

  const requiredKeys = new Set(schema.required ?? [])
  const readonlyKeys = new Set(schema.readonly ?? [])

  for (const [name, prop] of Object.entries(schema.properties)) {
    params[name] = {
      type: prop.type ?? 'string',
      ...(prop.description ? { description: prop.description } : {}),
      required: requiredKeys.has(name),
      readonly: readonlyKeys.has(name),
      ...(prop.default !== undefined ? { default: prop.default } : {}),
      ...(prop.example !== undefined ? { example: prop.example } : {}),
    }
  }

  const output = {
    service_type: type,
    label: SERVICE_TYPE_LABELS[type as ServiceTypeRoute] || type,
    parameters: params,
    defaults: SERVICE_TYPE_DEFAULTS[type] ?? {},
    example_create: buildExampleCommand(type, schema),
  }

  json(output)
}

async function listLinkedProjects(options: ProjectsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  const projects = await withSpinner('Fetching linked projects...', async () => {
    const { data, error } = await listServiceProjects({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(projects)
    return
  }

  newline()
  header(`${icons.info} Linked Projects (${projects.length})`)

  if (projects.length === 0) {
    info('No projects linked to this service')
    newline()
    return
  }

  for (const link of projects) {
    console.log(`  ${colors.bold(link.project.slug)} ${colors.muted(`(ID: ${link.project.id})`)}`)
  }
  newline()
}

async function updateServiceAction(options: UpdateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  let parameters: Record<string, unknown> = {}
  try {
    if (options.set && options.set.length > 0) {
      parameters = parseSetPairs(options.set)
    }
    const env = buildEnvOverrides(options)
    if (env !== undefined) {
      parameters.env = env
    }
  } catch (e) {
    failure((e as Error).message)
    process.exitCode = 1
    return
  }

  await withSpinner('Updating service...', async () => {
    const { error } = await updateService({
      client,
      path: { id },
      body: {
        docker_image: options.name ?? null,
        parameters,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Service updated')
  info(`Run: temps services show --id ${options.id} to check the details`)
}

async function upgradeServiceAction(options: UpgradeOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  let dockerImage: string

  if (options.version) {
    dockerImage = options.version
  } else {
    dockerImage = await promptText({
      message: 'Docker image to upgrade to (e.g., postgres:18-alpine)',
      required: true,
    })
  }

  await withSpinner('Upgrading service...', async () => {
    const { error } = await upgradeService({
      client,
      path: { id },
      body: {
        docker_image: dockerImage,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Service upgrade initiated')
  info(`Run: temps services show --id ${options.id} to check the status`)
}

async function repointContinuousArchiveSourceAction(options: RepointContinuousArchiveSourceOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  const newS3SourceId = parseInt(options.s3Source, 10)
  if (isNaN(newS3SourceId)) {
    failure('Invalid S3 source ID')
    return
  }

  const result = await withSpinner('Repointing continuous archive source...', async () => {
    const { data, error } = await repointContinuousArchiveSource({
      client,
      path: { id },
      body: { new_s3_source_id: newS3SourceId },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success('Continuous archive source repointed')
  if (result) {
    keyValue('Service ID', String(result.service_id))
    keyValue('S3 source', String(result.continuous_archive_s3_source_id))
    keyValue('Pinned at', result.continuous_archive_pinned_at)
  }
}

async function importServiceAction(options: ImportOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  let serviceType: ServiceTypeRoute
  let name: string
  let containerId: string
  let parameters: Record<string, unknown> = {}

  const isAutomation = options.yes && options.type && options.name && options.containerId

  if (isAutomation) {
    // Get available types for validation
    const types = await withSpinner('Fetching service types...', async () => {
      const { data, error } = await getServiceTypes({ client })
      if (error) {
        throw new Error(getErrorMessage(error))
      }
      return data ?? []
    })

    if (!types.includes(options.type as ServiceTypeRoute)) {
      failure(`Invalid service type: ${options.type}. Available: ${types.join(', ')}`)
      return
    }
    serviceType = options.type as ServiceTypeRoute
    name = options.name!
    containerId = options.containerId!

    if (options.set && options.set.length > 0) {
      try {
        parameters = parseSetPairs(options.set)
      } catch (e) {
        failure((e as Error).message)
        return
      }
    }
  } else {
    // Interactive mode
    const types = await withSpinner('Fetching service types...', async () => {
      const { data, error } = await getServiceTypes({ client })
      if (error) {
        throw new Error(getErrorMessage(error))
      }
      return data ?? []
    })

    if (types.length === 0) {
      failure('No service types available')
      return
    }

    serviceType = (options.type as ServiceTypeRoute) ?? await promptSelect({
      message: 'Service type',
      choices: types.map(t => ({
        name: SERVICE_TYPE_LABELS[t] || t,
        value: t,
      })),
    }) as ServiceTypeRoute

    name = options.name ?? await promptText({
      message: 'Service name',
      default: `imported-${serviceType}`,
      required: true,
    })

    containerId = options.containerId ?? await promptText({
      message: 'Container ID or name to import',
      required: true,
    })

    if (options.set && options.set.length > 0) {
      try {
        parameters = parseSetPairs(options.set)
      } catch (e) {
        failure((e as Error).message)
        return
      }
    }
  }

  await withSpinner('Importing service...', async () => {
    const { error } = await importExternalService({
      client,
      body: {
        service_type: serviceType,
        name,
        container_id: containerId,
        parameters,
        version: options.version ?? null,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`Service "${name}" imported successfully`)
  info('Run: temps services list to see all services')
}

const DATABASE_MODES: DatabaseProvisioningMode[] = ['project', 'project_environment', 'custom']

/** `--database-mode` and `--database-name` as link fields. */
export function linkDatabaseFields(options: Pick<LinkOptions, 'databaseMode' | 'databaseName'>): {
  database_provisioning_mode?: DatabaseProvisioningMode
  custom_database_name?: string
} {
  const mode = options.databaseMode as DatabaseProvisioningMode | undefined
  if (mode !== undefined && !DATABASE_MODES.includes(mode)) {
    throw new ValidationError(`--database-mode must be one of ${DATABASE_MODES.join(', ')}, got "${options.databaseMode}"`)
  }
  if ((mode === 'custom') !== (options.databaseName !== undefined)) {
    throw new ValidationError('--database-name goes with --database-mode custom, and custom needs --database-name')
  }
  return {
    ...(mode && { database_provisioning_mode: mode }),
    ...(options.databaseName !== undefined && { custom_database_name: options.databaseName }),
  }
}

/**
 * `--env-alias APP_NAME=INJECTED_NAME` flags as the link's `env_aliases`:
 * the name the app reads, mapped to the variable the service injects. The
 * server checks the names; this refuses a malformed or repeated flag.
 */
export function linkEnvAliases(values: string[] | undefined): Record<string, string> | undefined {
  if (!values?.length) return undefined
  const aliases: Record<string, string> = {}
  for (const value of values) {
    const at = value.indexOf('=')
    const app = value.slice(0, at).trim()
    const injected = value.slice(at + 1).trim()
    if (at <= 0 || !app || !injected) {
      throw new ValidationError(`--env-alias takes APP_NAME=INJECTED_NAME, such as DATABASE_URL=POSTGRES_URL, not "${value}"`)
    }
    if (app in aliases) {
      throw new ValidationError(`--env-alias names ${app} twice`)
    }
    aliases[app] = injected
  }
  return aliases
}

async function linkServiceAction(options: LinkOptions): Promise<void> {
  const database = linkDatabaseFields(options)
  const envAliases = linkEnvAliases(options.envAlias)
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  const project = await resolveProjectId(options.project)

  await withSpinner(`Linking service to project ${colors.bold(project.slug)}...`, async () => {
    const { error } = await linkServiceToProject({
      client,
      path: { id },
      body: {
        project_id: project.id,
        ...database,
        ...(envAliases && { env_aliases: envAliases }),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`Service ${options.id} linked to project ${project.slug}`)
}

async function unlinkServiceAction(options: UnlinkOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  const project = await resolveProjectId(options.project)

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    const confirmed = await promptConfirm({
      message: `Unlink service ${options.id} from project ${project.slug}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner(`Unlinking service from project ${colors.bold(project.slug)}...`, async () => {
    const { error } = await unlinkServiceFromProject({
      client,
      path: { id, project_id: project.id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`Service ${options.id} unlinked from project ${project.slug}`)
}

async function envAction(options: EnvOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  const project = await resolveProjectId(options.project)

  const envVars = await withSpinner('Fetching environment variables...', async () => {
    const { data, error } = await getServiceEnvironmentVariables({
      client,
      path: { id, project_id: project.id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return serviceEnvironmentEntries(data)
  })

  if (options.json) {
    json(envVars)
    return
  }

  newline()
  header(`${icons.info} Environment Variables (${envVars.length})`)

  if (envVars.length === 0) {
    info('No environment variables found')
    newline()
    return
  }

  for (const v of envVars) {
    const sensitiveTag = v.sensitive ? colors.muted(' [sensitive]') : ''
    keyValue(v.name, v.value + sensitiveTag)
  }
  newline()
}

async function envVarAction(options: EnvVarOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID')
    return
  }

  const project = await resolveProjectId(options.project)

  const envVar = await withSpinner('Fetching environment variable...', async () => {
    const { data, error } = await getServiceEnvironmentVariable({
      client,
      path: { id, project_id: project.id, var_name: options.var },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(envVar)
    return
  }

  newline()
  if (envVar) {
    const sensitiveTag = envVar.sensitive ? colors.muted(' [sensitive]') : ''
    keyValue(envVar.name, envVar.value + sensitiveTag)
  } else {
    warning(`Environment variable "${options.var}" not found`)
  }
  newline()
}

async function connectAction(name: string, options: { project?: string; json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  // Try to find service by slug first, then by name match
  let service: ExternalServiceInfo | undefined

  // Try slug lookup
  const { data: bySlug } = await getServiceBySlug({
    client,
    path: { slug: name },
  })

  if (bySlug) {
    service = bySlug.service
  } else {
    // Fall back to name search across all services
    const { data: allServices, error } = await listServices({ client })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    service = (allServices ?? []).find(
      (s) => s.name === name || s.name.toLowerCase() === name.toLowerCase()
    )
  }

  if (!service) {
    failure(`Service "${name}" not found`)
    info('Run: temps services list to see available services')
    return
  }

  // Get full details including connection info
  const details = await withSpinner('Fetching connection info...', async () => {
    const { data, error } = await getService({
      client,
      path: { id: service!.id },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Service ${name} not found`)
    }
    return data
  })

  // Try to get environment variables if linked to a project. The endpoint
  // returns a map of variable name to its masked value.
  let envVars: ServiceEnvironmentEntry[] = []
  if (options.project) {
    const project = await resolveProjectId(options.project)
    const { data: vars } = await getServiceEnvironmentVariables({
      client,
      path: { id: service.id, project_id: project.id },
    })
    envVars = serviceEnvironmentEntries(vars)
  }

  if (options.json) {
    json({
      id: details.service.id,
      name: details.service.name,
      type: details.service.service_type,
      status: details.service.status,
      connection_info: details.service.connection_info,
      version: details.service.version,
      parameters: details.current_parameters,
      environment_variables: envVars.length > 0 ? envVars : undefined,
    })
    return
  }

  newline()
  header(`${icons.info} ${details.service.name}`)
  keyValue('Type', SERVICE_TYPE_LABELS[details.service.service_type] || details.service.service_type)
  keyValue('Status', statusBadge(details.service.status))
  for (const line of failureHint(details.service)) info(line)
  if (details.service.version) {
    keyValue('Version', details.service.version)
  }
  if (details.service.connection_info) {
    newline()
    header('Connection')
    console.log(`  ${details.service.connection_info}`)
  }
  if (envVars.length > 0) {
    newline()
    header('Environment Variables')
    for (const v of envVars) {
      const sensitiveTag = v.sensitive ? colors.muted(' [sensitive]') : ''
      keyValue(v.name, v.value + sensitiveTag)
    }
  }
  newline()
}

// ── services logs ────────────────────────────────────────────────────────────

interface ServiceLogsOptions {
  id: string
  from?: string
  to?: string
  level?: string
  tail?: string
  text?: string
  json?: boolean
}

/** Parse a relative duration string ("15m", "1h", "24h", "7d") into the
 *  equivalent Date in the past, or return null if it is not a recognised
 *  relative format (assumed to be an ISO 8601 string instead). */
export interface ServiceEnvironmentEntry {
  name: string
  value: string
  sensitive: boolean
}

/** Turn the service environment response, a map of variable name to its
 *  masked value, into display rows sorted by name. */
export function serviceEnvironmentEntries(
  data: Record<string, string> | undefined,
): ServiceEnvironmentEntry[] {
  return Object.entries(data ?? {})
    .map(([name, value]) => ({
      name,
      value,
      sensitive: /password|secret|token|key/i.test(name),
    }))
    .sort((a, b) => a.name.localeCompare(b.name))
}

export function parseFromFlag(value: string): Date | null {
  const match = value.match(/^(\d+)(m|h|d)$/)
  if (!match || !match[1] || !match[2]) return null
  const n = parseInt(match[1], 10)
  const unit = match[2]
  const ms =
    unit === 'm' ? n * 60_000 :
    unit === 'h' ? n * 3_600_000 :
    n * 86_400_000
  return new Date(Date.now() - ms)
}

interface SearchLogsLine {
  timestamp: string
  level: string
  message: string
  service?: string
  fields?: Record<string, unknown> | null
}

interface SearchLogsResponse {
  lines: SearchLogsLine[]
  /** `null` means nothing older exists — the indexed store has no scan budget. */
  next_cursor: string | null
}

const LEVEL_COLORS: Record<string, (s: string) => string> = {
  ERROR: (s: string) => colors.error(s),
  WARN: (s: string) => colors.warning(s),
  INFO: (s: string) => s,
  DEBUG: (s: string) => colors.muted(s),
  TRACE: (s: string) => colors.muted(s),
}

export function formatLogTs(ts: string): string {
  const d = new Date(ts)
  if (Number.isNaN(d.getTime())) return ts
  return d.toISOString().replace('T', ' ').slice(0, 19)
}

async function serviceLogsAction(options: ServiceLogsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID — --id must be a numeric service ID')
    return
  }

  // Resolve start time: relative shorthand or ISO string (default: last 24h).
  let startTime: string
  if (options.from) {
    const relative = parseFromFlag(options.from)
    startTime = relative ? relative.toISOString() : options.from
  } else {
    startTime = new Date(Date.now() - 24 * 3_600_000).toISOString()
  }

  // Resolve end time: ISO string (default: omit → server defaults to now).
  let endTime: string | undefined
  if (options.to) {
    endTime = options.to
  }

  // Resolve level filter.
  const levels =
    options.level
      ? options.level
          .toUpperCase()
          .split(',')
          .map((l) => l.trim())
          .filter(Boolean)
      : undefined

  // Clamp tail between 1 and 1000.
  const tail = Math.min(1000, Math.max(1, parseInt(options.tail ?? '200', 10)))

  const result = await withSpinner('Fetching logs…', async () => {
    const body: Record<string, unknown> = {
      project_id: 0,
      external_service_id: id,
      start_time: startTime,
      page_size: tail,
    }
    if (endTime) body.end_time = endTime
    if (levels?.length) body.levels = levels
    if (options.text) body.text = options.text

    const { data, error } = await client.post<SearchLogsResponse>({
      url: '/logs/search',
      body,
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  if (!result) {
    warning('No log data returned')
    return
  }

  if (options.json) {
    json(result)
    return
  }

  const lines = result.lines
  if (lines.length === 0) {
    info(`No logs found for service ${id} in the specified time range.`)
    return
  }

  // Print formatted log lines.
  for (const line of lines) {
    const ts = colors.muted(formatLogTs(line.timestamp))
    const lvl = line.level?.toUpperCase() ?? 'INFO'
    const colorFn = LEVEL_COLORS[lvl] ?? ((s: string) => s)
    const levelTag = colorFn(lvl.padEnd(5))
    console.log(`${ts}  ${levelTag}  ${line.message}`)
  }

  newline()
  info(
    `${lines.length} line${lines.length === 1 ? '' : 's'} shown` +
      (result.next_cursor ? ' (more available — use a narrower time range or --tail)' : ''),
  )
}

// ── services slow-queries ─────────────────────────────────────────────────────

interface SlowQueryRow {
  query: string
  database: string
  calls: number
  total_exec_time_ms: number
  mean_exec_time_ms: number
  rows: number
  cache_hit_ratio: number | null
}

interface SlowQueriesResponse {
  queries: SlowQueryRow[]
  page: number
  page_size: number
  total_count: number
}

interface ServiceSlowQueriesOptions {
  id: string
  page?: string
  pageSize?: string
  sortBy?: string
  sortOrder?: string
  json?: boolean
}

/** Wrap the raw API error with actionable setup steps when the cause is a
 *  missing extension, rather than surfacing a bare Postgres error string. */
export function buildSlowQueriesErrorMessage(msg: string): string {
  if (msg.includes('pg_stat_statements')) {
    return (
      `pg_stat_statements is not loaded on this service.\n` +
      `Add it to shared_preload_libraries and restart the service, then try again.\n` +
      `Detail: ${msg}`
    )
  }
  return msg
}

/** Collapse whitespace and cap a query string so one long statement cannot
 *  blow out the table layout. */
export function truncateQuery(query: string, maxLen = 60): string {
  const collapsed = query.replace(/\s+/g, ' ').trim()
  return collapsed.length > maxLen ? collapsed.slice(0, maxLen - 1) + '…' : collapsed
}

async function serviceSlowQueriesAction(options: ServiceSlowQueriesOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID — --id must be a numeric service ID')
    return
  }

  const page = Math.max(1, parseInt(options.page ?? '1', 10))
  const pageSize = Math.min(100, Math.max(1, parseInt(options.pageSize ?? '20', 10)))

  const result = await withSpinner('Fetching slow queries…', async () => {
    const { data, error } = await client.get<SlowQueriesResponse>({
      url: `/external-services/${id}/pg-stat-statements/slow-queries`,
      query: {
        page,
        page_size: pageSize,
        sort_by: options.sortBy,
        sort_order: options.sortOrder,
      },
    })
    if (error) {
      // Surface the pg_stat_statements not-loaded error cleanly.
      throw new Error(buildSlowQueriesErrorMessage(getErrorMessage(error)))
    }
    return data
  })

  if (!result) {
    warning('No data returned')
    return
  }

  if (options.json) {
    json(result)
    return
  }

  const queries = result.queries
  if (queries.length === 0) {
    info(`No slow-query data found for service ${id}.`)
    return
  }

  const columns: TableColumn<SlowQueryRow>[] = [
    {
      header: 'Query',
      accessor: (row) => truncateQuery(row.query),
    },
    {
      header: 'Database',
      accessor: (row) => row.database,
    },
    {
      header: 'Calls',
      accessor: (row) => row.calls.toLocaleString(),
      align: 'right',
    },
    {
      header: 'Total Time (ms)',
      accessor: (row) => row.total_exec_time_ms.toFixed(2),
      align: 'right',
    },
    {
      header: 'Mean Time (ms)',
      accessor: (row) => row.mean_exec_time_ms.toFixed(2),
      align: 'right',
    },
    {
      header: 'Rows',
      accessor: (row) => row.rows.toLocaleString(),
      align: 'right',
    },
    {
      header: 'Cache Hit Ratio',
      accessor: (row) => (row.cache_hit_ratio !== null ? row.cache_hit_ratio.toFixed(4) : '—'),
      align: 'right',
    },
  ]

  printTable(queries, columns)
  newline()
  const totalPages = pageSize > 0 ? Math.ceil((result.total_count ?? 0) / pageSize) : 1
  info(
    `${queries.length} quer${queries.length === 1 ? 'y' : 'ies'} shown` +
      ` (page ${result.page} / ${totalPages}, ${result.total_count ?? 0} total)`,
  )
}

// ── services enable-pg-stat-statements ──────────────────────────────────────

interface ServiceEnablePgStatStatementsOptions {
  id: string
  yes?: boolean
}

/** Wrap the raw API error with the manual-restart instructions when a
 *  clustered Postgres service rejects the self-service restart. */
export function buildEnablePgStatStatementsErrorMessage(msg: string): string {
  if (msg.toLowerCase().includes('cluster')) {
    return (
      `Self-service restart is not available for clustered Postgres services.\n` +
      `A rolling restart across all cluster nodes is required — perform it manually.\n` +
      `Detail: ${msg}`
    )
  }
  return msg
}

async function serviceEnablePgStatStatementsAction(
  options: ServiceEnablePgStatStatementsOptions,
): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid service ID — --id must be a numeric service ID')
    return
  }

  if (!options.yes) {
    warning(
      'This will restart the Postgres container to enable pg_stat_statements. Active connections will be briefly dropped.',
    )
    const confirmed = await promptConfirm({
      message: `Enable pg_stat_statements and restart service ${id}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Enabling pg_stat_statements and restarting container…', async () => {
    const { error } = await client.post({
      url: `/external-services/${id}/pg-stat-statements/enable`,
    })
    if (error) {
      throw new Error(buildEnablePgStatStatementsErrorMessage(getErrorMessage(error)))
    }
  })

  success(`pg_stat_statements enabled — service ${id} has been restarted.`)
  info(`Run "temps services slow-queries --id ${id}" to view query stats.`)
}

// ── services metrics ────────────────────────────────────────────────────────

/** Parse a required numeric ID (service ID or alert rule ID), returning
 *  `undefined` for anything that isn't a positive integer. */
export function parsePositiveIntId(raw: string): number | undefined {
  const id = parseInt(raw, 10)
  return isNaN(id) || id <= 0 ? undefined : id
}

function parseServiceId(raw: string): number | undefined {
  const id = parsePositiveIntId(raw)
  if (id === undefined) {
    warning('Invalid service ID — --id must be a positive numeric service ID')
  }
  return id
}

function parseRuleId(raw: string): number | undefined {
  const id = parsePositiveIntId(raw)
  if (id === undefined) {
    warning('Invalid --rule-id — must be a positive numeric alert rule ID')
  }
  return id
}

interface ServiceMetricsLatestOptions {
  id: string
  json?: boolean
}

async function serviceMetricsLatestAction(options: ServiceMetricsLatestOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseServiceId(options.id)
  if (id === undefined) return

  const latest = await withSpinner('Fetching latest metrics…', async () => {
    const { data, error } = await externalServiceMetricsGetLatest({ client, path: { id } })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? {}
  })

  if (options.json) {
    json(latest)
    return
  }

  const entries = Object.entries(latest)
  newline()
  header(`${icons.info} Latest Metrics — Service ${id}`)

  if (entries.length === 0) {
    info('No metrics recorded yet for this service')
    info(`Run: temps services metrics enable --id ${id} to start collecting metrics`)
    newline()
    return
  }

  for (const [name, value] of entries.sort(([a], [b]) => a.localeCompare(b))) {
    keyValue(name, value)
  }
  newline()
}

interface ServiceMetricsRangeOptions {
  id: string
  metric: string
  range?: string
  json?: boolean
}

async function serviceMetricsRangeAction(options: ServiceMetricsRangeOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseServiceId(options.id)
  if (id === undefined) return

  const points = await withSpinner(`Fetching "${options.metric}"…`, async () => {
    const { data, error } = await externalServiceMetricsGetRange({
      client,
      path: { id },
      query: {
        metric: options.metric,
        range: options.range,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(points)
    return
  }

  newline()
  header(`${icons.info} ${options.metric} — Service ${id} (${options.range ?? '24h'})`)

  if (!points.some((p) => p.value != null)) {
    info('No data points in this time range')
    newline()
    return
  }

  const columns: TableColumn<MetricDataPoint>[] = [
    { header: 'Time', accessor: (p) => formatLogTs(p.time) },
    // `null`: no sample in this bucket (collection or the server was down).
    { header: 'Value', accessor: (p) => (p.value == null ? '—' : p.value.toString()), align: 'right' },
  ]

  printTable(points, columns)
  newline()
  info(`${points.length} data point${points.length === 1 ? '' : 's'}`)
}

interface ServiceMetricsStatusOptions {
  id: string
  json?: boolean
}

async function serviceMetricsStatusAction(options: ServiceMetricsStatusOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseServiceId(options.id)
  if (id === undefined) return

  const status = await withSpinner('Fetching metrics status…', async () => {
    const { data, error } = await externalServiceMetricsStatus({ client, path: { id } })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(status)
    return
  }

  newline()
  header(`${icons.info} Metrics Status — Service ${id}`)
  if (status?.last_received_at) {
    keyValue('Last received', new Date(status.last_received_at).toLocaleString())
  } else {
    info('No metrics received yet')
    info(`Run: temps services metrics enable --id ${id} to start collecting metrics`)
  }
  newline()
}

interface ServiceMetricsByDatabaseOptions {
  id: string
  json?: boolean
}

async function serviceMetricsByDatabaseAction(options: ServiceMetricsByDatabaseOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseServiceId(options.id)
  if (id === undefined) return

  const result = await withSpinner('Fetching per-database metrics…', async () => {
    const { data, error } = await externalServiceMetricsByDatabase({ client, path: { id } })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }

  const databases = result?.databases ?? []
  newline()
  header(`${icons.info} Databases — Service ${id} (${databases.length})`)

  if (databases.length === 0) {
    info('No per-database metrics recorded yet')
    newline()
    return
  }

  for (const row of databases) {
    header(row.database)
    for (const [metric, value] of Object.entries(row.metrics).sort(([a], [b]) => a.localeCompare(b))) {
      keyValue(metric, value)
    }
    newline()
  }
}

interface ServiceMetricsToggleOptions {
  id: string
}

async function serviceMetricsEnableAction(options: ServiceMetricsToggleOptions): Promise<void> {
  await toggleServiceMetrics(options.id, true)
}

async function serviceMetricsDisableAction(options: ServiceMetricsToggleOptions): Promise<void> {
  await toggleServiceMetrics(options.id, false)
}

async function toggleServiceMetrics(rawId: string, enabled: boolean): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseServiceId(rawId)
  if (id === undefined) return

  await withSpinner(`${enabled ? 'Enabling' : 'Disabling'} metric collection…`, async () => {
    const { error } = await externalServiceMetricsToggle({
      client,
      path: { id },
      body: { enabled },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`Metric collection ${enabled ? 'enabled' : 'disabled'} for service ${id}`)
  if (enabled) {
    info(`Run: temps services metrics latest --id ${id} once data has been collected`)
  }
}

interface ServiceMetricsAlertRulesListOptions {
  id: string
  json?: boolean
}

async function serviceMetricsAlertRulesListAction(
  options: ServiceMetricsAlertRulesListOptions,
): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseServiceId(options.id)
  if (id === undefined) return

  const rules = await withSpinner('Fetching alert rules…', async () => {
    const { data, error } = await externalServiceMetricsGetAlertRules({ client, path: { id } })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(rules)
    return
  }

  newline()
  header(`${icons.info} Alert Rules — Service ${id} (${rules.length})`)

  if (rules.length === 0) {
    info('No alert rules configured')
    info(`Run: temps services metrics alert-rules create --id ${id} --name ... to add one`)
    newline()
    return
  }

  const columns: TableColumn<ServiceAlertRuleResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Metric', key: 'metric_name' },
    { header: 'Condition', accessor: (r) => `${r.comparator} ${r.threshold}` },
    { header: 'For', accessor: (r) => `${r.for_duration_secs}s` },
    { header: 'Severity', key: 'severity' },
    { header: 'Enabled', accessor: (r) => (r.enabled ? 'yes' : 'no') },
  ]

  printTable(rules, columns, { style: 'minimal' })
  newline()
}

interface ServiceMetricsAlertRulesCreateOptions {
  id: string
  name: string
  metric: string
  comparator: string
  threshold: string
  severity?: string
  forDuration?: string
  disabled?: boolean
  json?: boolean
}

const VALID_COMPARATORS = new Set(['>', '<', '>=', '<='])
const VALID_SEVERITIES = new Set(['warning', 'critical'])

/** Alert-rule comparator allowlist — matches the backend's accepted operators. */
export function isValidComparator(value: string): boolean {
  return VALID_COMPARATORS.has(value)
}

/** Alert-rule severity allowlist — matches the backend's accepted values. */
export function isValidSeverity(value: string): boolean {
  return VALID_SEVERITIES.has(value)
}

async function serviceMetricsAlertRulesCreateAction(
  options: ServiceMetricsAlertRulesCreateOptions,
): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseServiceId(options.id)
  if (id === undefined) return

  if (!isValidComparator(options.comparator)) {
    failure(`Invalid --comparator "${options.comparator}" — must be one of >, <, >=, <=`)
    return
  }

  const threshold = Number(options.threshold)
  if (isNaN(threshold)) {
    failure('Invalid --threshold — must be a number')
    return
  }

  const forDurationSecs = options.forDuration !== undefined ? Number(options.forDuration) : undefined
  if (forDurationSecs !== undefined && (isNaN(forDurationSecs) || forDurationSecs < 0)) {
    failure('Invalid --for-duration — must be a non-negative number of seconds')
    return
  }

  const severity = options.severity ?? 'warning'
  if (!isValidSeverity(severity)) {
    failure('Invalid --severity — must be "warning" or "critical"')
    return
  }

  const rule = await withSpinner('Creating alert rule…', async () => {
    const { data, error } = await externalServiceMetricsCreateAlertRule({
      client,
      path: { id },
      body: {
        name: options.name,
        metric_name: options.metric,
        comparator: options.comparator,
        threshold,
        severity,
        for_duration_secs: forDurationSecs,
        enabled: !options.disabled,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(rule)
    return
  }

  success(`Alert rule "${options.name}" created (ID: ${rule?.id})`)
}

interface ServiceMetricsAlertRulesUpdateOptions {
  id: string
  ruleId: string
  name?: string
  metric?: string
  comparator?: string
  threshold?: string
  severity?: string
  forDuration?: string
  enable?: boolean
  disable?: boolean
  json?: boolean
}

async function serviceMetricsAlertRulesUpdateAction(
  options: ServiceMetricsAlertRulesUpdateOptions,
): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseServiceId(options.id)
  if (id === undefined) return

  const ruleId = parseRuleId(options.ruleId)
  if (ruleId === undefined) return

  if (options.comparator !== undefined && !isValidComparator(options.comparator)) {
    failure(`Invalid --comparator "${options.comparator}" — must be one of >, <, >=, <=`)
    return
  }

  if (options.severity !== undefined && !isValidSeverity(options.severity)) {
    failure('Invalid --severity — must be "warning" or "critical"')
    return
  }

  if (options.enable && options.disable) {
    failure('Cannot pass both --enable and --disable')
    return
  }

  let threshold: number | undefined
  if (options.threshold !== undefined) {
    threshold = Number(options.threshold)
    if (isNaN(threshold)) {
      failure('Invalid --threshold — must be a number')
      return
    }
  }

  let forDurationSecs: number | undefined
  if (options.forDuration !== undefined) {
    forDurationSecs = Number(options.forDuration)
    if (isNaN(forDurationSecs) || forDurationSecs < 0) {
      failure('Invalid --for-duration — must be a non-negative number of seconds')
      return
    }
  }

  const rule = await withSpinner('Updating alert rule…', async () => {
    const { data, error } = await externalServiceMetricsUpdateAlertRule({
      client,
      path: { id, rule_id: ruleId },
      body: {
        name: options.name,
        metric_name: options.metric,
        comparator: options.comparator,
        threshold,
        severity: options.severity,
        for_duration_secs: forDurationSecs,
        enabled: options.enable ? true : options.disable ? false : undefined,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(rule)
    return
  }

  success(`Alert rule ${ruleId} updated`)
}

interface ServiceMetricsAlertRulesRemoveOptions {
  id: string
  ruleId: string
  yes?: boolean
}

async function serviceMetricsAlertRulesRemoveAction(
  options: ServiceMetricsAlertRulesRemoveOptions,
): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseServiceId(options.id)
  if (id === undefined) return

  const ruleId = parseRuleId(options.ruleId)
  if (ruleId === undefined) return

  if (!options.yes) {
    const confirmed = await promptConfirm({
      message: `Delete alert rule ${ruleId} on service ${id}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Deleting alert rule…', async () => {
    const { error } = await externalServiceMetricsDeleteAlertRule({
      client,
      path: { id, rule_id: ruleId },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`Alert rule ${ruleId} deleted`)
}
