// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// `temps registry-logins`: the accounts Temps pulls private images with.

import type { Command } from 'commander'
import { client } from '../../lib/api-client.js'
import {
  checkRegistryLogin,
  createRegistryLogin,
  deleteRegistryLogin,
  getRegistryLogin,
  listRegistryLogins,
  updateRegistryLogin,
} from '../../api/sdk.gen.js'
import type { RegistryLoginResponse, UpdateRegistryLoginRequest } from '../../api/types.gen.js'
import { call, confirmRisk, connect, parseIntegerFlag, resolveProjectFlag, type JsonOption } from '../../lib/command-kit.js'
import { addCredentialSources } from '../../lib/value-source.js'
import { printTable, type TableColumn } from '../../ui/table.js'
import { promptPassword } from '../../ui/prompts.js'
import { header, icons, info, json, keyValue, newline, success, warning } from '../../ui/output.js'
import { ValidationError } from '../../utils/errors.js'

interface ListOptions extends JsonOption {
  page?: string
  perPage?: string
}

interface AddOptions extends JsonOption {
  name?: string
  username: string
  password?: string
  project?: string[]
  expires?: string
}

interface UpdateOptions extends JsonOption {
  name?: string
  registry?: string
  username?: string
  password?: string
  project?: string[]
  allProjects?: boolean
  expires?: string
  expectedRevision?: string
  enable?: boolean
  disable?: boolean
}

const STATUS: Record<RegistryLoginResponse['status'], string> = {
  unchecked: 'not checked yet',
  working: 'working',
  rejected: 'rejected by the registry',
  unreachable: 'registry not reachable',
  blocked: 'not checked: private address',
}

/**
 * An `--expires` value as the API takes it: a date means the end of that day
 * in UTC, `never` removes it.
 */
export function parseExpiry(value: string): string | null {
  const given = value.trim()
  if (given.toLowerCase() === 'never') return null
  const date = new Date(/^\d{4}-\d{2}-\d{2}$/.test(given) ? `${given}T23:59:59Z` : given)
  // `new Date` rolls 2027-02-30 over into March.
  if (Number.isNaN(date.getTime()) || (given.length === 10 && !date.toISOString().startsWith(given))) {
    throw new ValidationError(`--expires must be a date such as 2027-01-31, or "never" (got "${value}")`)
  }
  return date.toISOString()
}

function loginId(raw: string): { login_id: number } {
  return { login_id: parseIntegerFlag(raw, 'The registry login ID', 1) }
}

async function projectIds(projects: string[] | undefined): Promise<number[] | undefined> {
  if (projects === undefined) return undefined
  const ids: number[] = []
  for (const project of projects) ids.push((await resolveProjectFlag(project)).id)
  return ids
}

function projectsLabel(login: RegistryLoginResponse): string {
  if (!login.project_ids) return 'every project'
  return login.project_ids.length === 0 ? 'none' : login.project_ids.join(', ')
}

function statusLabel(login: RegistryLoginResponse): string {
  return login.enabled ? STATUS[login.status] : 'off'
}

function printLogin(login: RegistryLoginResponse): void {
  newline()
  header(`${icons.info} ${login.name}`)
  keyValue('ID', login.id)
  keyValue('Registry', login.plain_http ? `http://${login.registry}` : login.registry)
  keyValue('Username', login.username)
  keyValue('Password', '***')
  keyValue('Project IDs', projectsLabel(login))
  keyValue('Expires', login.expires_at ?? 'never')
  keyValue('Status', statusLabel(login))
  if (login.status_detail) keyValue('Reason', login.status_detail)
  newline()
}

export function registerRegistryLoginsCommands(program: Command): void {
  const logins = program
    .command('registry-logins')
    .description('Accounts used to pull private images from container registries')

  logins
    .command('list')
    .alias('ls')
    .description('List registry logins')
    .option('--page <n>', 'Page number')
    .option('--per-page <n>', 'Logins per page (at most 100)')
    .option('--json', 'Output in JSON format')
    .action(listAction)

  logins
    .command('show <id>')
    .description('Show a registry login, without its password')
    .option('--json', 'Output in JSON format')
    .action(showAction)

  addCredentialSources(
    logins
      .command('add <registry>')
      .description('Add a login for a registry, such as ghcr.io or docker.io, and try it')
      .requiredOption('-u, --username <username>', 'Username at the registry')
      .option('--password <password>', 'Password or access token (prefer --password-stdin)')
      .option('-n, --name <name>', 'Name to recognise it by (default: the registry)')
      .option('-p, --project <projects...>', 'Only these projects may use it: slugs or IDs (default: every project)')
      .option('--expires <date>', 'When the password stops working, to be warned a week before')
      .option('--json', 'Output in JSON format')
      .action(addAction),
    [{ flag: 'password', what: 'the registry password' }],
  )

  addCredentialSources(
    logins
      .command('update <id>')
      .description('Change a registry login; what is not given stays as it is')
      .option('-n, --name <name>', 'New name')
      .option('--registry <registry>', 'Move it to another registry (needs the password again)')
      .option('-u, --username <username>', 'New username')
      .option('--password <password>', 'New password or access token (prefer --password-stdin)')
      .option('-p, --project <projects...>', 'Only these projects may use it: slugs or IDs')
      .option('--all-projects', 'Every project may use it')
      .option('--expires <date>', 'When the password stops working, or "never"')
      .option('--enable', 'Use it again')
      .option('--disable', 'Keep it without using it')
      .option('--expected-revision <revision>', 'Refuse the change if the login is no longer at this revision (from show --json)')
      .option('--json', 'Output in JSON format')
      .action(updateAction),
    [{ flag: 'password', what: 'the registry password' }],
  )

  logins
    .command('check <id>')
    .description('Ask the registry whether it accepts a login')
    .option('--json', 'Output in JSON format')
    .action(checkAction)

  logins
    .command('remove <id>')
    .alias('rm')
    .description('Delete a registry login; running containers are not touched')
    .option('-y, --yes', 'Skip the confirmation')
    .option('--json', 'Output in JSON format')
    .action(removeAction)
}

const COLUMNS: TableColumn<RegistryLoginResponse>[] = [
  { header: 'ID', accessor: (login) => String(login.id) },
  { header: 'Name', accessor: (login) => login.name },
  { header: 'Registry', accessor: (login) => login.registry },
  { header: 'Username', accessor: (login) => login.username },
  { header: 'Project IDs', accessor: projectsLabel },
  { header: 'Expires', accessor: (login) => login.expires_at?.slice(0, 10) ?? 'never' },
  { header: 'Status', accessor: statusLabel },
]

async function listAction(options: ListOptions): Promise<void> {
  const query = {
    page: options.page === undefined ? undefined : parseIntegerFlag(options.page, '--page', 1),
    page_size: options.perPage === undefined ? undefined : parseIntegerFlag(options.perPage, '--per-page', 1, 100),
  }
  await connect()
  const page = await call('Could not list registry logins', () => listRegistryLogins({ client, query }))
  if (options.json) {
    json(page)
    return
  }
  newline()
  header(`${icons.info} Registry logins (${page.total})`)
  if (page.total === 0) {
    info('None yet: private images are pulled without a login. Add one with `temps registry-logins add <registry>`.')
  } else if (page.items.length === 0) {
    info(`Page ${page.page} is past the last one.`)
  } else {
    printTable(page.items, COLUMNS)
  }
  newline()
}

async function showAction(id: string, options: JsonOption): Promise<void> {
  const path = loginId(id)
  await connect()
  const login = await call('Could not read the registry login', () => getRegistryLogin({ client, path }))
  if (options.json) json(login)
  else printLogin(login)
}

async function addAction(registry: string, options: AddOptions): Promise<void> {
  const expires = options.expires === undefined ? undefined : parseExpiry(options.expires)
  await connect()
  const project_ids = await projectIds(options.project)
  const password =
    options.password ??
    (await promptPassword({ message: `Password for ${options.username} at ${registry}`, toStderr: options.json }))
  const saved = await call('Could not add the registry login', () =>
    createRegistryLogin({
      client,
      body: { registry, username: options.username, password, name: options.name, project_ids, expires_at: expires },
    }),
  )
  await reportSaved(saved, 'Registry login added', options)
}

async function updateAction(id: string, options: UpdateOptions): Promise<void> {
  const path = loginId(id)
  if (options.enable && options.disable) throw new ValidationError('Use either --enable or --disable, not both')
  if (options.project && options.allProjects) throw new ValidationError('Use either --project or --all-projects, not both')
  const change: UpdateRegistryLoginRequest = {
    name: options.name,
    registry: options.registry,
    username: options.username,
    password: options.password,
    expires_at: options.expires === undefined ? undefined : parseExpiry(options.expires),
    enabled: options.enable ? true : options.disable ? false : undefined,
    project_ids: options.allProjects ? null : undefined,
  }
  if (options.project === undefined && Object.values(change).every((value) => value === undefined)) {
    throw new ValidationError('Nothing to change: give at least one option')
  }
  if (options.expectedRevision !== undefined) {
    change.expected_revision = parseIntegerFlag(options.expectedRevision, '--expected-revision', 1)
  }
  await connect()
  if (options.project) change.project_ids = await projectIds(options.project)
  const saved = await call('Could not change the registry login', () => updateRegistryLogin({ client, path, body: change }))
  await reportSaved(saved, 'Registry login saved', options)
}

/** Try what was just saved, so a wrong password shows now and not at the next deployment. */
async function reportSaved(saved: RegistryLoginResponse, done: string, options: JsonOption): Promise<void> {
  let login = saved
  if (saved.enabled) {
    try {
      login = await call('Could not check the registry login', () =>
        checkRegistryLogin({ client, path: { login_id: saved.id } }),
      )
    } catch (error) {
      // It is saved; failing here would make a script add it twice.
      warning(error instanceof Error ? error.message : String(error))
    }
  }
  if (options.json) {
    json(login)
    return
  }
  success(done)
  printLogin(login)
  if (login.status === 'rejected') warning('The registry does not accept this login: check the username and password')
}

async function checkAction(id: string, options: JsonOption): Promise<void> {
  const path = loginId(id)
  await connect()
  const login = await call('Could not check the registry login', () => checkRegistryLogin({ client, path }))
  if (options.json) json(login)
  else printLogin(login)
  if (login.status === 'rejected') process.exitCode = 1
}

async function removeAction(id: string, options: JsonOption & { yes?: boolean }): Promise<void> {
  const path = loginId(id)
  await connect()
  // Read only to be asked about: a key that may delete a login need not be one that may read it.
  if (!options.yes) {
    const login = await call('Could not read the registry login', () => getRegistryLogin({ client, path }))
    const confirmed = await confirmRisk(
      [`Private images from ${login.registry} are no longer pulled with "${login.name}"`],
      'Delete this registry login?',
      false,
      options.json,
    )
    if (!confirmed) return
  }
  await call('Could not delete the registry login', () => deleteRegistryLogin({ client, path }))
  if (options.json) json({ deleted: path.login_id })
  else success(`Registry login ${path.login_id} deleted`)
}
