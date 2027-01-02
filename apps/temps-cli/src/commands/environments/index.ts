// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import * as fs from 'node:fs'
import * as path from 'node:path'
import * as tty from 'node:tty'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { applyEnvVariables, envImportRequests } from '../../lib/env-var-import.js'
import { parseEnvFile } from '../../lib/env-file.js'
import { resolveEnvVarValues, resolveEnvVarValuesOneByOne } from './values.js'
import { resolveProjectFlag } from '../../lib/project-id.js'
import {
  getEnvironments,
  createEnvironment,
  deleteEnvironment,
  getEnvironmentVariables,
  createEnvironmentVariable,
  deleteEnvironmentVariable,
  updateEnvironmentVariable,
  updateEnvironmentSettings,
  getEnvironmentCrons,
  getCronById,
  getCronExecutions,
  adminExplainEnvironmentPlacement,
  getContainerExecAvailability,
} from '../../api/sdk.gen.js'
import type { EnvironmentResponse, EnvironmentVariableResponse, CronInfo, CronExecutionInfo } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, type TableColumn } from '../../ui/table.js'
import { promptText, promptPassword, promptConfirm, promptSelect, promptCheckbox } from '../../ui/prompts.js'
import { newline, header, icons, json, colors, success, warning, keyValue, info, error as errorOutput, failure, cancelled } from '../../ui/output.js'
import { formatMicrocores, parseMillicores } from '../../lib/cpu.js'
import { registerEnvironmentWorkloadCommands } from './workload.js'
import { registerEnvironmentCredentialDeliveryCommands } from './credential-delivery.js'
import { registerEnvironmentRecordingCommands } from './recording.js'
import { registerEnvironmentImageSourceCommands } from './image-source.js'
import { registerEnvironmentPortsCommands } from './ports.js'
import { addValueSourceOptions, resolveValueSource, valueSourceInput, type ValueSourceIO } from '../../lib/value-source.js'

const SET_VAR_EXAMPLES = `
Examples:
  # Store a secret from a file (recommended: nothing lands in shell history)
  $ temps environments vars set DB_PASSWORD --secret --value-file ./db-password.txt

  # Pipe a secret from a password manager (\`op read -n\` omits its trailing
  # newline; environments are picked on the terminal, or pass --environments in CI)
  $ op read op://vault/db/password | temps environments vars set DB_PASSWORD --secret --value-stdin

  # A file written by an editor or echo usually ends in a newline; drop it
  $ temps environments vars set API_TOKEN --secret --value-file ./token.txt --trim-trailing-newline

  # A plain, non-secret value can still be passed inline
  $ temps environments vars set LOG_LEVEL debug --environments production

  # Let the server generate a random secret (32 bytes, hex); it is never shown
  $ temps environments vars set SESSION_SECRET --generate-secret --environments production

  # Laravel's APP_KEY gets the base64: key its cipher needs
  $ temps environments vars set APP_KEY --generate-secret --environments production
`

export function registerEnvironmentsCommands(program: Command): void {
  const environments = program
    .command('environments')
    .alias('envs')
    .alias('env')
    .description('Manage environments and environment variables')

  environments
    .command('list')
    .alias('ls')
    .description('List environments for a project')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(listEnvironments)

  environments
    .command('create')
    .description('Create a new environment')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-n, --name <name>', 'Environment name')
    .option('-b, --branch <branch>', 'Git branch')
    .option('--preview', 'Set as preview environment')
    .action(createEnvironmentCmd)

  environments
    .command('delete <environment>')
    .alias('rm')
    .description('Delete an environment')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-f, --force', 'Skip confirmation')
    .action(deleteEnvironmentCmd)

  // Environment variables subcommand
  const vars = environments
    .command('vars')
    .description('Manage environment variables')
    .option('-p, --project <project>', 'Project slug or ID')

  vars
    .command('list')
    .alias('ls')
    .description('List environment variables')
    .option('-e, --environment <name>', 'Filter by environment name')
    .option('--show-values', 'Show actual values (hidden by default)')
    .option('--json', 'Output in JSON format')
    .action(async (options, cmd) => {
      const projectSlug = cmd.parent!.opts().project
      return listEnvVars(projectSlug, options)
    })

  vars
    .command('get <key>')
    .description('Get a specific environment variable')
    .option('-e, --environment <name>', 'Specify environment (if variable exists in multiple)')
    .action(async (key, options, cmd) => {
      const projectSlug = cmd.parent!.opts().project
      return getEnvVar(projectSlug, key, options)
    })

  const setVar = vars
    .command('set <key> [value]')
    .description(
      'Set an environment variable. For a secret, read the value from a file or stdin (--value-file, --value-stdin) so it stays out of shell history and `ps`; the CLI never prints it'
    )
    .option('-e, --environments <names>', 'Comma-separated environment names (interactive if not provided)')
    .option('--preview', 'Also include in current and future preview environments')
    .option('--no-preview', 'Exclude from preview environments')
    .option('--update', 'Update existing variable instead of creating new')
    .option('--secret', 'Store as a secret: the value is masked in the UI and never returned by the API. One-way — to make a secret readable again you must delete the variable and create it anew')
    .option(
      '--generate-secret [bytes|laravel]',
      'Have the server generate a random secret of this many bytes (16 to 64, 32 by default, hex), stored as a secret and never shown; for a new variable, instead of a value. `laravel`, the default for APP_KEY, makes a Laravel application key (base64:, 32 bytes)'
    )
  addValueSourceOptions(setVar, { what: 'the value' })
  setVar
    .addHelpText('after', SET_VAR_EXAMPLES)
    .action(async (key, value, options, cmd) => {
      const projectSlug = cmd.parent!.opts().project
      return setEnvVar(projectSlug, key, value, options)
    })

  vars
    .command('delete <key>')
    .alias('rm')
    .alias('unset')
    .description('Delete an environment variable')
    .option('-e, --environment <name>', 'Delete only from specific environment')
    .option('-f, --force', 'Skip confirmation')
    .action(async (key, options, cmd) => {
      const projectSlug = cmd.parent!.opts().project
      return deleteEnvVar(projectSlug, key, options)
    })

  vars
    .command('import [file]')
    .description('Import environment variables from a .env file')
    .option('-e, --environments <names>', 'Comma-separated environment names')
    .option('--overwrite', 'Overwrite existing variables')
    .action(async (file, options, cmd) => {
      const projectSlug = cmd.parent!.opts().project
      return importEnvVars(projectSlug, file, options)
    })

  vars
    .command('export')
    .description('Export environment variables to .env format')
    .option('-e, --environment <name>', 'Export from specific environment')
    .option('-o, --output <file>', 'Write to file instead of stdout')
    .action(async (options, cmd) => {
      const projectSlug = cmd.parent!.opts().project
      return exportEnvVars(projectSlug, options)
    })

  // Resources subcommand
  environments
    .command('resources <environment>')
    .description('View or set CPU/memory resources for an environment')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--cpu <millicores>', 'CPU limit in millicores (1000 = 1 core, e.g., 500 = 0.5 CPU)')
    .option('--memory <mb>', 'Memory limit in MB (e.g., 512)')
    .option('--cpu-request <millicores>', 'CPU request in millicores (recorded; not currently enforced)')
    .option('--memory-request <mb>', 'Memory request in MB (recorded; not currently enforced)')
    .option('--json', 'Output in JSON format')
    .action(resourcesCmd)

  // Request timeouts subcommand
  environments
    .command('timeouts <environment>')
    .description('View or set upstream request/idle timeouts for an environment')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--request <seconds>', 'Timeout for regular (non-streaming) HTTP requests, in seconds')
    .option('--sse-idle <seconds>', 'Idle timeout for Server-Sent Events streams, in seconds')
    .option('--websocket-idle <seconds>', 'Idle timeout for WebSocket connections, in seconds')
    .option('--inherit', 'Clear all three overrides (inherit the project/global defaults)')
    .option('--json', 'Output in JSON format')
    .action(timeoutsCmd)

  // Force HTTPS subcommand
  environments
    .command('force-https <environment>')
    .description('View or set the HTTP to HTTPS redirect override for an environment')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--enable', 'Always redirect plain HTTP to HTTPS, even without a local certificate')
    .option('--disable', 'Never redirect: keep serving this environment over plain HTTP')
    .option('--inherit', 'Clear the override and follow the proxy default')
    .option('--json', 'Output in JSON format')
    .action(forceHttpsCmd)

  // Container exec (terminal) subcommand
  environments
    .command('container-exec <environment>')
    .description('View, allow or refuse running commands and terminals in an environment\'s containers')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--enable', 'Allow the container exec and terminal API (needs environments:write and containers:exec)')
    .option('--disable', 'Refuse exec and terminal sessions in this environment, the default (needs environments:write and containers:exec)')
    .option('--json', 'Output in JSON format')
    .action(containerExecCmd)

  // Scale subcommand
  environments
    .command('scale')
    .description('View or set the number of replicas for an environment')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-e, --environment <env>', 'Environment name or slug', 'production')
    .option('-r, --replicas <count>', 'Number of replicas to set')
    .option('--load-balancing <json>', 'Replica routing policy as JSON; null restores project inheritance')
    .option('--json', 'Output in JSON format')
    .action(scaleCmd)

  // Placement, isolation, volumes and ingress login (ADR-055)
  registerEnvironmentWorkloadCommands(environments)
  registerEnvironmentRecordingCommands(environments)
  registerEnvironmentImageSourceCommands(environments)
  registerEnvironmentPortsCommands(environments)
  registerEnvironmentCredentialDeliveryCommands(environments)

  // Cron jobs subcommand
  const crons = environments
    .command('crons')
    .description('Manage cron jobs')
    .option('-p, --project <project>', 'Project slug or ID')
    .requiredOption('-e, --environment <env>', 'Environment name or slug')

  crons
    .command('list')
    .alias('ls')
    .description('List cron jobs for an environment')
    .option('--json', 'Output in JSON format')
    .action(async (options, cmd) => {
      const parentOpts = cmd.parent!.opts()
      return listCrons(parentOpts.project, parentOpts.environment, options)
    })

  crons
    .command('show')
    .description('Show cron job details')
    .requiredOption('--id <id>', 'Cron job ID')
    .option('--json', 'Output in JSON format')
    .action(async (options, cmd) => {
      const parentOpts = cmd.parent!.opts()
      return showCron(parentOpts.project, parentOpts.environment, options)
    })

  crons
    .command('executions')
    .alias('execs')
    .description('Show cron job execution history')
    .requiredOption('--id <id>', 'Cron job ID')
    .option('--page <page>', 'Page number', '1')
    .option('--per-page <count>', 'Items per page', '20')
    .option('--json', 'Output in JSON format')
    .action(async (options, cmd) => {
      const parentOpts = cmd.parent!.opts()
      return listCronExecutions(parentOpts.project, parentOpts.environment, options)
    })
}

async function listEnvironments(options: { project?: string; json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(options.project)
  const project = resolved.slug

  const environments = await withSpinner('Fetching environments...', async () => {
    const projectId = resolved.id
    const { data, error } = await getEnvironments({
      client,
      path: { project_id: projectId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })

  if (options.json) {
    json(environments)
    return
  }

  newline()
  header(`${icons.folder} Environments for ${project} (${environments.length})`)

  const columns: TableColumn<EnvironmentResponse>[] = [
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Slug', key: 'slug' },
    { header: 'Branch', accessor: (e) => e.branch ?? '-' },
    { header: 'Preview', accessor: (e) => e.is_preview ? 'Yes' : 'No' },
    { header: 'URL', accessor: (e) => e.main_url ?? '-', color: (v) => colors.primary(v) },
  ]

  printTable(environments, columns, { style: 'minimal' })
  newline()
}

async function createEnvironmentCmd(
  options: { project?: string; name?: string; branch?: string; preview?: boolean }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(options.project)

  const name = options.name ?? await promptText({
    message: 'Environment name',
    required: true,
    validate: (v) => /^[a-z0-9-]+$/.test(v) || 'Use lowercase letters, numbers, and hyphens only',
  })

  const branch = options.branch ?? await promptText({
    message: 'Git branch',
    default: name === 'production' ? 'main' : name,
  })

  const environment = await withSpinner('Creating environment...', async () => {
    const projectId = resolved.id
    const { data, error } = await createEnvironment({
      client,
      path: { project_id: projectId },
      body: {
        name,
        branch,
        set_as_preview: options.preview,
      },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  success(`Environment "${name}" created`)
  if (environment?.main_url) {
    info(`URL: ${colors.primary(environment.main_url)}`)
  }
}

async function deleteEnvironmentCmd(
  environment: string,
  options: { project?: string; force?: boolean }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(options.project)

  if (environment === 'production') {
    failure('Cannot delete production environment')
    return
  }

  if (!options.force) {
    const confirmed = await promptConfirm({
      message: `Delete environment "${environment}" from ${resolved.slug}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Deleting environment...', async () => {
    const projectId = resolved.id
    const { error } = await deleteEnvironment({
      client,
      path: { project_id: projectId, env_id: environment as unknown as number },
    })
    if (error) throw new Error(getErrorMessage(error))
  })

  success(`Environment "${environment}" deleted`)
}

// ============ Environment Variables Commands ============

async function listEnvVars(
  projectFlag: string | undefined,
  options: { environment?: string; showValues?: boolean; json?: boolean }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(projectFlag)
  const project = resolved.slug

  const [projectId, vars, environments] = await withSpinner('Fetching environment variables...', async () => {
    const projectId = resolved.id

    const [varsResult, envsResult] = await Promise.all([
      getEnvironmentVariables({
        client,
        path: { project_id: projectId },
      }),
      getEnvironments({
        client,
        path: { project_id: projectId },
      }),
    ])

    if (varsResult.error) throw new Error(getErrorMessage(varsResult.error))
    if (envsResult.error) throw new Error(getErrorMessage(envsResult.error))

    return [projectId, varsResult.data ?? [], envsResult.data ?? []] as const
  })

  // Filter by environment if specified
  let filteredVars = vars
  let targetEnvId: number | undefined
  if (options.environment) {
    const targetEnv = environments.find(
      e => e.name.toLowerCase() === options.environment!.toLowerCase() ||
           e.slug === options.environment!.toLowerCase()
    )
    if (!targetEnv) {
      errorOutput(`Environment "${options.environment}" not found`)
      info(`Available environments: ${environments.map(e => e.name).join(', ')}`)
      return
    }
    targetEnvId = targetEnv.id
    filteredVars = vars.filter(v =>
      v.environments.some(e => e.id === targetEnv.id)
    )
  }

  // The list masks every regular value as `***`, so --show-values reveals
  // them through the audited reveal, as `vars get` and `export` do. Without the flag nothing is revealed (and nothing audited).
  const revealed = new Map<number, string>()
  const unreadable: string[] = []
  if (options.showValues) {
    const readable = filteredVars.filter(v => !v.is_secret)
    if (readable.length > 0) {
      const { resolved, failed } = await withSpinner('Resolving values...', () =>
        resolveEnvVarValues(projectId, readable, targetEnvId)
      )
      for (const [id, value] of resolved) revealed.set(id, value)
      unreadable.push(...failed)
    }
  }
  const reportUnreadable = (): void => {
    if (unreadable.length === 0) return
    failure(
      `Could not read ${unreadable.length} value(s): ${unreadable.join(', ')}. ` +
        'Reading plaintext needs the secrets:read or environments:write permission.'
    )
  }

  if (options.json) {
    // Never pass the `***` placeholder off as a value: a revealed value
    // replaces it, and one that could not be read becomes null.
    json(
      options.showValues
        ? filteredVars.map(v => ({ ...v, value: v.is_secret ? v.value : (revealed.get(v.id) ?? null) }))
        : filteredVars
    )
    reportUnreadable()
    return
  }

  newline()
  const title = options.environment
    ? `${icons.key} Environment Variables for ${project} (${options.environment})`
    : `${icons.key} Environment Variables for ${project}`
  header(`${title} (${filteredVars.length})`)

  if (filteredVars.length === 0) {
    info('No environment variables found')
    newline()
    return
  }

  // Group by key for better visualization
  const columns: TableColumn<EnvironmentVariableResponse>[] = [
    { header: 'ID', key: 'id', color: (v) => colors.muted(String(v)) },
    { header: 'Key', key: 'key', color: (v) => colors.bold(v) },
    {
      header: 'Value',
      // Secrets come back with no value at all — the API never returns their
      // plaintext — so --show-values must say so rather than print an empty cell.
      accessor: (v) =>
        v.is_secret
          ? '(secret)'
          : options.showValues
            ? (revealed.get(v.id) ?? UNREADABLE_VALUE)
            : '••••••••',
      color: (v) =>
        v === '(secret)' || v === UNREADABLE_VALUE
          ? colors.warning(v)
          : options.showValues
            ? colors.primary(v)
            : colors.muted(v),
    },
    {
      header: 'Environments',
      accessor: (v) => v.environments.map(e => e.name).join(', ') || 'None',
      color: (v) => colors.muted(v),
    },
    {
      header: 'Preview',
      accessor: (v) => v.include_in_preview ? '✓' : '✗',
      color: (v) => v === '✓' ? colors.success(v) : colors.muted(v),
    },
  ]

  printTable(filteredVars, columns, { style: 'minimal' })

  if (!options.showValues) {
    newline()
    info(`Use ${colors.bold('--show-values')} to reveal actual values`)
  }
  newline()
  reportUnreadable()
}

/** Shown by `vars list --show-values` for a value the reveal endpoint refused. */
const UNREADABLE_VALUE = '(not readable)'

/**
 * Render an env var's value for display. Secrets carry no value at all — the
 * API never returns their plaintext — so they must read as deliberately
 * withheld rather than as an empty variable.
 */
export function formatEnvVarValue(v: EnvironmentVariableResponse): string {
  if (v.is_secret) return colors.warning('(secret - write-only, never returned by the API)')
  return v.value ?? ''
}

async function getEnvVar(
  projectFlag: string | undefined,
  key: string,
  options: { environment?: string }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(projectFlag)
  const project = resolved.slug

  let projectId!: number
  const [vars, environments] = await withSpinner(`Fetching ${key}...`, async () => {
    projectId = resolved.id

    const [varsResult, envsResult] = await Promise.all([
      getEnvironmentVariables({
        client,
        path: { project_id: projectId },
      }),
      getEnvironments({
        client,
        path: { project_id: projectId },
      }),
    ])

    if (varsResult.error) throw new Error(getErrorMessage(varsResult.error))
    if (envsResult.error) throw new Error(getErrorMessage(envsResult.error))

    return [varsResult.data ?? [], envsResult.data ?? []] as const
  })

  // Find variables with the given key
  const matchingVars = vars.filter(v => v.key === key)

  if (matchingVars.length === 0) {
    errorOutput(`Variable "${key}" not found`)
    return
  }

  // The list endpoint masks every value to "***" regardless of is_secret --
  // resolve real plaintext for the non-secret rows we're about to print
  // through the audited per-key endpoint, rather than echoing the masked
  // placeholder for a command whose whole point is showing this one
  // variable's value. Per key, not the bulk reveal: only this key's value is
  // revealed and audited.
  const { resolved: resolvedValues } = await resolveEnvVarValuesOneByOne(
    projectId,
    matchingVars.filter(v => !v.is_secret),
  )
  const displayValue = (v: EnvironmentVariableResponse): string =>
    v.is_secret ? formatEnvVarValue(v) : (resolvedValues.get(v.id) ?? formatEnvVarValue(v))

  // If environment specified, filter to that environment
  if (options.environment) {
    const targetEnv = environments.find(
      e => e.name.toLowerCase() === options.environment!.toLowerCase() ||
           e.slug === options.environment!.toLowerCase()
    )
    if (!targetEnv) {
      errorOutput(`Environment "${options.environment}" not found`)
      return
    }

    const envVar = matchingVars.find(v =>
      v.environments.some(e => e.id === targetEnv.id)
    )
    if (!envVar) {
      errorOutput(`Variable "${key}" not found in environment "${options.environment}"`)
      return
    }

    newline()
    keyValue('Key', envVar.key)
    keyValue('Value', displayValue(envVar))
    keyValue('Environment', targetEnv.name)
    keyValue('Include in Preview', envVar.include_in_preview ? 'Yes' : 'No')
    newline()
    return
  }

  // Show all matching variables
  newline()
  header(`${icons.key} ${key}`)

  for (const v of matchingVars) {
    keyValue('ID', String(v.id))
    keyValue('Value', displayValue(v))
    keyValue('Environments', v.environments.map(e => e.name).join(', ') || 'None')
    keyValue('Include in Preview', v.include_in_preview ? 'Yes' : 'No')
    newline()
  }
}

export interface SetEnvVarOptions {
  environments?: string
  preview?: boolean
  update?: boolean
  secret?: boolean
  valueFile?: string
  valueStdin?: boolean
  trimTrailingNewline?: boolean
  /** `--generate-secret [bytes|laravel]`: `true` without a byte count. */
  generateSecret?: boolean | string
}

/** Laravel reads its application key from this variable, in its own format. */
const LARAVEL_APP_KEY = 'APP_KEY'

/**
 * The API's `generate` request for `--generate-secret [bytes|laravel]`, or
 * `undefined` without the flag. The server makes the value, so it is never
 * typed, piped or printed. `laravel`, and the bare flag on `APP_KEY`, ask
 * for a Laravel application key: 32 bytes behind `base64:`, the only form
 * its default cipher takes (a 64-character hex string it would refuse). A
 * byte count always asks for hex. Throws when the byte count is not 16 to 64.
 */
export function generateSecretRequest(
  option: boolean | string | undefined,
  key = ''
): { kind: 'secret' | 'laravel_app_key'; bytes?: number } | undefined {
  if (option === undefined || option === false) return undefined
  if (option === 'laravel' || (option === true && key === LARAVEL_APP_KEY)) {
    return { kind: 'laravel_app_key' }
  }
  if (option === true) return { kind: 'secret' }
  const bytes = Number(option)
  if (!Number.isInteger(bytes) || bytes < 16 || bytes > 64) {
    throw new Error(`--generate-secret takes a byte count from 16 to 64, or laravel, not "${option}"`)
  }
  return { kind: 'secret', bytes }
}

/**
 * The value for `vars set` from its argument, `--value-file` or
 * `--value-stdin`; `undefined` when none was given (the caller prompts).
 */
export async function resolveSetVarValue(
  key: string,
  value: string | undefined,
  options: SetEnvVarOptions,
  io?: ValueSourceIO
): Promise<string | undefined> {
  const resolved = await resolveValueSource(
    valueSourceInput(value, options as Record<string, unknown>),
    {
      subject: `the value for ${key}`,
      flags: { inline: '<value>', file: '--value-file', stdin: '--value-stdin' },
      newlineHint: true,
    },
    io
  )
  return resolved?.value
}

async function setEnvVar(
  projectFlag: string | undefined,
  key: string,
  value: string | undefined,
  options: SetEnvVarOptions
): Promise<void> {
  // Read the value before anything else, so a bad file or an empty pipe
  // fails fast, and stdin is consumed before any prompt could want it.
  const generate = generateSecretRequest(options.generateSecret, key)
  const sourcedValue = generate ? undefined : await resolveSetVarValue(key, value, options)
  if (generate && (value !== undefined || options.valueFile || options.valueStdin)) {
    throw new Error(`--generate-secret makes the value for ${key}: do not also pass one`)
  }
  if (generate && options.update) {
    throw new Error(
      `--generate-secret creates ${key}; to replace an existing variable's value, delete it first or pass the new value with --update`
    )
  }
  if (!generate && sourcedValue === undefined && !process.stdin.isTTY) {
    throw new Error(
      `Missing the value for ${key}: pass --value-file <path>, --value-stdin, or <value> (stdin is not a terminal, so it cannot be prompted for)`
    )
  }

  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(projectFlag)
  const project = resolved.slug

  // Get environments first
  const [existingVars, envs] = await withSpinner('Fetching environments...', async () => {
    const projectId = resolved.id

    const [varsResult, envsResult] = await Promise.all([
      getEnvironmentVariables({
        client,
        path: { project_id: projectId },
      }),
      getEnvironments({
        client,
        path: { project_id: projectId },
      }),
    ])

    if (varsResult.error) throw new Error(getErrorMessage(varsResult.error))
    if (envsResult.error) throw new Error(getErrorMessage(envsResult.error))

    return [varsResult.data ?? [], envsResult.data ?? []] as const
  })

  if (envs.length === 0) {
    errorOutput('No environments found. Create an environment first.')
    process.exitCode = 1
    return
  }

  // Check if variable already exists
  const existingVar = existingVars.find(v => v.key === key)
  if (generate && existingVar) {
    // Nothing was generated: fail, so a script does not go on with the
    // old value.
    throw new Error(`${key} already exists; --generate-secret only creates a new variable`)
  }

  // Prompt only when no source was given; mask the input for a secret. A
  // generated secret has no value here: the server makes it.
  const actualValue = generate ? '' : sourcedValue ?? (options.secret
    ? await promptPassword({ message: `Value for ${key} (secret)` })
    : await promptText({ message: `Value for ${key}`, required: true }))

  // Determine which environments to use
  let environmentIds: number[]
  if (options.environments) {
    // Parse comma-separated environment names
    const envNames = options.environments.split(',').map(n => n.trim().toLowerCase())
    environmentIds = []
    for (const name of envNames) {
      const env = envs.find(e =>
        e.name.toLowerCase() === name || e.slug === name
      )
      if (!env) {
        errorOutput(`Environment "${name}" not found`)
        info(`Available environments: ${envs.map(e => e.name).join(', ')}`)
        return
      }
      environmentIds.push(env.id)
    }
  } else {
    // Interactive environment selection
    const choices = envs.map(e => ({
      name: `${e.name} ${e.is_preview ? '(preview)' : ''}`,
      value: e.id,
    }))

    // Default to all environments if not updating
    if (existingVar && options.update) {
      environmentIds = existingVar.environments.map(e => e.id)
    } else {
      environmentIds = await pickEnvironments(choices)
    }
  }

  const projectId = resolved.id
  const includeInPreview = resolvePreviewInclusion(options.preview, options.update, existingVar?.include_in_preview)

  let saved: EnvironmentVariableResponse | undefined
  if (existingVar && options.update) {
    // Update existing variable
    await withSpinner(`Updating ${key}...`, async () => {
      const { data, error } = await updateEnvironmentVariable({
        client,
        path: { project_id: projectId, var_id: existingVar.id },
        body: {
          key,
          value: actualValue,
          environment_ids: environmentIds,
          include_in_preview: includeInPreview,
          // Only sent when --secret is passed. Omitting it leaves the existing
          // flag untouched; sending false against an already-secret variable is
          // rejected by the API, since promotion is deliberately one-way.
          ...(options.secret ? { is_secret: true } : {}),
        },
      })
      if (error) throw new Error(getErrorMessage(error))
      saved = data
    })
    success(`Updated ${key}${options.secret ? ' (secret)' : ''}`)
  } else {
    // Create new variable
    await withSpinner(`Setting ${key}...`, async () => {
      const { data, error } = await createEnvironmentVariable({
        client,
        path: { project_id: projectId },
        body: {
          key,
          value: actualValue,
          environment_ids: environmentIds,
          include_in_preview: includeInPreview,
          ...(options.secret || generate ? { is_secret: true } : {}),
          ...(generate ? { generate } : {}),
        },
      })
      if (error) throw new Error(getErrorMessage(error))
      saved = data
    })
    success(`Set ${key}${generate ? ' (generated secret)' : options.secret ? ' (secret)' : ''}`)
  }

  if (saved?.secret_suggestion) {
    warning(
      `${saved.secret_suggestion.message}. Consider rotating it and storing it as a secret: ` +
        `temps environments vars set ${key} --update --secret --value-file <path>`
    )
  }

  info(`Environments: ${envs.filter(e => environmentIds.includes(e.id)).map(e => e.name).join(', ')}`)
  info(includeInPreview
    ? 'Current and future preview environments are also included.'
    : 'Other and future preview environments are excluded (use --preview to include them).')
}

/**
 * The interactive environment picker. When stdin is not a terminal (the value
 * was piped in, e.g. `op read … | temps environments vars set KEY --value-stdin`)
 * it prompts on the controlling terminal instead; with no terminal at all it
 * fails, since an unanswerable prompt would otherwise end the command silently.
 */
export async function pickEnvironments(
  choices: Array<{ name: string; value: number }>,
  openTerminal: () => tty.ReadStream = () => new tty.ReadStream(fs.openSync('/dev/tty', 'r'))
): Promise<number[]> {
  if (process.stdin.isTTY) return promptCheckbox({ message: 'Select environments', choices })
  let input: tty.ReadStream
  try {
    input = openTerminal()
  } catch {
    throw new Error(
      'stdin is not a terminal, so the environments cannot be picked interactively: pass --environments <names>'
    )
  }
  try {
    return await promptCheckbox({ message: 'Select environments', choices }, { input, output: process.stderr })
  } finally {
    input.destroy()
  }
}

export function resolvePreviewInclusion(
  requested: boolean | undefined,
  updating: boolean | undefined,
  existing: boolean | undefined,
): boolean {
  return requested ?? (updating ? existing ?? false : false)
}

async function deleteEnvVar(
  project: string,
  key: string,
  options: { environment?: string; force?: boolean }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(project)
  const projectId = resolved.id

  const [vars, environments] = await withSpinner('Fetching variables...', async () => {
    const [varsResult, envsResult] = await Promise.all([
      getEnvironmentVariables({
        client,
        path: { project_id: projectId },
      }),
      getEnvironments({
        client,
        path: { project_id: projectId },
      }),
    ])

    if (varsResult.error) throw new Error(getErrorMessage(varsResult.error))
    if (envsResult.error) throw new Error(getErrorMessage(envsResult.error))

    return [varsResult.data ?? [], envsResult.data ?? []] as const
  })

  // Find variables with the given key
  const matchingVars = vars.filter(v => v.key === key)

  if (matchingVars.length === 0) {
    errorOutput(`Variable "${key}" not found`)
    return
  }

  let varToDelete: EnvironmentVariableResponse | undefined

  if (options.environment) {
    // Find variable in specific environment
    const targetEnv = environments.find(
      e => e.name.toLowerCase() === options.environment!.toLowerCase() ||
           e.slug === options.environment!.toLowerCase()
    )
    if (!targetEnv) {
      errorOutput(`Environment "${options.environment}" not found`)
      return
    }

    varToDelete = matchingVars.find(v =>
      v.environments.some(e => e.id === targetEnv.id)
    )
    if (!varToDelete) {
      errorOutput(`Variable "${key}" not found in environment "${options.environment}"`)
      return
    }
  } else if (matchingVars.length === 1) {
    varToDelete = matchingVars[0]
  } else {
    // Multiple variables with same key, ask user which one
    const choices = matchingVars.map(v => ({
      name: `${key} (ID: ${v.id}) - Environments: ${v.environments.map(e => e.name).join(', ')}`,
      value: v.id,
    }))

    const selectedId = await promptSelect({
      message: `Multiple variables found for "${key}". Select which one to delete:`,
      choices,
    }) as number

    varToDelete = matchingVars.find(v => v.id === selectedId)
  }

  if (!varToDelete) {
    errorOutput('No variable selected')
    return
  }

  // Confirm deletion
  if (!options.force) {
    const envNames = varToDelete.environments.map(e => e.name).join(', ')
    const confirmed = await promptConfirm({
      message: `Delete "${key}" from environments: ${envNames}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner(`Deleting ${key}...`, async () => {
    const { error } = await deleteEnvironmentVariable({
      client,
      path: { project_id: projectId, var_id: varToDelete!.id },
    })
    if (error) throw new Error(getErrorMessage(error))
  })

  success(`Deleted ${key}`)
}

async function importEnvVars(
  project: string,
  file: string | undefined,
  options: { environments?: string; overwrite?: boolean }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(project)
  const projectId = resolved.id

  // Default to .env in current directory
  const filePath = file ?? '.env'
  const absolutePath = path.isAbsolute(filePath) ? filePath : path.resolve(process.cwd(), filePath)

  // Check if file exists
  if (!fs.existsSync(absolutePath)) {
    errorOutput(`File not found: ${absolutePath}`)
    return
  }

  // Parse .env file
  const content = fs.readFileSync(absolutePath, 'utf-8')
  const variables = parseEnvFile(content)

  if (Object.keys(variables).length === 0) {
    warning('No variables found in file')
    return
  }

  info(`Found ${Object.keys(variables).length} variables in ${filePath}`)

  // Get environments
  const [existingVars, envs] = await withSpinner('Fetching environments...', async () => {
    const [varsResult, envsResult] = await Promise.all([
      getEnvironmentVariables({
        client,
        path: { project_id: projectId },
      }),
      getEnvironments({
        client,
        path: { project_id: projectId },
      }),
    ])

    if (varsResult.error) throw new Error(getErrorMessage(varsResult.error))
    if (envsResult.error) throw new Error(getErrorMessage(envsResult.error))

    return [varsResult.data ?? [], envsResult.data ?? []] as const
  })

  if (envs.length === 0) {
    errorOutput('No environments found. Create an environment first.')
    return
  }

  // Determine which environments to use
  let environmentIds: number[]
  if (options.environments) {
    const envNames = options.environments.split(',').map(n => n.trim().toLowerCase())
    environmentIds = []
    for (const name of envNames) {
      const env = envs.find(e =>
        e.name.toLowerCase() === name || e.slug === name
      )
      if (!env) {
        errorOutput(`Environment "${name}" not found`)
        return
      }
      environmentIds.push(env.id)
    }
  } else {
    // Interactive selection
    const choices = envs.map(e => ({
      name: `${e.name} ${e.is_preview ? '(preview)' : ''}`,
      value: e.id,
    }))

    const selected = await promptCheckbox({
      message: 'Select environments to import into',
      choices,
    })
    environmentIds = selected
  }
  if (environmentIds.length === 0) {
    // Nothing selected would make every variable project-wide, inherited
    // by every non-preview environment.
    errorOutput('No environment selected. Select at least one environment to import into.')
    return
  }

  const { created, updated, skipped, failed } = await applyEnvVariables(
    variables,
    existingVars,
    Boolean(options.overwrite),
    envs.filter(environment => environmentIds.includes(environment.id)),
    envImportRequests(projectId, {
      create: request => createEnvironmentVariable({ client, ...request }),
      update: request => updateEnvironmentVariable({ client, ...request }),
    }),
    failure,
  )

  newline()
  const summary = `${created} created, ${updated} updated, ${skipped} skipped`
  if (failed > 0) failure(`Import incomplete: ${summary}, ${failed} failed`)
  else success(`Import complete: ${summary}`)
  if (skipped > 0 && !options.overwrite) {
    info(`Use ${colors.bold('--overwrite')} to update existing variables`)
  }
}

async function exportEnvVars(
  project: string,
  options: { environment?: string; output?: string }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = (await resolveProjectFlag(project)).id

  const [vars, environments] = await withSpinner('Fetching environment variables...', async () => {
    const [varsResult, envsResult] = await Promise.all([
      getEnvironmentVariables({
        client,
        path: { project_id: projectId },
      }),
      getEnvironments({
        client,
        path: { project_id: projectId },
      }),
    ])

    if (varsResult.error) throw new Error(getErrorMessage(varsResult.error))
    if (envsResult.error) throw new Error(getErrorMessage(envsResult.error))

    return [varsResult.data ?? [], envsResult.data ?? []] as const
  })

  let filteredVars = vars

  if (options.environment) {
    const targetEnv = environments.find(
      e => e.name.toLowerCase() === options.environment!.toLowerCase() ||
           e.slug === options.environment!.toLowerCase()
    )
    if (!targetEnv) {
      errorOutput(`Environment "${options.environment}" not found`)
      info(`Available environments: ${environments.map(e => e.name).join(', ')}`)
      return
    }
    filteredVars = vars.filter(v =>
      v.environments.some(e => e.id === targetEnv.id)
    )
  }

  if (filteredVars.length === 0) {
    warning('No environment variables to export')
    return
  }

  // Write-only secrets have no readable value at all. Drop them, but say so
  // explicitly rather than emitting an empty assignment that would blank the
  // variable wherever this file gets loaded.
  const secretVars = filteredVars.filter(v => v.is_secret)
  const exportableVars = filteredVars.filter(v => !v.is_secret)

  if (secretVars.length > 0) {
    warning(
      `Skipping ${secretVars.length} write-only secret(s): ${secretVars.map(v => v.key).join(', ')}. ` +
        'Their values are never returned by the API — set them by hand where you need them.'
    )
  }

  const targetEnvId = options.environment
    ? environments.find(
        e => e.name.toLowerCase() === options.environment!.toLowerCase() ||
             e.slug === options.environment!.toLowerCase()
      )?.id
    : undefined

  const { resolved, failed } = await withSpinner(
    'Resolving values...',
    () => resolveEnvVarValues(projectId, exportableVars, targetEnvId)
  )

  if (failed.length > 0) {
    errorOutput(
      `Could not read ${failed.length} value(s): ${failed.join(', ')}. ` +
        'Reading plaintext needs the secrets:read or environments:write permission. Nothing was written — ' +
        'a partial export would silently blank these variables.'
    )
    // Non-zero exit so `export -o .env && deploy` cannot march on with a stale
    // or missing file believing the export succeeded.
    process.exitCode = 1
    return
  }

  // Generate .env content
  const envContent = exportableVars
    .map(v => {
      const value = resolved.get(v.id) ?? ''
      const escapedValue = value.includes('\n') || value.includes('"')
        ? `"${value.replace(/"/g, '\\"').replace(/\n/g, '\\n')}"`
        : value.includes(' ') || value.includes('#')
          ? `"${value}"`
          : value
      return `${v.key}=${escapedValue}`
    })
    .join('\n')

  if (options.output) {
    const outputPath = path.isAbsolute(options.output)
      ? options.output
      : path.resolve(process.cwd(), options.output)
    fs.writeFileSync(outputPath, envContent + '\n')
    success(`Exported ${exportableVars.length} variables to ${options.output}`)
  } else {
    // Output to stdout
    console.log(envContent)
  }
}

// ============ Resources Command ============

interface ResourcesOptions {
  project?: string
  cpu?: string
  memory?: string
  cpuRequest?: string
  memoryRequest?: string
  json?: boolean
}

export interface ResourceUpdateBody {
  /** Microcores (1_000_000 = one core). */
  cpu_limit?: number | null
  /** Microcores (1_000_000 = one core). */
  cpu_request?: number | null
  memory_limit?: number | null
  memory_request?: number | null
}

/** Parse a whole number, rejecting trailing junk (`512mb`) and decimals. */
function parseWholeNumber(value: string): number | undefined {
  const trimmed = value.trim()
  return /^\d+$/.test(trimmed) ? Number(trimmed) : undefined
}

/**
 * Parse and validate the --cpu/--memory/--cpu-request/--memory-request flags
 * into the API's update body. The CPU flags take millicores and are converted
 * to the microcores the API stores. A request left unspecified defaults to the
 * limit being set in the same call — otherwise a container could get a limit
 * with no matching guaranteed minimum, which the scheduler would silently
 * treat as "no request" rather than "same as limit".
 */
export function parseResourceUpdate(
  options: Pick<ResourcesOptions, 'cpu' | 'memory' | 'cpuRequest' | 'memoryRequest'>
): { body: ResourceUpdateBody } | { error: string } {
  const updateBody: ResourceUpdateBody = {}

  let cpuLimit: number | undefined
  if (options.cpu) {
    const parsed = parseMillicores(options.cpu, 'CPU', true)
    if ('error' in parsed) return parsed
    cpuLimit = parsed.microcores
    updateBody.cpu_limit = cpuLimit
  }

  let memoryLimit: number | undefined
  if (options.memory) {
    memoryLimit = parseWholeNumber(options.memory)
    if (memoryLimit === undefined || memoryLimit <= 0) {
      return { error: 'Memory must be a positive number (MB)' }
    }
    updateBody.memory_limit = memoryLimit
  }

  if (options.cpuRequest) {
    const parsed = parseMillicores(options.cpuRequest, 'CPU request', false)
    if ('error' in parsed) return parsed
    updateBody.cpu_request = parsed.microcores
  } else if (cpuLimit !== undefined) {
    // Default request to same as limit when setting limit
    updateBody.cpu_request = cpuLimit
  }

  if (options.memoryRequest) {
    const memoryRequest = parseWholeNumber(options.memoryRequest)
    if (memoryRequest === undefined || memoryRequest <= 0) {
      return { error: 'Memory request must be a positive number (MB)' }
    }
    updateBody.memory_request = memoryRequest
  } else if (memoryLimit !== undefined) {
    // Default request to same as limit when setting limit
    updateBody.memory_request = memoryLimit
  }

  return { body: updateBody }
}

async function resourcesCmd(environment: string, options: ResourcesOptions): Promise<void> {
  // Validate the flags before any network call, so a bad value fails fast and
  // with a non-zero exit (a script passing microcores from the old workaround
  // must stop instead of carrying on as if it worked).
  const hasResourceOptions = options.cpu || options.memory || options.cpuRequest || options.memoryRequest
  const parsed = hasResourceOptions ? parseResourceUpdate(options) : undefined
  if (parsed && 'error' in parsed) {
    errorOutput(parsed.error)
    process.exitCode = 1
    return
  }

  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(options.project)
  const projectId = resolved.id

  // Find environment by slug
  const envs = await withSpinner('Fetching environments...', async () => {
    const { data, error } = await getEnvironments({
      client,
      path: { project_id: projectId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })

  const targetEnv = envs.find(
    e => e.slug === environment || e.name.toLowerCase() === environment.toLowerCase()
  )

  if (!targetEnv) {
    errorOutput(`Environment "${environment}" not found`)
    info(`Available environments: ${envs.map(e => e.slug).join(', ')}`)
    return
  }

  if (parsed) {
    // Update resources
    const updateBody = parsed.body

    const updatedEnv = await withSpinner('Updating resources...', async () => {
      const { data, error } = await updateEnvironmentSettings({
        client,
        path: { project_id: projectId, env_id: targetEnv.id },
        body: updateBody,
      })
      if (error) throw new Error(getErrorMessage(error))
      return data
    })

    if (options.json) {
      const config = updatedEnv?.deployment_config
      json({
        environment: updatedEnv?.slug,
        cpu_limit: config?.cpuLimit,
        cpu_request: config?.cpuRequest,
        memory_limit: config?.memoryLimit,
        memory_request: config?.memoryRequest,
      })
      return
    }

    newline()
    success(`Resources updated for ${resolved.slug}/${environment}`)
    newline()
    displayResources(updatedEnv)
    for (const message of await placementWarnings(targetEnv.id)) {
      warning(message)
    }
  } else {
    // Display current resources
    if (options.json) {
      const config = targetEnv.deployment_config
      json({
        environment: targetEnv.slug,
        cpu_limit: config?.cpuLimit,
        cpu_request: config?.cpuRequest,
        memory_limit: config?.memoryLimit,
        memory_request: config?.memoryRequest,
      })
      return
    }

    newline()
    header(`${icons.folder} Resources for ${resolved.slug}/${environment}`)
    newline()
    displayResources(targetEnv)
  }
}

/**
 * What the scheduler warns about placing the environment with its new
 * resources, e.g. a replica that needs more memory than a best-effort node
 * has in total. Advisory: when the dry run is not available to this token
 * (it needs settings access) the update has still succeeded, so nothing is
 * printed.
 */
async function placementWarnings(environmentId: number): Promise<string[]> {
  try {
    const { data, error } = await adminExplainEnvironmentPlacement({
      client,
      path: { environment_id: environmentId },
    })
    if (error || !data) return []
    return data.warnings
  } catch {
    return []
  }
}

/** Render a CPU value stored in microcores (1_000_000 = one core). */
export function formatCpu(microcores: number | null | undefined): string {
  if (microcores == null) return colors.muted('not set')
  return formatMicrocores(microcores)
}

export function formatMemory(mb: number | null | undefined): string {
  if (mb == null) return colors.muted('not set')
  if (mb >= 1024) {
    return `${mb}MB (${(mb / 1024).toFixed(1)}GB)`
  }
  return `${mb}MB`
}

function displayResources(env: EnvironmentResponse | null | undefined): void {
  if (!env) return

  const config = env.deployment_config

  keyValue('CPU Limit', formatCpu(config?.cpuLimit))
  keyValue('CPU Request', formatCpu(config?.cpuRequest))
  keyValue('Memory Limit', formatMemory(config?.memoryLimit))
  keyValue('Memory Request', formatMemory(config?.memoryRequest))
  newline()

  info(`${colors.bold('Limits')} = maximum resources the container can use`)
  info(`${colors.bold('Requests')} = recorded with the settings, not currently enforced`)
  newline()
  info(`Example: ${colors.muted('temps env resources my-project production --cpu 1000 --memory 512')}`)
}

// ============ Request Timeouts Command ============

interface TimeoutsOptions {
  project?: string
  request?: string
  sseIdle?: string
  websocketIdle?: string
  inherit?: boolean
  json?: boolean
}

function formatTimeout(seconds: number | null | undefined): string {
  if (seconds == null) return colors.muted('inherit (project/global default)')
  if (seconds === 0) return colors.muted('no timeout (explicit override)')
  return `${seconds}s`
}

async function timeoutsCmd(environment: string, options: TimeoutsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(options.project)
  const projectId = resolved.id

  const envs = await withSpinner('Fetching environments...', async () => {
    const { data, error } = await getEnvironments({
      client,
      path: { project_id: projectId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })

  const targetEnv = envs.find(
    e => e.slug === environment || e.name.toLowerCase() === environment.toLowerCase()
  )

  if (!targetEnv) {
    errorOutput(`Environment "${environment}" not found`)
    info(`Available environments: ${envs.map(e => e.slug).join(', ')}`)
    return
  }

  const hasSetOptions = options.request || options.sseIdle || options.websocketIdle
  if (hasSetOptions && options.inherit) {
    errorOutput('Pass either --inherit or one of --request/--sse-idle/--websocket-idle, not both')
    return
  }

  if (hasSetOptions || options.inherit) {
    const updateBody: {
      request_timeout_seconds?: number | null
      sse_idle_timeout_seconds?: number | null
      websocket_idle_timeout_seconds?: number | null
    } = {}

    if (options.inherit) {
      updateBody.request_timeout_seconds = null
      updateBody.sse_idle_timeout_seconds = null
      updateBody.websocket_idle_timeout_seconds = null
    } else {
      if (options.request) {
        const seconds = parseInt(options.request, 10)
        if (isNaN(seconds) || seconds < 0) {
          errorOutput('--request must be 0 (no timeout) or a positive number of seconds')
          return
        }
        updateBody.request_timeout_seconds = seconds
      }
      if (options.sseIdle) {
        const seconds = parseInt(options.sseIdle, 10)
        if (isNaN(seconds) || seconds < 0) {
          errorOutput('--sse-idle must be 0 (no timeout) or a positive number of seconds')
          return
        }
        updateBody.sse_idle_timeout_seconds = seconds
      }
      if (options.websocketIdle) {
        const seconds = parseInt(options.websocketIdle, 10)
        if (isNaN(seconds) || seconds < 0) {
          errorOutput('--websocket-idle must be 0 (no timeout) or a positive number of seconds')
          return
        }
        updateBody.websocket_idle_timeout_seconds = seconds
      }
    }

    const updatedEnv = await withSpinner('Updating timeouts...', async () => {
      const { data, error } = await updateEnvironmentSettings({
        client,
        path: { project_id: projectId, env_id: targetEnv.id },
        body: updateBody,
      })
      if (error) throw new Error(getErrorMessage(error))
      return data
    })

    const config = updatedEnv?.deployment_config
    if (options.json) {
      json({
        environment: updatedEnv?.slug,
        request_timeout_seconds: config?.requestTimeoutSeconds ?? null,
        sse_idle_timeout_seconds: config?.sseIdleTimeoutSeconds ?? null,
        websocket_idle_timeout_seconds: config?.websocketIdleTimeoutSeconds ?? null,
      })
      return
    }

    newline()
    success(`Timeouts updated for ${resolved.slug}/${environment}`)
    newline()
    keyValue('HTTP request timeout', formatTimeout(config?.requestTimeoutSeconds))
    keyValue('SSE idle timeout', formatTimeout(config?.sseIdleTimeoutSeconds))
    keyValue('WebSocket idle timeout', formatTimeout(config?.websocketIdleTimeoutSeconds))
  } else {
    const config = targetEnv.deployment_config
    if (options.json) {
      json({
        environment: targetEnv.slug,
        request_timeout_seconds: config?.requestTimeoutSeconds ?? null,
        sse_idle_timeout_seconds: config?.sseIdleTimeoutSeconds ?? null,
        websocket_idle_timeout_seconds: config?.websocketIdleTimeoutSeconds ?? null,
      })
      return
    }

    newline()
    header(`${icons.folder} Request timeouts for ${resolved.slug}/${environment}`)
    newline()
    keyValue('HTTP request timeout', formatTimeout(config?.requestTimeoutSeconds))
    keyValue('SSE idle timeout', formatTimeout(config?.sseIdleTimeoutSeconds))
    keyValue('WebSocket idle timeout', formatTimeout(config?.websocketIdleTimeoutSeconds))
    newline()
    info('An unset value inherits the project default, then the operator\'s global default —')
    info('which is "no timeout" unless an operator has configured one. Nonzero values are')
    info('always clamped to the global hard ceiling regardless of what\'s configured here.')
    newline()
    info(`Set it with: ${colors.muted('temps env timeouts ' + environment + ' --request 30 --sse-idle 900')}`)
    info(`Force no timeout: ${colors.muted('temps env timeouts ' + environment + ' --request 0')}`)
    info(`Clear overrides: ${colors.muted('temps env timeouts ' + environment + ' --inherit')}`)
  }
}

// ============ Force HTTPS Command ============

interface ForceHttpsOptions {
  project?: string
  enable?: boolean
  disable?: boolean
  inherit?: boolean
  json?: boolean
}

/**
 * Render the tri-state override. `null`/`undefined` is deliberately NOT shown
 * as "disabled": it means the proxy falls back to its default, which redirects
 * any host that has an active TLS certificate.
 */
export function describeForceHttps(value: boolean | null | undefined): string {
  if (value === true) return colors.success('always redirect')
  if (value === false) return colors.warning('never redirect')
  return colors.muted('inherit (redirect only when the host has a certificate)')
}

async function forceHttpsCmd(environment: string, options: ForceHttpsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const chosen = [
    options.enable ? '--enable' : null,
    options.disable ? '--disable' : null,
    options.inherit ? '--inherit' : null,
  ].filter((flag): flag is string => flag !== null)

  if (chosen.length > 1) {
    errorOutput(`Pass only one of --enable, --disable, or --inherit (got ${chosen.join(' ')})`)
    return
  }

  const resolved = await resolveProjectFlag(options.project)

  const projectId = resolved.id

  const envs = await withSpinner('Fetching environments...', async () => {
    const { data, error } = await getEnvironments({
      client,
      path: { project_id: projectId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })

  const targetEnv = envs.find(
    e => e.slug === environment || e.name.toLowerCase() === environment.toLowerCase()
  )

  if (!targetEnv) {
    errorOutput(`Environment "${environment}" not found`)
    info(`Available environments: ${envs.map(e => e.slug).join(', ')}`)
    return
  }

  if (chosen.length === 0) {
    // Read-only view
    if (options.json) {
      json({ environment: targetEnv.slug, force_https: targetEnv.force_https ?? null })
      return
    }

    newline()
    header(`${icons.folder} HTTPS redirect for ${resolved.slug}/${targetEnv.slug}`)
    newline()
    keyValue('Force HTTPS', describeForceHttps(targetEnv.force_https))
    newline()
    info('Set it with --enable, --disable, or --inherit')
    info(
      `Requests under ${colors.muted('/.well-known/acme-challenge/')} are never redirected, ` +
        'so Let\'s Encrypt HTTP-01 validation keeps working in every mode'
    )
    newline()
    return
  }

  // `--inherit` sends an explicit JSON null to clear the override; the API
  // distinguishes that from an absent field ("leave unchanged").
  const nextValue: boolean | null = options.enable ? true : options.disable ? false : null

  const updatedEnv = await withSpinner('Updating HTTPS redirect...', async () => {
    const { data, error } = await updateEnvironmentSettings({
      client,
      path: { project_id: projectId, env_id: targetEnv.id },
      body: { force_https: nextValue },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  if (options.json) {
    json({ environment: updatedEnv?.slug, force_https: updatedEnv?.force_https ?? null })
    return
  }

  newline()
  success(`HTTPS redirect updated for ${resolved.slug}/${targetEnv.slug}`)
  newline()
  keyValue('Force HTTPS', describeForceHttps(updatedEnv?.force_https))
  newline()

  if (nextValue === true) {
    info('Plain HTTP requests now get a 301 to the HTTPS URL, even if no certificate is registered here')
    info('Use this when TLS is terminated upstream (CDN or external load balancer)')
  } else if (nextValue === false) {
    warning('Plain HTTP requests are served as-is — clients can reach this environment without TLS')
  } else {
    info('Following the proxy default: redirect only when the host has an active certificate')
  }
  newline()
}

// ============ Container Exec Command ============

interface ContainerExecOptions {
  project?: string
  enable?: boolean
  disable?: boolean
  json?: boolean
}

/**
 * Whether this server's host policy refuses container exec whatever the
 * environment's setting says: `true`, `false`, or `null` when the server did
 * not say (an older server, or a read it refused).
 */
export interface ContainerExecHostPolicy {
  denied: boolean | null
  reason: string | null
}

const HOST_POLICY_UNKNOWN: ContainerExecHostPolicy = { denied: null, reason: null }

export function describeContainerExec(enabled: boolean | null | undefined, deniedByHostPolicy = false): string {
  if (deniedByHostPolicy) {
    return enabled === true
      ? colors.warning('allowed here, but refused by this server\'s host policy (no session opens)')
      : colors.muted('refused (and this server\'s host policy refuses it too)')
  }
  return enabled === true
    ? colors.warning('allowed (exec and terminal sessions open a shell in the containers)')
    : colors.muted('refused')
}

/** What `--json` prints: the saved setting, and whether this server refuses exec anyway. */
export function containerExecJson(
  environment: string,
  enabled: boolean,
  hostPolicy: ContainerExecHostPolicy
): Record<string, unknown> {
  return {
    environment,
    container_exec_enabled: enabled,
    denied_by_host_policy: hostPolicy.denied,
    host_policy_reason: hostPolicy.reason,
  }
}

/**
 * Ask the server whether its host policy refuses container exec. Never fails
 * the command: the setting can be read and changed without the answer, and
 * turning it off must not depend on it.
 */
async function readContainerExecHostPolicy(projectId: number, environmentId: number): Promise<ContainerExecHostPolicy> {
  try {
    const { data, error } = await getContainerExecAvailability({
      client,
      path: { project_id: projectId, environment_id: environmentId },
    })
    if (error || !data) return HOST_POLICY_UNKNOWN
    return { denied: data.denied_by_host_policy, reason: data.reason ?? null }
  } catch {
    return HOST_POLICY_UNKNOWN
  }
}

function printContainerExecHostPolicy(hostPolicy: ContainerExecHostPolicy): void {
  if (hostPolicy.denied !== true) return
  newline()
  warning('This server\'s host policy refuses container exec: the setting is kept, and has no effect until the denial is lifted')
  if (hostPolicy.reason) info(hostPolicy.reason)
}

async function containerExecCmd(environment: string, options: ContainerExecOptions): Promise<void> {
  if (options.enable && options.disable) {
    errorOutput('Pass only one of --enable or --disable')
    return
  }

  await requireAuth()
  await setupClient()

  // `--project 4` is the project with ID 4, not a slug lookup for "4".
  const resolved = await resolveProjectFlag(options.project)
  const projectId = resolved.id

  const envs = await withSpinner('Fetching environments...', async () => {
    const { data, error } = await getEnvironments({
      client,
      path: { project_id: projectId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })

  const targetEnv = envs.find(
    e => e.slug === environment || e.name.toLowerCase() === environment.toLowerCase()
  )
  if (!targetEnv) {
    errorOutput(`Environment "${environment}" not found`)
    info(`Available environments: ${envs.map(e => e.slug).join(', ')}`)
    return
  }

  if (!options.enable && !options.disable) {
    const enabled = targetEnv.deployment_config?.containerExecEnabled ?? false
    const hostPolicy = await readContainerExecHostPolicy(projectId, targetEnv.id)
    if (options.json) {
      json(containerExecJson(targetEnv.slug, enabled, hostPolicy))
      return
    }
    newline()
    header(`${icons.folder} Container exec for ${resolved.slug}/${targetEnv.slug}`)
    newline()
    keyValue('Exec and terminal', describeContainerExec(enabled, hostPolicy.denied === true))
    printContainerExecHostPolicy(hostPolicy)
    newline()
    info('Set it with --enable or --disable')
    newline()
    return
  }

  const nextValue = options.enable === true
  const updatedEnv = await withSpinner('Updating container exec...', async () => {
    const { data, error } = await updateEnvironmentSettings({
      client,
      path: { project_id: projectId, env_id: targetEnv.id },
      body: { container_exec_enabled: nextValue },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })
  const enabled = updatedEnv?.deployment_config?.containerExecEnabled ?? nextValue
  // After the write, so the setting is saved whatever this read does.
  const hostPolicy = await readContainerExecHostPolicy(projectId, targetEnv.id)
  const refusedHere = hostPolicy.denied === true

  if (options.json) {
    json(containerExecJson(updatedEnv?.slug ?? targetEnv.slug, enabled, hostPolicy))
    return
  }

  newline()
  if (enabled && refusedHere) {
    warning(`Container exec saved as allowed for ${resolved.slug}/${targetEnv.slug}, but this server refuses it`)
  } else {
    success(`Container exec ${enabled ? 'allowed' : 'refused'} for ${resolved.slug}/${targetEnv.slug}`)
  }
  newline()
  keyValue('Exec and terminal', describeContainerExec(enabled, refusedHere))
  printContainerExecHostPolicy(hostPolicy)
  if (enabled && !refusedHere) {
    newline()
    // Only the setting is known: the answer covers this server, not the
    // worker a container runs on, and it may not have come at all.
    info(`This allows ${colors.muted('POST /api/projects/{id}/environments/{env}/containers/{container_id}/exec')} and the terminal WebSocket, unless the host policy of the machine a container runs on refuses them`)
    if (hostPolicy.denied === null) info('Could not check this server\'s own host policy')
  }
  newline()
}

// ============ Scale Command ============

/** Validate a --replicas value. Zero is allowed (scale to nothing); negative
 *  and non-numeric input are rejected before ever reaching the API. */
export function parseReplicaCount(
  value: string
): { replicas: number; warning?: string } | { error: string } {
  const replicaCount = parseInt(value, 10)
  if (isNaN(replicaCount) || replicaCount < 0) {
    return { error: 'Replicas must be a non-negative number' }
  }
  if (replicaCount > 10) {
    return {
      replicas: replicaCount,
      warning: `Setting ${replicaCount} replicas. This may consume significant resources.`,
    }
  }
  return { replicas: replicaCount }
}

async function scaleCmd(
  options: { project?: string; environment: string; replicas?: string; loadBalancing?: string; json?: boolean }
): Promise<void> {
  let routing: NonNullable<Parameters<typeof updateEnvironmentSettings>[0]>['body'] = {}
  if (options.loadBalancing !== undefined) {
    try {
      const parsed = JSON.parse(options.loadBalancing)
      if (parsed !== null && (typeof parsed !== 'object' || Array.isArray(parsed))) throw new Error('Expected a policy object or null')
      routing = { load_balancing: parsed }
    } catch {
      errorOutput('Invalid --load-balancing JSON: expected a policy object or null')
      process.exitCode = 1
      return
    }
  }
  // Validate before any network call so a bad count fails fast and non-zero.
  const parsedReplicas = options.replicas !== undefined ? parseReplicaCount(options.replicas) : undefined
  if (parsedReplicas && 'error' in parsedReplicas) {
    errorOutput(parsedReplicas.error)
    process.exitCode = 1
    return
  }

  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(options.project)

  const environment = options.environment
  const projectId = resolved.id

  // Find environment by slug
  const envs = await withSpinner('Fetching environments...', async () => {
    const { data, error } = await getEnvironments({
      client,
      path: { project_id: projectId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })

  const targetEnv = envs.find(
    e => e.slug === environment || e.name.toLowerCase() === environment.toLowerCase()
  )

  if (!targetEnv) {
    errorOutput(`Environment "${environment}" not found`)
    info(`Available environments: ${envs.map(e => e.slug).join(', ')}`)
    return
  }

  if (parsedReplicas || options.loadBalancing !== undefined) {
    // Set replicas
    const replicaCount = parsedReplicas?.replicas
    if (parsedReplicas?.warning) {
      warning(parsedReplicas.warning)
    }

    const updatedEnv = await withSpinner(options.loadBalancing !== undefined ? 'Updating replica routing...' : `Scaling to ${replicaCount} replica${replicaCount !== 1 ? 's' : ''}...`, async () => {
      const { data, error } = await updateEnvironmentSettings({
        client,
        path: { project_id: projectId, env_id: targetEnv.id },
        body: { ...routing, ...(replicaCount !== undefined ? { replicas: replicaCount } : {}) },
      })
      if (error) throw new Error(getErrorMessage(error))
      return data
    })

    if (options.json) {
      json({
        environment: updatedEnv?.slug,
        replicas: updatedEnv?.deployment_config?.replicas ?? 1,
        load_balancing: updatedEnv?.deployment_config?.loadBalancing ?? null,
      })
      return
    }

    newline()
    success(options.loadBalancing !== undefined ? `Updated routing for ${resolved.slug}/${environment}` : `Scaled ${resolved.slug}/${environment} to ${replicaCount} replica${replicaCount !== 1 ? 's' : ''}`)
    newline()
    info(options.loadBalancing !== undefined ? 'Routing changes apply on the next route-table refresh.' : 'Note: Scaling takes effect on the next deployment or restart')
  } else {
    // Display current replicas
    const currentReplicas = targetEnv.deployment_config?.replicas ?? 1

    if (options.json) {
      json({
        environment: targetEnv.slug,
        replicas: currentReplicas,
        load_balancing: targetEnv.deployment_config?.loadBalancing ?? null,
      })
      return
    }

    newline()
    header(`${icons.folder} Scale for ${resolved.slug}/${environment}`)
    newline()
    keyValue('Current Replicas', String(currentReplicas))
    newline()
    info(`To scale: ${colors.muted(`bunx @temps-sdk/cli env scale -p ${resolved.slug} -e ${environment} --replicas <count>`)}`)
    info(`Example: ${colors.muted(`bunx @temps-sdk/cli env scale -p ${resolved.slug} -e ${environment} --replicas 3`)}`)
  }
}

// ============ Cron Jobs Commands ============

async function resolveEnvironmentId(projectId: number, environment: string): Promise<number> {
  const { data, error } = await getEnvironments({
    client,
    path: { project_id: projectId },
  })
  if (error) throw new Error(getErrorMessage(error))

  const envs = data ?? []
  const targetEnv = envs.find(
    e => e.slug === environment || e.name.toLowerCase() === environment.toLowerCase()
  )

  if (!targetEnv) {
    const available = envs.map(e => e.slug).join(', ')
    throw new Error(`Environment "${environment}" not found. Available: ${available}`)
  }

  return targetEnv.id
}

async function listCrons(
  project: string,
  environment: string,
  options: { json?: boolean }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(project)
  const projectId = resolved.id

  const cronsList = await withSpinner('Fetching cron jobs...', async () => {
    const envId = await resolveEnvironmentId(projectId, environment)

    const { data, error } = await getEnvironmentCrons({
      client,
      path: { project_id: projectId, env_id: envId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })

  if (options.json) {
    json(cronsList)
    return
  }

  newline()
  header(`${icons.folder} Cron Jobs for ${project}/${environment} (${cronsList.length})`)

  if (cronsList.length === 0) {
    info('No cron jobs found')
    newline()
    return
  }

  const columns: TableColumn<CronInfo>[] = [
    { header: 'ID', key: 'id', color: (v) => colors.muted(String(v)) },
    { header: 'Schedule', key: 'schedule', color: (v) => colors.bold(v) },
    { header: 'Path', key: 'path', color: (v) => colors.primary(v) },
    { header: 'Next Run', accessor: (c) => c.next_run ?? '-', color: (v) => colors.muted(v) },
    { header: 'Created', accessor: (c) => c.created_at },
  ]

  printTable(cronsList, columns, { style: 'minimal' })
  newline()
}

async function showCron(
  project: string,
  environment: string,
  options: { id: string; json?: boolean }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(project)
  const projectId = resolved.id

  const cronId = parseInt(options.id, 10)
  if (isNaN(cronId)) {
    errorOutput('Cron job ID must be a number')
    return
  }

  const cron = await withSpinner('Fetching cron job...', async () => {
    const envId = await resolveEnvironmentId(projectId, environment)

    const { data, error } = await getCronById({
      client,
      path: { project_id: projectId, env_id: envId, cron_id: cronId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  if (!cron) {
    errorOutput(`Cron job with ID ${cronId} not found`)
    return
  }

  if (options.json) {
    json(cron)
    return
  }

  newline()
  header(`${icons.folder} Cron Job #${cron.id}`)
  newline()
  keyValue('ID', String(cron.id))
  keyValue('Schedule', cron.schedule)
  keyValue('Path', cron.path)
  keyValue('Next Run', cron.next_run ?? colors.muted('not scheduled'))
  keyValue('Created', cron.created_at)
  keyValue('Updated', cron.updated_at)
  if (cron.deleted_at) {
    keyValue('Deleted', cron.deleted_at)
  }
  newline()
}

async function listCronExecutions(
  project: string,
  environment: string,
  options: { id: string; page?: string; perPage?: string; json?: boolean }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await resolveProjectFlag(project)
  const projectId = resolved.id

  const cronId = parseInt(options.id, 10)
  if (isNaN(cronId)) {
    errorOutput('Cron job ID must be a number')
    return
  }

  const page = options.page ? parseInt(options.page, 10) : undefined
  const perPage = options.perPage ? parseInt(options.perPage, 10) : undefined

  const executions = await withSpinner('Fetching cron executions...', async () => {
    const envId = await resolveEnvironmentId(projectId, environment)

    const { data, error } = await getCronExecutions({
      client,
      path: { project_id: projectId, env_id: envId, cron_id: cronId },
      query: { page, per_page: perPage },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })

  if (options.json) {
    json(executions)
    return
  }

  newline()
  header(`${icons.folder} Executions for Cron Job #${cronId} (${executions.length})`)

  if (executions.length === 0) {
    info('No executions found')
    newline()
    return
  }

  const columns: TableColumn<CronExecutionInfo>[] = [
    { header: 'ID', key: 'id', color: (v) => colors.muted(String(v)) },
    {
      header: 'Status',
      accessor: formatCronRunStatus,
      color: (v) => {
        if (v === 'running') return colors.warning(v)
        if (v === 'skipped') return colors.muted(v)
        if (v === 'failed') return colors.error(v)
        const code = parseInt(v, 10)
        if (code >= 200 && code < 300) return colors.success(v)
        if (code >= 400) return colors.error(v)
        return colors.warning(v)
      },
    },
    { header: 'URL', key: 'url', color: (v) => colors.primary(v) },
    {
      header: 'Response Time',
      accessor: formatCronRunDuration,
    },
    { header: 'Executed At', key: 'executed_at' },
    {
      header: 'Error',
      accessor: (e) => e.error_message ?? '-',
      color: (v) => v !== '-' ? colors.error(v) : colors.muted(v),
    },
  ]

  printTable(executions, columns, { style: 'minimal' })
  newline()
}

type CronRun = Pick<CronExecutionInfo, 'state' | 'status_code' | 'response_time_ms'>

/**
 * What the Status column says about one cron run. A call still waiting for its
 * answer and a skipped occurrence have no status code (the API sends 0), so
 * they show their state instead; a run that failed without an answer shows
 * `failed` rather than a status of 0.
 */
export function formatCronRunStatus(e: CronRun): string {
  if (e.state === 'running' || e.state === 'skipped') return e.state
  if (e.status_code > 0) return String(e.status_code)
  return e.state
}

/** How long the run took, or `-` while it has no answer yet or was never made. */
export function formatCronRunDuration(e: CronRun): string {
  if (e.state === 'running' || e.state === 'skipped') return '-'
  return `${e.response_time_ms}ms`
}

// Helper function to parse .env file content
// parseEnvFile is now imported from '../../lib/env-file.js'
