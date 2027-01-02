// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  listEmailDomains,
  createEmailDomain,
  importEmailDomain,
  getDomain as getEmailDomain,
  deleteEmailDomain,
  getDomainByName as getEmailDomainByName,
  getDomainDnsRecords as getEmailDomainDnsRecords,
  setupDns as setupEmailDns,
  verifyDomain as verifyEmailDomain,
  listEmailDomainProjects,
  authorizeEmailDomainProject,
  revokeEmailDomainProject,
  createProjectEmailDomain,
  verifyProjectEmailDomain,
  listFallbackProviders,
  addFallbackProvider,
  orderFallbackProviders,
  verifyFallbackProvider,
  removeFallbackProvider,
} from '../../api/sdk.gen.js'
import type { AuthorizedEmailDomainProjectResponse, EmailDomainResponse, DnsRecordResponse, FallbackProviderResponse } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'
import { promptText, promptConfirm } from '../../ui/prompts.js'
import {
  newline, header, icons, json, colors, success, info, warning,
  keyValue, formatDate, failure, cancelled,
} from '../../ui/output.js'

interface CreateOptions {
  domain?: string
  providerId?: string
  yes?: boolean
}

interface ImportOptions {
  domain?: string
  providerId?: string
  providerIdentityId?: string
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
  deleteFromProvider?: boolean
}

interface ByNameOptions {
  domain: string
  json?: boolean
}

interface DnsRecordsOptions {
  id: string
  json?: boolean
}

interface SetupDnsOptions {
  id: string
  dnsProviderId?: string
}

interface VerifyOptions {
  id: string
  projectId?: string
}

interface RegisterOptions {
  projectId: string
  domain: string
  providerId?: string
}

interface ProjectAuthorizationOptions {
  id: string
  projectId: string
  force?: boolean
  yes?: boolean
}

interface FallbackOptions {
  id: string
  providerId: string
}

interface AddFallbackOptions extends FallbackOptions {
  existing?: boolean
  providerIdentityId?: string
}

interface RemoveFallbackOptions extends FallbackOptions {
  deleteFromProvider?: boolean
  force?: boolean
  yes?: boolean
}

export function registerEmailDomainsCommands(program: Command): void {
  const emailDomains = program
    .command('email-domains')
    .alias('edom')
    .description('Manage email domains for transactional email')

  emailDomains
    .command('list')
    .alias('ls')
    .description('List all email domains')
    .option('--json', 'Output in JSON format')
    .action(listDomainsAction)

  emailDomains
    .command('create')
    .alias('add')
    .description('Create a new email domain')
    .option('-d, --domain <domain>', 'Domain name (e.g., mail.example.com)')
    .option('--provider-id <id>', 'Email provider ID')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(createDomainAction)

  emailDomains
    .command('import')
    .description(
      'Import an existing domain identity that was already provisioned in the provider console. ' +
      'Fetches the current verification state without re-creating the identity.'
    )
    .option('-d, --domain <domain>', 'Domain name (e.g., mail.example.com)')
    .option('--provider-id <id>', 'Email provider ID')
    .option(
      '--provider-identity-id <id>',
      'Provider-internal identity UUID (required for Scaleway; omit for SES)'
    )
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(importDomainAction)

  emailDomains
    .command('show')
    .description('Show email domain details')
    .requiredOption('--id <id>', 'Email domain ID')
    .option('--json', 'Output in JSON format')
    .action(showDomainAction)

  emailDomains
    .command('remove')
    .alias('rm')
    .description('Remove an email domain')
    .requiredOption('--id <id>', 'Email domain ID')
    .option('--delete-from-provider', 'Also delete the domain at the email provider (SES, etc.)')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeDomainAction)

  emailDomains
    .command('by-name')
    .description('Look up an email domain by domain name')
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .option('--json', 'Output in JSON format')
    .action(byNameAction)

  emailDomains
    .command('dns-records')
    .description('Get DNS records for an email domain')
    .requiredOption('--id <id>', 'Email domain ID')
    .option('--json', 'Output in JSON format')
    .action(dnsRecordsAction)

  emailDomains
    .command('setup-dns')
    .description('Setup DNS records using a configured DNS provider')
    .requiredOption('--id <id>', 'Email domain ID')
    .option('--dns-provider-id <id>', 'DNS provider ID to use')
    .action(setupDnsAction)

  emailDomains
    .command('verify')
    .description('Verify an email domain DNS configuration')
    .requiredOption('--id <id>', 'Email domain ID')
    .option(
      '--project-id <id>',
      'Verify a domain granted to this project through the project route (works with a project-scoped API key)'
    )
    .action(verifyDomainAction)

  emailDomains
    .command('register')
    .description(
      'Register a new sender domain for one project and grant it to that project only (works with a project-scoped API key); it sends nothing until verified'
    )
    .requiredOption('--project-id <id>', 'Project ID')
    .requiredOption('-d, --domain <domain>', 'Domain name (e.g., mail.example.com)')
    .option('--provider-id <id>', 'Email provider ID (optional when exactly one active provider exists)')
    .action(registerProjectDomainAction)

  emailDomains
    .command('projects')
    .description('List projects authorized to send through an email domain')
    .requiredOption('--id <id>', 'Email domain ID')
    .option('--json', 'Output in JSON format')
    .action(listAuthorizedProjectsAction)

  emailDomains
    .command('authorize-project')
    .description('Authorize a project to send through an email domain')
    .requiredOption('--id <id>', 'Email domain ID')
    .requiredOption('--project-id <id>', 'Project ID')
    .action(authorizeProjectAction)

  emailDomains
    .command('revoke-project')
    .description('Revoke a project\'s permission to send through an email domain')
    .requiredOption('--id <id>', 'Email domain ID')
    .requiredOption('--project-id <id>', 'Project ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(revokeProjectAction)

  emailDomains
    .command('fallbacks')
    .description('List the providers that send a domain\'s email when its own refuses it, in order')
    .requiredOption('--id <id>', 'Email domain ID')
    .option('--json', 'Output in JSON format')
    .action(listFallbacksAction)

  emailDomains
    .command('add-fallback')
    .description('Add a fallback provider to an email domain; it sends nothing until verified')
    .requiredOption('--id <id>', 'Email domain ID')
    .requiredOption('--provider-id <id>', 'Email provider ID')
    .option('--existing', 'The domain is already set up at this provider')
    .option(
      '--provider-identity-id <id>',
      'The provider\'s ID of that domain (required for Scaleway with --existing)'
    )
    .action(addFallbackAction)

  emailDomains
    .command('verify-fallback')
    .description('Verify an email domain at a fallback provider')
    .requiredOption('--id <id>', 'Email domain ID')
    .requiredOption('--provider-id <id>', 'Email provider ID')
    .action(verifyFallbackAction)

  emailDomains
    .command('order-fallbacks')
    .description('Set the order the fallback providers of an email domain are tried in')
    .requiredOption('--id <id>', 'Email domain ID')
    .requiredOption('--provider-ids <ids>', 'Every fallback provider ID, first to last (e.g., 4,7)')
    .action(orderFallbacksAction)

  emailDomains
    .command('remove-fallback')
    .description('Remove a fallback provider from an email domain')
    .requiredOption('--id <id>', 'Email domain ID')
    .requiredOption('--provider-id <id>', 'Email provider ID')
    .option('--delete-from-provider', 'Also delete the domain at that provider (SES, etc.)')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeFallbackAction)
}

function parseFallbackIds(options: FallbackOptions): { id: number; provider_id: number } | undefined {
  const id = parsePositiveSafeInteger(options.id)
  const providerId = parsePositiveSafeInteger(options.providerId)
  if (id === undefined || providerId === undefined) {
    failure('Domain ID and provider ID must both be positive integers')
    return undefined
  }
  return { id, provider_id: providerId }
}

function fallbackState(fallback: FallbackProviderResponse): string {
  if (!fallback.provider_is_active) return 'inactive'
  return fallback.status === 'verified' ? 'active' : fallback.status
}

/** The DNS records to publish: one value where a name has to serve all. */
function printFallbackRecords(fallback: FallbackProviderResponse): void {
  for (const record of fallback.dns_records) {
    // An MX record is not complete without it, and 0 is one.
    const priority = record.priority == null ? '' : ` (priority ${record.priority})`
    keyValue(
      record.record_type,
      `${record.name} -> ${record.combined_value ?? record.value}${priority}`
    )
    if (record.note) warning(record.note)
  }
}

async function listFallbacksAction(options: { id: string; json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()
  const id = parsePositiveSafeInteger(options.id)
  if (id === undefined) {
    failure('Domain ID must be a positive integer')
    return
  }
  const fallbacks = await withSpinner('Fetching fallback providers...', async () => {
    const { data, error } = await listFallbackProviders({ client, path: { id } })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })
  if (options.json) {
    json(fallbacks)
    return
  }

  newline()
  header(`${icons.info} Fallback Providers (${fallbacks.length})`)
  if (fallbacks.length === 0) {
    info('An email the domain\'s provider refuses is not sent by another one')
    info(`Run: temps email-domains add-fallback --id ${id} --provider-id <id>`)
    newline()
    return
  }
  const columns: TableColumn<FallbackProviderResponse>[] = [
    { header: 'Provider ID', key: 'provider_id', width: 12 },
    { header: 'Name', key: 'provider_name', color: (value) => colors.bold(value) },
    { header: 'Type', key: 'provider_type' },
    { header: 'Status', accessor: fallbackState, color: (value) => statusBadge(value) },
  ]
  printTable(fallbacks, columns, { style: 'minimal' })
  for (const fallback of fallbacks) {
    if (fallback.status === 'verified') continue
    newline()
    info(`DNS records ${fallback.provider_name} needs:`)
    printFallbackRecords(fallback)
  }
  newline()
}

async function addFallbackAction(options: AddFallbackOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const ids = parseFallbackIds(options)
  if (!ids) return
  const added = await withSpinner('Adding fallback provider...', async () => {
    const { data, error } = await addFallbackProvider({
      client,
      path: { id: ids.id },
      body: {
        provider_id: ids.provider_id,
        existing: options.existing ?? false,
        provider_identity_id: options.providerIdentityId ?? null,
      },
    })
    if (error || !data) throw new Error(getErrorMessage(error) ?? 'The server sent no answer')
    return data
  })
  success(`${added.provider_name} is now a fallback provider of email domain ${ids.id}`)
  if (added.status !== 'verified') {
    printFallbackRecords(added)
    info(`It sends once verified: temps email-domains verify-fallback --id ${ids.id} --provider-id ${ids.provider_id}`)
  }
}

async function verifyFallbackAction(options: FallbackOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const ids = parseFallbackIds(options)
  if (!ids) return
  const checked = await withSpinner('Verifying the domain...', async () => {
    const { data, error } = await verifyFallbackProvider({ client, path: ids })
    if (error || !data) throw new Error(getErrorMessage(error) ?? 'The server sent no answer')
    return data
  })
  if (checked.status === 'verified' && !checked.provider_is_active) {
    warning(`Email domain ${ids.id} is verified at ${checked.provider_name}, but the provider is disabled, so it does not send yet`)
    return
  }
  if (checked.status === 'verified') {
    success(`${checked.provider_name} can send for email domain ${ids.id}`)
    return
  }
  warning(`The domain is ${checked.status} at ${checked.provider_name}, so it does not send yet`)
  if (checked.verification_error) info(checked.verification_error)
  printFallbackRecords(checked)
}

async function orderFallbacksAction(options: { id: string; providerIds: string }): Promise<void> {
  await requireAuth()
  await setupClient()
  const id = parsePositiveSafeInteger(options.id)
  const parsed = options.providerIds.split(',').map((value) => parsePositiveSafeInteger(value.trim()))
  const providerIds = parsed.filter((value) => value !== undefined)
  if (id === undefined || providerIds.length !== parsed.length) {
    failure('Domain ID and provider IDs must be positive integers')
    return
  }
  const ordered = await withSpinner('Changing the order...', async () => {
    const { data, error } = await orderFallbackProviders({
      client,
      path: { id },
      body: { provider_ids: providerIds },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })
  success(`Tried in this order: ${ordered.map((fallback) => fallback.provider_name).join(', ')}`)
}

async function removeFallbackAction(options: RemoveFallbackOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const ids = parseFallbackIds(options)
  if (!ids) return
  if (!options.force && !options.yes) {
    const confirmed = await promptConfirm({
      message: `Remove fallback provider ${ids.provider_id} from email domain ${ids.id}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }
  await withSpinner('Removing fallback provider...', async () => {
    const { error } = await removeFallbackProvider({
      client,
      path: ids,
      query: { delete_from_provider: options.deleteFromProvider ?? false },
    })
    if (error) throw new Error(getErrorMessage(error))
  })
  success(`Provider ${ids.provider_id} no longer sends for email domain ${ids.id}`)
}

function parseAuthorizationIds(options: { id: string; projectId: string }): { domainId: number; projectId: number } | undefined {
  const domainId = parsePositiveSafeInteger(options.id)
  const projectId = parsePositiveSafeInteger(options.projectId)
  if (domainId === undefined || projectId === undefined) {
    failure('Domain ID and project ID must both be positive integers')
    return undefined
  }
  return { domainId, projectId }
}

function parsePositiveSafeInteger(value: string): number | undefined {
  if (!/^[1-9]\d*$/.test(value)) return undefined
  const parsed = Number(value)
  return Number.isSafeInteger(parsed) ? parsed : undefined
}

async function listAuthorizedProjectsAction(options: { id: string; json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()
  const domainId = parsePositiveSafeInteger(options.id)
  if (domainId === undefined) {
    failure('Domain ID must be a positive integer')
    return
  }

  const projects = await withSpinner('Fetching authorized projects...', async () => {
    const { data, error } = await listEmailDomainProjects({ client, path: { id: domainId } })
    if (error) throw new Error(getErrorMessage(error))
    return data ?? []
  })

  if (options.json) {
    json(projects)
    return
  }

  newline()
  header(`${icons.key} Authorized Projects (${projects.length})`)
  if (projects.length === 0) {
    info('No projects can send through this email domain yet')
    info(`Run: temps email-domains authorize-project --id ${domainId} --project-id <id>`)
    newline()
    return
  }
  const columns: TableColumn<AuthorizedEmailDomainProjectResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Project', key: 'name', color: (value) => colors.bold(value) },
    { header: 'Slug', key: 'slug', color: (value) => colors.muted(value) },
  ]
  printTable(projects, columns, { style: 'minimal' })
  newline()
}

async function authorizeProjectAction(options: ProjectAuthorizationOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const ids = parseAuthorizationIds(options)
  if (!ids) return
  await withSpinner('Authorizing project...', async () => {
    const { error } = await authorizeEmailDomainProject({
      client,
      path: { id: ids.domainId, project_id: ids.projectId },
    })
    if (error) throw new Error(getErrorMessage(error))
  })
  success(`Project ${ids.projectId} can now send through email domain ${ids.domainId}`)
}

async function revokeProjectAction(options: ProjectAuthorizationOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const ids = parseAuthorizationIds(options)
  if (!ids) return
  if (!options.force && !options.yes) {
    const confirmed = await promptConfirm({
      message: `Revoke project ${ids.projectId} from email domain ${ids.domainId}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }
  await withSpinner('Revoking project authorization...', async () => {
    const { error } = await revokeEmailDomainProject({
      client,
      path: { id: ids.domainId, project_id: ids.projectId },
    })
    if (error) throw new Error(getErrorMessage(error))
  })
  success(`Project ${ids.projectId} can no longer send through email domain ${ids.domainId}`)
}

async function listDomainsAction(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  const domains = await withSpinner('Fetching email domains...', async () => {
    const { data, error } = await listEmailDomains({ client })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(domains)
    return
  }

  newline()
  header(`${icons.globe} Email Domains (${domains.length})`)

  if (domains.length === 0) {
    info('No email domains configured')
    info('Run: temps email-domains create --domain mail.example.com --provider-id <id> -y')
    newline()
    return
  }

  const columns: TableColumn<EmailDomainResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Domain', key: 'domain', color: (v) => colors.bold(v) },
    { header: 'Status', key: 'status', color: (v) => statusBadge(v === 'verified' ? 'active' : v) },
    { header: 'Provider ID', key: 'provider_id' },
    { header: 'Last Verified', accessor: (d) => d.last_verified_at ? formatDate(d.last_verified_at) : '-', color: (v) => colors.muted(v) },
    { header: 'Created', accessor: (d) => formatDate(d.created_at), color: (v) => colors.muted(v) },
  ]

  printTable(domains, columns, { style: 'minimal' })
  newline()
}

async function createDomainAction(options: CreateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  let domain: string
  let providerId: number

  const isAutomation = options.yes && options.domain && options.providerId

  if (isAutomation) {
    domain = options.domain!
    providerId = parseInt(options.providerId!, 10)
    if (isNaN(providerId)) {
      failure('Invalid provider ID')
      return
    }
  } else {
    domain = options.domain || await promptText({
      message: 'Domain name (e.g., mail.example.com)',
      required: true,
    })

    const providerIdStr = options.providerId || await promptText({
      message: 'Email provider ID',
      required: true,
    })
    providerId = parseInt(providerIdStr, 10)
    if (isNaN(providerId)) {
      failure('Invalid provider ID')
      return
    }
  }

  newline()
  info(`Creating email domain ${colors.bold(domain)}`)

  const result = await withSpinner('Creating email domain...', async () => {
    const { data, error } = await createEmailDomain({
      client,
      body: {
        domain,
        provider_id: providerId,
      },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  success(`Email domain ${domain} created`)

  if (result?.dns_records && result.dns_records.length > 0) {
    newline()
    info('DNS records to configure:')
    for (const record of result.dns_records) {
      keyValue(`${record.record_type}`, `${record.name} -> ${record.value}`)
    }
    newline()
    info(`Run "temps email-domains setup-dns --id ${result.domain.id}" to auto-configure DNS`)
    info(`Run "temps email-domains verify --id ${result.domain.id}" after DNS is configured`)
  }
}

async function importDomainAction(options: ImportOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  let domain: string
  let providerId: number
  let providerIdentityId: string | undefined

  const isAutomation = options.yes && options.domain && options.providerId

  if (isAutomation) {
    domain = options.domain!
    providerId = parseInt(options.providerId!, 10)
    if (isNaN(providerId)) {
      failure('Invalid provider ID')
      return
    }
    providerIdentityId = options.providerIdentityId
  } else {
    domain = options.domain || await promptText({
      message: 'Domain name to import (e.g., mail.example.com)',
      required: true,
    })

    const providerIdStr = options.providerId || await promptText({
      message: 'Email provider ID',
      required: true,
    })
    providerId = parseInt(providerIdStr, 10)
    if (isNaN(providerId)) {
      failure('Invalid provider ID')
      return
    }

    providerIdentityId = options.providerIdentityId || await promptText({
      message: 'Provider identity ID (leave blank for SES, required for Scaleway)',
      required: false,
    }) || undefined
  }

  newline()
  info(`Importing email domain ${colors.bold(domain)} from provider ${providerId}`)

  const result = await withSpinner('Importing email domain...', async () => {
    const { data, error } = await importEmailDomain({
      client,
      body: {
        domain,
        provider_id: providerId,
        provider_identity_id: providerIdentityId ?? null,
      },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  success(`Email domain ${domain} imported`)

  if (result?.domain) {
    const d = result.domain
    keyValue('ID', d.id)
    keyValue('Status', statusBadge(d.status === 'verified' ? 'active' : d.status))
    if (d.last_verified_at) {
      keyValue('Last Verified', formatDate(d.last_verified_at))
    }
    if (d.verification_error) {
      keyValue('Verification Error', colors.error(d.verification_error))
    }
  }

  if (result?.dns_records && result.dns_records.length > 0) {
    newline()
    info('DNS records (configure if not already set):')
    for (const record of result.dns_records) {
      keyValue(`${record.record_type}`, `${record.name} -> ${record.value}`)
    }
    newline()
    info(`Run "temps email-domains verify --id ${result.domain.id}" to refresh verification status`)
  }
}

async function showDomainAction(options: ShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid domain ID')
    return
  }

  const result = await withSpinner('Fetching email domain...', async () => {
    const { data, error } = await getEmailDomain({
      client,
      path: { id },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Email domain ${options.id} not found`)
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }

  const domain = result.domain
  newline()
  header(`${icons.globe} ${domain.domain}`)
  keyValue('ID', domain.id)
  keyValue('Status', statusBadge(domain.status === 'verified' ? 'active' : domain.status))
  keyValue('Provider ID', domain.provider_id)
  keyValue('Last Verified', domain.last_verified_at ? formatDate(domain.last_verified_at) : '-')
  if (domain.verification_error) {
    keyValue('Verification Error', colors.error(domain.verification_error))
  }
  keyValue('Created', formatDate(domain.created_at))
  keyValue('Updated', formatDate(domain.updated_at))

  if (result.dns_records && result.dns_records.length > 0) {
    newline()
    header('DNS Records')
    const dnsColumns: TableColumn<DnsRecordResponse>[] = [
      { header: 'Type', key: 'record_type' },
      { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
      { header: 'Value', key: 'value' },
      { header: 'Status', key: 'status', color: (v) => statusBadge(v === 'verified' ? 'active' : v) },
      { header: 'Priority', accessor: (r) => r.priority !== null && r.priority !== undefined ? String(r.priority) : '-' },
    ]
    printTable(result.dns_records, dnsColumns, { style: 'minimal' })
  }
  newline()
}

async function removeDomainAction(options: RemoveOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid domain ID')
    return
  }

  // Get domain details first
  const { data: domainData, error: getError } = await getEmailDomain({
    client,
    path: { id },
  })

  if (getError || !domainData) {
    failure(`Email domain ${options.id} not found`)
    return
  }

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    const confirmed = await promptConfirm({
      message: `Remove email domain "${domainData.domain.domain}"?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Removing email domain...', async () => {
    const { error } = await deleteEmailDomain({
      client,
      path: { id },
      query: options.deleteFromProvider ? { delete_from_provider: true } : undefined,
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('Email domain removed')
}

async function byNameAction(options: ByNameOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const result = await withSpinner(`Looking up domain ${options.domain}...`, async () => {
    const { data, error } = await getEmailDomainByName({
      client,
      path: { domain: options.domain },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Email domain ${options.domain} not found`)
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }

  const domain = result.domain
  newline()
  header(`${icons.globe} ${domain.domain}`)
  keyValue('ID', domain.id)
  keyValue('Status', statusBadge(domain.status === 'verified' ? 'active' : domain.status))
  keyValue('Provider ID', domain.provider_id)
  keyValue('Last Verified', domain.last_verified_at ? formatDate(domain.last_verified_at) : '-')
  if (domain.verification_error) {
    keyValue('Verification Error', colors.error(domain.verification_error))
  }
  keyValue('Created', formatDate(domain.created_at))
  keyValue('Updated', formatDate(domain.updated_at))

  if (result.dns_records && result.dns_records.length > 0) {
    newline()
    header('DNS Records')
    const dnsColumns: TableColumn<DnsRecordResponse>[] = [
      { header: 'Type', key: 'record_type' },
      { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
      { header: 'Value', key: 'value' },
      { header: 'Status', key: 'status', color: (v) => statusBadge(v === 'verified' ? 'active' : v) },
      { header: 'Priority', accessor: (r) => r.priority !== null && r.priority !== undefined ? String(r.priority) : '-' },
    ]
    printTable(result.dns_records, dnsColumns, { style: 'minimal' })
  }
  newline()
}

async function dnsRecordsAction(options: DnsRecordsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid domain ID')
    return
  }

  const records = await withSpinner('Fetching DNS records...', async () => {
    const { data, error } = await getEmailDomainDnsRecords({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(records)
    return
  }

  newline()
  header(`${icons.info} DNS Records (${records.length})`)

  if (records.length === 0) {
    info('No DNS records found for this domain')
    newline()
    return
  }

  const columns: TableColumn<DnsRecordResponse>[] = [
    { header: 'Type', key: 'record_type' },
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Value', key: 'value' },
    { header: 'Status', key: 'status', color: (v) => statusBadge(v === 'verified' ? 'active' : v) },
    { header: 'Priority', accessor: (r) => r.priority !== null && r.priority !== undefined ? String(r.priority) : '-' },
  ]

  printTable(records, columns, { style: 'minimal' })
  newline()
}

async function setupDnsAction(options: SetupDnsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid domain ID')
    return
  }

  let dnsProviderId: number
  if (options.dnsProviderId) {
    dnsProviderId = parseInt(options.dnsProviderId, 10)
    if (isNaN(dnsProviderId)) {
      failure('Invalid DNS provider ID')
      return
    }
  } else {
    const providerIdStr = await promptText({
      message: 'DNS provider ID to use for record creation',
      required: true,
    })
    dnsProviderId = parseInt(providerIdStr, 10)
    if (isNaN(dnsProviderId)) {
      failure('Invalid DNS provider ID')
      return
    }
  }

  const result = await withSpinner('Setting up DNS records...', async () => {
    const { data, error } = await setupEmailDns({
      client,
      path: { id },
      body: {
        dns_provider_id: dnsProviderId,
      },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  if (result?.success) {
    success(result.message || 'DNS records setup completed')
  } else {
    warning(result?.message || 'DNS setup completed with issues')
  }

  if (result?.results && result.results.length > 0) {
    newline()
    for (const r of result.results) {
      const icon = r.success ? colors.success('*') : colors.error('*')
      const mode = r.automatic ? 'auto' : 'manual'
      console.log(`  ${icon} ${r.record_type} ${r.name} (${mode}): ${r.message}`)
    }
  }

  if (result?.records_created !== undefined) {
    newline()
    info(`Records created: ${result.records_created}`)
  }
  newline()
}

async function registerProjectDomainAction(options: RegisterOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const projectId = parsePositiveSafeInteger(options.projectId)
  if (projectId === undefined) {
    failure('Project ID must be a positive integer')
    process.exitCode = 1
    return
  }
  let providerId: number | undefined
  if (options.providerId !== undefined) {
    providerId = parsePositiveSafeInteger(options.providerId)
    if (providerId === undefined) {
      failure('Provider ID must be a positive integer')
      process.exitCode = 1
      return
    }
  }

  const result = await withSpinner('Registering sender domain...', async () => {
    const { data, error } = await createProjectEmailDomain({
      client,
      path: { project_id: projectId },
      body: { domain: options.domain, provider_id: providerId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  success(`Sender domain ${options.domain} registered for project ${projectId}; it sends nothing until verified`)
  if (result?.dns_records && result.dns_records.length > 0) {
    newline()
    info('DNS records to configure:')
    for (const record of result.dns_records) {
      keyValue(`${record.record_type}`, `${record.name} -> ${record.value}`)
    }
    newline()
    info(
      `Run "temps email-domains verify --id ${result.domain.id} --project-id ${projectId}" after DNS is configured`
    )
  }
}

async function verifyDomainAction(options: VerifyOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid domain ID')
    return
  }
  let projectId: number | undefined
  if (options.projectId !== undefined) {
    projectId = parsePositiveSafeInteger(options.projectId)
    if (projectId === undefined) {
      failure('Project ID must be a positive integer')
      process.exitCode = 1
      return
    }
  }

  const result = await withSpinner('Verifying email domain...', async () => {
    const { data, error } =
      projectId === undefined
        ? await verifyEmailDomain({ client, path: { id } })
        : await verifyProjectEmailDomain({ client, path: { project_id: projectId, domain_id: id } })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  if (!result) {
    failure('No response received')
    return
  }

  const domain = result.domain
  if (domain.status === 'verified') {
    success(`Email domain ${domain.domain} verified successfully`)
  } else if (domain.status === 'pending') {
    warning(`Domain ${domain.domain} is still pending verification`)
    info('Please ensure all DNS records are properly configured')
  } else {
    warning(`Domain status: ${domain.status}`)
    if (domain.verification_error) {
      warning(`Error: ${domain.verification_error}`)
    }
  }

  if (result.dns_records && result.dns_records.length > 0) {
    newline()
    header('DNS Record Status')
    for (const record of result.dns_records) {
      const statusIcon = record.status === 'verified' ? colors.success('*') : record.status === 'failed' ? colors.error('*') : colors.warning('*')
      console.log(`  ${statusIcon} ${record.record_type} ${record.name}: ${record.status}`)
    }
  }
  newline()
}
