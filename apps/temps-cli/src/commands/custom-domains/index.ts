// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  listCustomDomainsForProject,
  createCustomDomain,
  getCustomDomain,
  updateCustomDomain,
  deleteCustomDomain,
  getEnvironments,
  linkCustomDomainToCertificate,
} from '../../api/sdk.gen.js'
import type { CustomDomainResponse, EnvironmentResponse } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'
import { promptText, promptConfirm, promptSelect } from '../../ui/prompts.js'
import { newline, header, icons, json, colors, success, info, keyValue, failure, cancelled } from '../../ui/output.js'

interface ListOptions {
  projectId: string
  json?: boolean
}

interface CreateOptions {
  projectId: string
  domain?: string
  environmentId?: string
  branch?: string
  redirectTo?: string
  statusCode?: string
  service?: string
  yes?: boolean
}

interface ShowOptions {
  projectId: string
  domainId: string
  json?: boolean
}

interface UpdateOptions {
  projectId: string
  domainId: string
  domain?: string
  environmentId?: string
  branch?: string
  redirectTo?: string
  statusCode?: string
  service?: string
}

interface RemoveOptions {
  projectId: string
  domainId: string
  force?: boolean
  yes?: boolean
}

interface LinkCertOptions {
  projectId: string
  domainId: string
  certificateId: string
}

/** Custom-domain API timestamps are ISO 8601 strings in UTC. */
/** The redirect codes the server answers with; anything else is stored by mistake. */
const REDIRECT_STATUS_CODES = [301, 302, 303, 307, 308]

/**
 * The status a redirect is answered with, as the proxy picks it: the stored
 * code when it is a redirect code, otherwise 301, marked as the default.
 */
export function redirectStatusLabel(stored: number | null | undefined): string {
  return stored != null && REDIRECT_STATUS_CODES.includes(stored) ? String(stored) : '301 (default)'
}

export function customDomainTimestamp(timestamp: string): Date {
  return new Date(timestamp)
}

export function registerCustomDomainsCommands(program: Command): void {
  const customDomains = program
    .command('custom-domains')
    .alias('cdom')
    .description('Manage project custom domains')

  customDomains
    .command('list')
    .alias('ls')
    .description('List custom domains for a project')
    .requiredOption('--project-id <id>', 'Project ID')
    .option('--json', 'Output in JSON format')
    .action(listCustomDomains)

  customDomains
    .command('create')
    .alias('add')
    .description('Create a custom domain for a project')
    .requiredOption('--project-id <id>', 'Project ID')
    .option('-d, --domain <domain>', 'Domain name')
    .option('--environment-id <id>', "Environment ID (default: the project's production environment)")
    .option('--branch <branch>', 'Branch name')
    .option('--redirect-to <url>', 'Redirect target URL')
    .option('--status-code <code>', 'HTTP status code for redirects (the server uses 301 when left out)')
    .option('--service <name>', 'Docker Compose service the domain routes to (compose projects only)')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(createCustomDomainAction)

  customDomains
    .command('show')
    .description('Show custom domain details')
    .requiredOption('--project-id <id>', 'Project ID')
    .requiredOption('--domain-id <id>', 'Custom domain ID')
    .option('--json', 'Output in JSON format')
    .action(showCustomDomain)

  customDomains
    .command('update')
    .description('Update a custom domain')
    .requiredOption('--project-id <id>', 'Project ID')
    .requiredOption('--domain-id <id>', 'Custom domain ID')
    .option('-d, --domain <domain>', 'New domain name')
    .option('--environment-id <id>', 'New environment ID')
    .option('--branch <branch>', 'New branch name')
    .option('--redirect-to <url>', 'New redirect target URL')
    .option('--status-code <code>', 'New HTTP status code for redirects')
    .option('--service <name>', 'Docker Compose service the domain routes to ("" routes to the default service)')
    .action(updateCustomDomainAction)

  customDomains
    .command('remove')
    .alias('rm')
    .description('Remove a custom domain')
    .requiredOption('--project-id <id>', 'Project ID')
    .requiredOption('--domain-id <id>', 'Custom domain ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation (alias for --force)')
    .action(removeCustomDomain)

  customDomains
    .command('link-cert')
    .description('Link a custom domain to a certificate')
    .requiredOption('--project-id <id>', 'Project ID')
    .requiredOption('--domain-id <id>', 'Custom domain ID')
    .requiredOption('--certificate-id <id>', 'Certificate ID')
    .action(linkCertificate)
}

async function listCustomDomains(options: ListOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const domainsData = await withSpinner('Fetching custom domains...', async () => {
    const { data, error } = await listCustomDomainsForProject({
      client,
      path: { project_id: projectId },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data?.domains ?? []
  })

  if (options.json) {
    json(domainsData)
    return
  }

  newline()
  header(`${icons.globe} Custom Domains for Project ${projectId} (${domainsData.length})`)

  if (domainsData.length === 0) {
    info('No custom domains configured')
    info(`Run: temps custom-domains create --project-id ${projectId} --domain example.com -y`)
    newline()
    return
  }

  const columns: TableColumn<CustomDomainResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Domain', key: 'domain', color: (v) => colors.bold(v) },
    { header: 'Status', key: 'status', color: (v) => statusBadge(v) },
    { header: 'Environment', accessor: (d) => d.environment?.name ?? '-' },
    { header: 'Branch', accessor: (d) => d.branch ?? '-' },
    { header: 'Redirect', accessor: (d) => d.redirect_to ?? '-', color: (v) => colors.muted(v) },
    { header: 'Created', accessor: (d) => customDomainTimestamp(d.created_at).toLocaleDateString(), color: (v) => colors.muted(v) },
  ]

  printTable(domainsData, columns, { style: 'minimal' })
  newline()
}

/**
 * The environment a domain belongs to when `--environment-id` is omitted:
 * the project's production environment, else its only non-preview one, else
 * `undefined` when the project has nothing a domain can point at.
 *
 * Preview environments are excluded because they come and go with their
 * branch, taking a custom domain's route with them.
 */
export function defaultEnvironment(
  environments: Pick<EnvironmentResponse, 'id' | 'name' | 'slug' | 'is_preview'>[],
): Pick<EnvironmentResponse, 'id' | 'name' | 'slug' | 'is_preview'> | undefined {
  const durable = environments.filter((environment) => !environment.is_preview)
  return (
    durable.find((environment) => environment.slug === 'production' || environment.name.toLowerCase() === 'production') ??
    durable[0]
  )
}

/**
 * The environments a domain can be created for. Fails with the API's own
 * explanation rather than sending environment 0, which the server rejects
 * with "Environment 0 not found" (#2438).
 */
async function projectEnvironments(projectId: number): Promise<EnvironmentResponse[]> {
  const { data, error } = await getEnvironments({ client, path: { project_id: projectId } })
  if (error || !data) {
    throw new Error(`Could not read the environments of project ${projectId}: ${getErrorMessage(error)}`)
  }
  return data
}

async function createCustomDomainAction(options: CreateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  let domain: string
  let environmentId: number

  if (options.yes && options.domain) {
    domain = options.domain
  } else {
    domain = options.domain || await promptText({
      message: 'Domain name',
      required: true,
    })
  }

  // `--environment-id` used to default to `0`, which is no environment: every
  // run without the flag was rejected with "Environment 0 not found" and no
  // domain was created (#2438). Without the flag the project's environments
  // are read and one is chosen — picked on a terminal, the production one
  // under `--yes`.
  if (options.environmentId) {
    environmentId = parseInt(options.environmentId, 10)
  } else {
    const environments = await withSpinner('Fetching environments...', () => projectEnvironments(projectId))
    const fallback = defaultEnvironment(environments)
    if (!fallback) {
      failure(`Project ${projectId} has no environment a custom domain can point at`)
      info(`Create one first: temps environments create --project ${projectId}`)
      return
    }
    if (options.yes) {
      environmentId = fallback.id
      info(`Using environment ${colors.bold(fallback.name)} (${fallback.id})`)
    } else {
      const picked = await promptSelect({
        message: 'Environment',
        choices: environments.map((environment) => ({
          name: `${environment.name} (${environment.id})`,
          value: String(environment.id),
          description: environment.is_preview ? 'Preview environment' : undefined,
        })),
        default: String(fallback.id),
      })
      environmentId = parseInt(picked, 10)
    }
  }

  if (isNaN(environmentId)) {
    failure('Invalid environment ID')
    return
  }

  newline()
  info(`Adding custom domain ${colors.bold(domain)} to project ${projectId}`)

  const result = await withSpinner('Creating custom domain...', async () => {
    const { data, error } = await createCustomDomain({
      client,
      path: { project_id: projectId },
      body: {
        domain,
        environment_id: environmentId,
        ...(options.branch && { branch: options.branch }),
        ...(options.redirectTo && { redirect_to: options.redirectTo }),
        ...(options.statusCode && { status_code: parseInt(options.statusCode, 10) }),
        ...(options.service && { service_name: options.service }),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  newline()
  success(`Custom domain ${colors.bold(domain)} created`)
  if (result?.id) {
    info(`Domain ID: ${result.id}`)
    info(`Status: ${result.status}`)
  }
}

async function showCustomDomain(options: ShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const domainId = parseInt(options.domainId, 10)
  if (isNaN(domainId)) {
    failure('Invalid domain ID')
    return
  }

  const domain = await withSpinner('Fetching custom domain...', async () => {
    const { data, error } = await getCustomDomain({
      client,
      path: { project_id: projectId, domain_id: domainId },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Custom domain ${options.domainId} not found`)
    }
    return data
  })

  if (options.json) {
    json(domain)
    return
  }

  newline()
  header(`${icons.globe} ${domain.domain}`)
  keyValue('ID', domain.id)
  keyValue('Domain', domain.domain)
  keyValue('Status', statusBadge(domain.status))
  keyValue('Project ID', domain.project_id)
  if (domain.environment) {
    keyValue('Environment', `${domain.environment.name} (${domain.environment.slug})`)
  }
  if (domain.branch) {
    keyValue('Branch', domain.branch)
  }
  if (domain.redirect_to) {
    keyValue('Redirect To', domain.redirect_to)
    keyValue('Status Code', redirectStatusLabel(domain.status_code))
  }
  if (domain.domain_id) {
    keyValue('Linked Domain ID', domain.domain_id)
  }
  if (domain.expiration_time) {
    keyValue('Certificate Expires', customDomainTimestamp(domain.expiration_time).toLocaleString())
  }
  if (domain.last_renewed) {
    keyValue('Last Renewed', customDomainTimestamp(domain.last_renewed).toLocaleString())
  }
  if (domain.message) {
    keyValue('Message', domain.message)
  }
  keyValue('Created', customDomainTimestamp(domain.created_at).toLocaleString())
  keyValue('Updated', customDomainTimestamp(domain.updated_at).toLocaleString())
  newline()
}

// Only includes a field when the caller actually passed the flag, so an
// omitted option never overwrites existing state via a sparse PATCH. An
// explicitly empty `--branch ''`/`--redirect-to ''` clears the field (sent as
// `null`) rather than being dropped, which is the only way to unset it.
export function buildCustomDomainUpdateBody(options: {
  domain?: string
  environmentId?: string
  branch?: string
  redirectTo?: string
  statusCode?: string
  service?: string
}): Record<string, unknown> {
  const body: Record<string, unknown> = {}
  if (options.domain) {
    body.domain = options.domain
  }
  if (options.environmentId) {
    body.environment_id = parseInt(options.environmentId, 10)
  }
  if (options.branch !== undefined) {
    body.branch = options.branch || null
  }
  if (options.redirectTo !== undefined) {
    body.redirect_to = options.redirectTo || null
  }
  if (options.statusCode) {
    body.status_code = parseInt(options.statusCode, 10)
  }
  if (options.service !== undefined) {
    body.service_name = options.service || null
  }
  return body
}

async function updateCustomDomainAction(options: UpdateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const domainId = parseInt(options.domainId, 10)
  if (isNaN(domainId)) {
    failure('Invalid domain ID')
    return
  }

  const body = buildCustomDomainUpdateBody(options)

  if (Object.keys(body).length === 0) {
    failure('No update options provided')
    info('Use --domain, --environment-id, --branch, --redirect-to, --status-code or --service to update fields')
    return
  }

  const result = await withSpinner('Updating custom domain...', async () => {
    const { data, error } = await updateCustomDomain({
      client,
      path: { project_id: projectId, domain_id: domainId },
      body: body as never,
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success(`Custom domain #${domainId} updated`)
  if (result?.domain) {
    info(`Domain: ${result.domain}`)
  }
}

async function removeCustomDomain(options: RemoveOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const domainId = parseInt(options.domainId, 10)
  if (isNaN(domainId)) {
    failure('Invalid domain ID')
    return
  }

  // Get domain details first for confirmation message
  const { data: domain, error: getError } = await getCustomDomain({
    client,
    path: { project_id: projectId, domain_id: domainId },
  })

  if (getError || !domain) {
    failure(`Custom domain ${options.domainId} not found`)
    return
  }

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    const confirmed = await promptConfirm({
      message: `Remove custom domain "${domain.domain}"?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Removing custom domain...', async () => {
    const { error } = await deleteCustomDomain({
      client,
      path: { project_id: projectId, domain_id: domainId },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`Custom domain "${domain.domain}" removed`)
}

async function linkCertificate(options: LinkCertOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parseInt(options.projectId, 10)
  if (isNaN(projectId)) {
    failure('Invalid project ID')
    return
  }

  const domainId = parseInt(options.domainId, 10)
  if (isNaN(domainId)) {
    failure('Invalid domain ID')
    return
  }

  const certificateId = parseInt(options.certificateId, 10)
  if (isNaN(certificateId)) {
    failure('Invalid certificate ID')
    return
  }

  const result = await withSpinner('Linking certificate...', async () => {
    const { data, error } = await linkCustomDomainToCertificate({
      client,
      path: { project_id: projectId, domain_id: domainId, certificate_id: certificateId },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success(`Certificate #${certificateId} linked to custom domain #${domainId}`)
  if (result?.domain) {
    info(`Domain: ${result.domain}`)
    info(`Status: ${result.status}`)
  }
}
