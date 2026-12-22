// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  listDomains as listDomainsApi,
  getDomainByHost,
  createDomain,
  deleteDomain,
  deleteDomainById,
  provisionDomain,
  renewDomain,
  checkDomainStatus,
  listOrders as listOrdersApi,
  getDomainOrder,
  createOrRecreateOrder,
  finalizeOrder as finalizeOrderApi,
  cancelDomainOrder,
  setupDnsChallenge as setupDnsChallengeApi,
  getHttpChallengeDebug,
  getAddressRecordPlan,
  createAddressRecord,
  listRenewalAttempts as listRenewalAttemptsApi,
  listDnsProviders,
  listManagedDomains,
} from '../../api/sdk.gen.js'
import type {
  AddressRecordPlan,
  DomainResponse,
  AcmeOrderResponse,
  RenewalAttemptResponse,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'
import { promptConfirm } from '../../ui/prompts.js'
import {
  newline, header, icons, json, colors, success, warning, info,
  keyValue, formatDate, box, failure, cancelled,
} from '../../ui/output.js'
import { chooseDns01Route, waitForTxt, type Dns01Route, type ProviderZones } from './dns01.js'
import { fieldFlags } from '../../lib/endpoint.js'
import type { ListDomainsData, ListOrdersData } from '../../api/types.gen.js'

// Looks the domain up by its exact name on the server, so a domain past the
// first page of `domains list` is still found and `domains ssl`/`status`/
// `address-record` never target a near match. Not found is null; any other
// failure is an error, never mistaken for "not found".
async function findDomainIdByName(domainName: string): Promise<number | null> {
  const { data, error, response } = await getDomainByHost({
    client,
    path: { hostname: domainName },
  })
  if (response?.status === 404) return null
  if (error) throw new Error(getErrorMessage(error))
  return data?.id ?? null
}

// The ACME TXT record for a wildcard domain (`*.example.com`) is always
// scoped to the base domain, never the literal `*.` name.
export function wildcardBaseDomain(domain: string): string {
  return domain.startsWith('*.') ? domain.slice(2) : domain
}

/**
 * What to do with a pending provisioning. Without TXT records it is an
 * HTTP-01 challenge: the proxy serves its token, so the only step left is
 * validating the order once the CA can reach the domain.
 */
export function pendingProvisionHint(domain: string, txtRecordCount: number): string {
  if (txtRecordCount > 0) {
    return 'Please ensure DNS records are properly configured'
  }
  return `The HTTP-01 challenge is started. Once port 80 of ${domain} reaches your server, run "temps domains orders finalize --domain-id <id>"`
}

/**
 * The name the server stored for a domain just created: it lowercases the
 * submitted name and drops a trailing dot, and every follow-up (`verify
 * --domain`, the challenge record name, provider lookups) matches the stored
 * name exactly. Falls back to the submitted name when the response has none.
 */
export function storedDomainName(submitted: string, created?: { domain?: string } | null): string {
  return created?.domain || submitted
}

/** Which domain `domains remove` deletes: by ID, or the live domain of a name. */
export type RemoveTarget = { kind: 'id'; id: number } | { kind: 'name'; domain: string }

export function removeTarget(options: { domain?: string; id?: string }): RemoveTarget {
  const domain = options.domain?.trim()
  const id = options.id?.trim()
  if (domain && id) {
    throw new Error('Pass either --domain or --id, not both')
  }
  if (id) {
    if (!/^[1-9][0-9]*$/.test(id) || !Number.isSafeInteger(Number(id))) {
      throw new Error(`--id must be a positive whole number, got "${options.id}"`)
    }
    return { kind: 'id', id: Number(id) }
  }
  if (domain) return { kind: 'name', domain }
  throw new Error('Pass --domain <name> or --id <id>')
}

/** The "Duplicate of" cell of `domains list`: the live domain a duplicate was set aside for. */
export function duplicateOfLabel(domain: DomainResponse): string {
  if (!domain.superseded_at && !domain.duplicate_of) return '-'
  if (domain.duplicate_of) {
    return domain.duplicate_of_id != null
      ? `${domain.duplicate_of} (ID ${domain.duplicate_of_id})`
      : domain.duplicate_of
  }
  return 'deleted domain'
}

/** The columns of `domains list`; the ID is what `domains remove --id` takes. */
export function domainListColumns(): TableColumn<DomainResponse>[] {
  return [
    // No fixed width: a cut ID could not be passed to `domains remove --id`.
    { header: 'ID', key: 'id' },
    { header: 'Domain', key: 'domain', color: (v) => colors.bold(v) },
    { header: 'Status', accessor: (d) => d.status, color: (v) => statusBadge(v) },
    { header: 'Duplicate of', accessor: duplicateOfLabel, color: (v) => (v === '-' ? colors.muted(v) : v) },
    { header: 'Wildcard', accessor: (d) => d.is_wildcard ? 'Yes' : 'No' },
    { header: 'Method', accessor: (d) => d.verification_method },
    {
      header: 'Expires',
      accessor: (d) => d.expiration_time ? formatDate(domainTimestamp(d.expiration_time).toISOString()) : '-',
      color: (v) => colors.muted(v)
    },
  ]
}

/** One row a name matches, as a refused `DELETE /domains/{domain}` lists it. */
type NamedDomainRow = { id: number; domain: string; status: string; live: boolean }

function namedRows(error: unknown): NamedDomainRow[] | null {
  if (typeof error !== 'object' || error === null || !('rows' in error)) return null
  const rows = (error as { rows: unknown }).rows
  if (!Array.isArray(rows)) return null
  return rows.filter(
    (row): row is NamedDomainRow =>
      typeof row === 'object' && row !== null &&
      typeof row.id === 'number' && typeof row.domain === 'string' &&
      typeof row.status === 'string' && typeof row.live === 'boolean'
  )
}

/**
 * Why `domains remove --domain` failed. When duplicates share the name the
 * server deletes nothing and lists every row: show them with their IDs and
 * the `--id` command that removes one.
 */
export function removeByNameErrorMessage(domain: string, error: unknown): string {
  const rows = namedRows(error)
  if (!rows || rows.length === 0) return getErrorMessage(error)
  const lines = rows.map(
    (row) => `  ID ${row.id}  ${row.domain}  ${row.status}  ${row.live ? 'live' : 'duplicate'}`
  )
  return [
    `${domain} matches ${rows.length} domains, so nothing was removed:`,
    ...lines,
    'Remove the one you mean by ID: temps domains remove --id <id>',
  ].join('\n')
}

export function isProvisionedStatus(status: string): boolean {
  return status === 'active' || status === 'provisioned'
}

/** Domain API timestamps are ISO 8601 strings in UTC. */
export function domainTimestamp(timestamp: string): Date {
  return new Date(timestamp)
}

interface AddOptions {
  domain: string
  challenge?: string
  manualDns?: boolean
  yes?: boolean
}

interface VerifyOptions {
  domain: string
}

interface RemoveOptions {
  domain?: string
  id?: string
  force?: boolean
  yes?: boolean
}

interface SslOptions {
  domain: string
  renew?: boolean
}

interface StatusOptions {
  domain: string
}

interface RenewalAttemptsOptions {
  domain: string
  page?: string
  pageSize?: string
  json?: boolean
}

interface OrderShowOptions {
  domainId: string
  json?: boolean
}

interface OrderCreateOptions {
  domainId: string
}

interface OrderFinalizeOptions {
  domainId: string
}

interface OrderCancelOptions {
  domainId: string
  force?: boolean
  yes?: boolean
}

interface DnsChallengeOptions {
  domainId: string
  providerId: string
}

interface HttpDebugOptions {
  domain: string
  json?: boolean
}

export function registerDomainsCommands(program: Command): void {
  const domains = program
    .command('domains')
    .alias('domain')
    .description('Manage custom domains')

  DOMAIN_LIST_QUERY.addTo(
    domains
      .command('list')
      .alias('ls')
      .description('List domains')
      .option('--json', 'Output in JSON format'),
  ).action(listDomains)

  domains
    .command('add')
    .description('Add a custom domain')
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .option('-c, --challenge <type>', 'Challenge type (http-01 or dns-01)', 'http-01')
    .option(
      '--manual-dns',
      'With dns-01, print the TXT record to add by hand even when a DNS provider in Temps manages the zone',
    )
    .option('-y, --yes', 'Skip confirmation prompts')
    .action(addDomain)

  domains
    .command('verify')
    .description('Verify domain and provision SSL certificate')
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .action(verifyDomain)

  domains
    .command('remove')
    .alias('rm')
    .description('Remove a domain')
    .option('-d, --domain <domain>', 'Domain name')
    .option(
      '--id <id>',
      'Domain ID: removes that domain only, including a duplicate of another domain with the same name'
    )
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeDomain)

  domains
    .command('ssl')
    .description('Manage SSL certificate')
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .option('--renew', 'Force certificate renewal')
    .action(manageSsl)

  domains
    .command('status')
    .description('Check domain status')
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .action(domainStatus)

  domains
    .command('renewal-attempts')
    .description('Show the certificate renewal-attempt history for a domain')
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .option('--page <page>', 'Page number (1-indexed)', '1')
    .option('--page-size <pageSize>', 'Items per page (max 100)', '20')
    .option('--json', 'Output in JSON format')
    .action(listRenewalAttempts)

  // --- Nested orders command group ---
  const orders = domains
    .command('orders')
    .alias('order')
    .description('Manage ACME orders for SSL certificate provisioning')

  ORDER_LIST_QUERY.addTo(
    orders
      .command('list')
      .alias('ls')
      .description('List all ACME orders')
      .option('--json', 'Output in JSON format'),
  ).action(listOrders)

  orders
    .command('show')
    .description('Show ACME order for a domain')
    .requiredOption('--domain-id <id>', 'Domain ID')
    .option('--json', 'Output in JSON format')
    .action(showOrder)

  orders
    .command('create')
    .description('Create or recreate an ACME order for a domain')
    .requiredOption('--domain-id <id>', 'Domain ID')
    .action(createOrder)

  orders
    .command('finalize')
    .description('Finalize an ACME order (complete challenge validation)')
    .requiredOption('--domain-id <id>', 'Domain ID')
    .action(finalizeOrder)

  orders
    .command('cancel')
    .description('Cancel an ACME order for a domain')
    .requiredOption('--domain-id <id>', 'Domain ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(cancelOrder)

  // --- Standalone domain subcommands ---
  domains
    .command('dns-challenge')
    .description('Setup DNS challenge records automatically using a DNS provider')
    .requiredOption('--domain-id <id>', 'Domain ID')
    .requiredOption('--provider-id <id>', 'DNS provider ID')
    .action(dnsChallengeSetup)

  domains
    .command('http-debug')
    .description('Debug HTTP-01 challenge for a domain')
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .option('--json', 'Output in JSON format')
    .action(httpChallengeDebug)

  domains
    .command('address-record')
    .description(
      'Show, or create with --create, the A record an HTTP-01 challenge needs, through the DNS provider that manages the zone',
    )
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .option('--create', 'Create the record (never overwrites a record Temps does not own)')
    .option('--proxied', 'Proxy the record through the provider (default: DNS only, which HTTP-01 needs)')
    .option('--json', 'Output in JSON format')
    .action(addressRecord)
}

interface AddressRecordOptions {
  domain: string
  create?: boolean
  proxied?: boolean
  json?: boolean
}

/**
 * What the plan says Temps would do, or why it cannot, as one line. Pure, so
 * the wording of each availability is tested.
 */
export function addressRecordPlanLine(plan: AddressRecordPlan): string {
  if (plan.availability === 'ready') {
    return `${plan.provider?.name ?? 'The DNS provider'} can create ${plan.record_type} ${plan.name} → ${plan.value} in zone ${plan.zone}.`
  }
  return plan.reason ?? `Temps cannot create the record (${plan.availability}).`
}

const DOMAIN_LIST_QUERY = fieldFlags<NonNullable<ListDomainsData['query']>>(
  {
    search: { kind: 'string', help: 'Only domains whose name contains this' },
    sort_by: { kind: 'string', help: 'Sort column (default created_at)', values: ['created_at', 'domain', 'status', 'expiration'] },
    sort_order: { kind: 'string', help: 'Sort direction', values: ['asc', 'desc'] },
  },
  'query',
)

async function listDomains(options: { json?: boolean }): Promise<void> {
  const query = await DOMAIN_LIST_QUERY.read(options)
  await requireAuth()
  await setupClient()

  const domains = await withSpinner('Fetching domains...', async () => {
    const { data, error } = await listDomainsApi({ client, query })
    if (error) throw new Error(getErrorMessage(error))
    return data?.domains ?? []
  })

  if (options.json) {
    json(domains)
    return
  }

  newline()
  header(`${icons.globe} Domains (${domains.length})`)

  printTable(domains, domainListColumns(), { style: 'minimal' })
  newline()
}

async function addDomain(options: AddOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  newline()
  info(`Adding domain ${colors.bold(options.domain)}`)

  const result = await withSpinner('Adding domain...', async () => {
    const { data, error } = await createDomain({
      client,
      body: {
        domain: options.domain,
        challenge_type: options.challenge || 'http-01',
      },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  // Everything after this refers to the row the server stored.
  const domain = storedDomainName(options.domain, result)

  newline()
  success(`Domain ${domain} added`)

  if (options.challenge === 'dns-01' && result) {
    const route: Dns01Route = options.manualDns
      ? { mode: 'manual', reason: 'Asked for manual DNS with --manual-dns.' }
      : await dns01Route(domain)
    if (route.mode === 'provider') {
      await issueWithProvider(domain, result.id, route)
      return
    }
    newline()
    info(route.reason)
  }

  if (result?.dns_challenge_token && result?.dns_challenge_value) {
    const baseDomain = wildcardBaseDomain(domain)
    newline()
    box(
      `Type: TXT\n` +
      `Name: _acme-challenge.${baseDomain}\n` +
      `Value: ${result.dns_challenge_value}`,
      'Add this DNS record to verify ownership'
    )
    newline()
    info(`Run "temps domains verify --domain ${domain}" after adding the record`)
    info('Or add a DNS provider for this zone ("temps dns-providers") and Temps publishes it for you.')
  } else if (options.challenge === 'http-01') {
    newline()
    info('HTTP-01 challenge will be validated automatically when provisioning')
    info(`Run "temps domains verify --domain ${domain}" to provision SSL certificate`)
  }
}

/** Which way `domain`'s DNS-01 challenge is answered, from the providers the server lists. */
async function dns01Route(domain: string): Promise<Dns01Route> {
  const { data: providers, error } = await listDnsProviders({ client })
  if (error || !providers) {
    return {
      mode: 'manual',
      reason: `Could not list DNS providers (${getErrorMessage(error)}), so the TXT record is shown to add by hand.`,
    }
  }
  const candidates: ProviderZones[] = []
  for (const provider of providers.filter((p) => p.is_active)) {
    const { data: zones, error: listingError } = await listManagedDomains({ client, path: { id: provider.id } })
    candidates.push(
      listingError || !zones
        ? { provider, zones: [], listingError: getErrorMessage(listingError) }
        : { provider, zones },
    )
  }
  return chooseDns01Route(domain, candidates)
}

/**
 * The server's DNS-01 flow through the zone's provider: publish the TXT
 * record, wait until public resolvers see it, then finalize the order
 * (which also removes the record).
 */
async function issueWithProvider(
  domain: string,
  domainId: number,
  route: Extract<Dns01Route, { mode: 'provider' }>,
): Promise<void> {
  newline()
  info(`${route.providerName} manages ${route.zone}: Temps publishes the challenge record itself.`)
  const setup = await withSpinner(`Publishing the _acme-challenge record through ${route.providerName}...`, async () => {
    const { data, error } = await setupDnsChallengeApi({
      client,
      path: { domain_id: domainId },
      body: { dns_provider_id: route.providerId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })
  if (!setup?.success) {
    failure(setup?.message ?? 'The DNS provider did not publish the challenge record.')
    info(`Retry with "temps domains dns-challenge --domain-id ${domainId} --provider-id ${route.providerId}"`)
    return
  }
  const name = `_acme-challenge.${wildcardBaseDomain(domain)}`
  const values = setup.results.filter((r) => r.success).map((r) => r.value)
  const visible = await withSpinner(`Waiting for ${name} to be visible to public resolvers...`, () =>
    waitForTxt(name, values),
  )
  if (!visible) {
    failure(`${name} is not visible yet, so the order was not finalized (Let's Encrypt validates once).`)
    info(`Once it resolves, run "temps domains orders finalize --domain-id ${domainId}"`)
    return
  }
  const finalized = await withSpinner('Asking Let\'s Encrypt to validate and issue...', async () => {
    const { data, error } = await finalizeOrderApi({ client, path: { domain_id: domainId } })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })
  newline()
  if (finalized && isProvisionedStatus(finalized.status)) {
    success(`Certificate issued for ${finalized.domain}`)
  } else {
    warning(`Order finalization returned status: ${finalized?.status ?? 'unknown'}`)
    if (finalized?.last_error) warning(`Error: ${finalized.last_error}`)
  }
}

async function verifyDomain(options: VerifyOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const domain = options.domain

  const result = await withSpinner(`Provisioning SSL for ${domain}...`, async () => {
    const { data, error } = await provisionDomain({
      client,
      path: { domain },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  if (!result) {
    failure('No response received')
    return
  }

  // Handle union type based on 'type' discriminator
  if (result.type === 'complete') {
    const domainData = result
    if (isProvisionedStatus(domainData.status)) {
      success(`Domain ${domain} verified and SSL certificate provisioned`)
    } else {
      warning(`Domain status: ${domainData.status}`)
      if (domainData.last_error) {
        warning(`Error: ${domainData.last_error}`)
      }
    }
  } else if (result.type === 'pending') {
    info(`Domain ${domain} is pending verification`)
    info(pendingProvisionHint(domain, result.txt_records.length))
  } else if (result.type === 'error') {
    const errorData = result
    warning(`Domain provisioning error: ${errorData.message}`)
    if (errorData.details) {
      warning(`Details: ${errorData.details}`)
    }
  }
}

async function removeDomain(options: RemoveOptions): Promise<void> {
  await requireAuth()

  const target = removeTarget(options)
  const label = target.kind === 'id' ? `domain ID ${target.id}` : `domain ${target.domain}`
  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    const confirmed = await promptConfirm({
      message: `Remove ${label}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await setupClient()

  await withSpinner(`Removing ${label}...`, async () => {
    const { error } =
      target.kind === 'id'
        ? await deleteDomainById({ client, path: { domain_id: target.id } })
        : await deleteDomain({ client, path: { domain: target.domain } })
    if (error) {
      throw new Error(
        target.kind === 'name' ? removeByNameErrorMessage(target.domain, error) : getErrorMessage(error)
      )
    }
  })

  success(`Removed ${label}`)
}

async function manageSsl(options: SslOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const domainName = options.domain

  if (options.renew) {
    await withSpinner(`Renewing SSL certificate for ${domainName}...`, async () => {
      const { error } = await renewDomain({
        client,
        path: { domain: domainName },
      })
      if (error) throw new Error(getErrorMessage(error))
    })
    success('SSL certificate renewal initiated')
    return
  }

  // Look up domain ID by name
  const domainId = await findDomainIdByName(domainName)
  if (!domainId) {
    failure(`Domain ${domainName} not found`)
    return
  }

  const sslInfo = await withSpinner('Fetching SSL info...', async () => {
    const { data, error } = await checkDomainStatus({
      client,
      path: { domain: domainId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  header(`${icons.lock} SSL Certificate for ${domainName}`)
  keyValue('Status', statusBadge(sslInfo?.status ?? 'unknown'))
  keyValue('Wildcard', sslInfo?.is_wildcard ? 'Yes' : 'No')
  keyValue('Method', sslInfo?.verification_method ?? '-')
  keyValue('Expires', sslInfo?.expiration_time ? formatDate(domainTimestamp(sslInfo.expiration_time).toISOString()) : '-')
  if (sslInfo?.last_renewed) {
    keyValue('Last Renewed', formatDate(domainTimestamp(sslInfo.last_renewed).toISOString()))
  }
  if (sslInfo?.last_error) {
    keyValue('Last Error', colors.error(sslInfo.last_error))
  }
  newline()
}

async function domainStatus(options: StatusOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const domainName = options.domain

  // Look up domain ID by name
  const domainId = await findDomainIdByName(domainName)
  if (!domainId) {
    failure(`Domain ${domainName} not found`)
    return
  }

  const status = await withSpinner(`Checking status for ${domainName}...`, async () => {
    const { data, error } = await checkDomainStatus({
      client,
      path: { domain: domainId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  header(`${icons.globe} Domain Status: ${domainName}`)
  keyValue('Status', statusBadge(status?.status ?? 'unknown'))
  keyValue('Wildcard', status?.is_wildcard ? 'Yes' : 'No')
  keyValue('Verification Method', status?.verification_method ?? '-')

  if (status?.dns_challenge_token) {
    keyValue('DNS Challenge Token', status.dns_challenge_token)
  }
  if (status?.dns_challenge_value) {
    keyValue('DNS Challenge Value', status.dns_challenge_value)
  }

  keyValue('Certificate Expires', status?.expiration_time ? formatDate(domainTimestamp(status.expiration_time).toISOString()) : '-')

  if (status?.last_error) {
    newline()
    warning(`Last Error: ${status.last_error}`)
    if (status.last_error_type) {
      keyValue('Error Type', status.last_error_type)
    }
  }

  newline()
}

async function listRenewalAttempts(options: RenewalAttemptsOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const page = Number.parseInt(options.page ?? '1', 10) || 1
  const pageSize = Number.parseInt(options.pageSize ?? '20', 10) || 20

  const result = await withSpinner(`Fetching renewal attempts for ${options.domain}...`, async () => {
    const { data, error } = await listRenewalAttemptsApi({
      client,
      path: { domain: options.domain },
      query: { page, page_size: pageSize },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.lock} Renewal Attempts for ${options.domain} (${result?.total ?? 0} total, page ${result?.page ?? page}/${Math.max(1, Math.ceil((result?.total ?? 0) / (result?.page_size ?? pageSize)))})`)

  const attempts = result?.attempts ?? []
  if (attempts.length === 0) {
    info('No renewal attempts recorded for this domain')
    newline()
    return
  }

  const columns: TableColumn<RenewalAttemptResponse>[] = [
    {
      header: 'When',
      accessor: (a) => formatDate(new Date(a.created_at).toISOString()),
      color: (v) => colors.muted(v),
    },
    { header: 'Stage', key: 'stage' },
    { header: 'Method', key: 'verification_method' },
    { header: 'Outcome', key: 'outcome', color: (v) => statusBadge(v) },
    {
      header: 'Error',
      accessor: (a) => a.error ?? '-',
      color: (v) => (v === '-' ? colors.muted(v) : colors.error(v)),
    },
  ]

  printTable(attempts, columns)
  newline()
  if ((result?.total ?? 0) > page * pageSize) {
    info(`Run with --page ${page + 1} to see more`)
    newline()
  }
}

// --- ACME Orders ---

const ORDER_LIST_QUERY = fieldFlags<NonNullable<ListOrdersData['query']>>(
  {
    sort_by: { kind: 'string', help: 'Sort column (default created_at)' },
    sort_order: { kind: 'string', help: 'Sort direction', values: ['asc', 'desc'] },
  },
  'query',
)

async function listOrders(options: { json?: boolean }): Promise<void> {
  const query = await ORDER_LIST_QUERY.read(options)
  await requireAuth()
  await setupClient()

  const result = await withSpinner('Fetching ACME orders...', async () => {
    const { data, error } = await listOrdersApi({ client, query })
    if (error) throw new Error(getErrorMessage(error))
    return data?.orders ?? []
  })

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.lock} ACME Orders (${result.length})`)

  if (result.length === 0) {
    info('No ACME orders found')
    info('Run: temps domains orders create --domain-id <id>')
    newline()
    return
  }

  const columns: TableColumn<AcmeOrderResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Domain ID', key: 'domain_id', width: 10 },
    { header: 'Status', key: 'status', color: (v) => statusBadge(v) },
    { header: 'Email', key: 'email' },
    {
      header: 'Created',
      accessor: (o) => formatDate(domainTimestamp(o.created_at).toISOString()),
      color: (v) => colors.muted(v),
    },
    {
      header: 'Expires',
      accessor: (o) => o.expires_at ? formatDate(domainTimestamp(o.expires_at).toISOString()) : '-',
      color: (v) => colors.muted(v),
    },
  ]

  printTable(result, columns, { style: 'minimal' })
  newline()
}

async function showOrder(options: OrderShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const domainId = parseInt(options.domainId, 10)
  if (isNaN(domainId)) {
    failure('Invalid domain ID')
    return
  }

  const lookup = await withSpinner('Fetching ACME order...', async () => {
    const { data, error } = await getDomainOrder({
      client,
      path: { domain_id: domainId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  // `order` is null when the domain has none (e.g. its certificate is active);
  // the API explains why in `reason`.
  const order = lookup?.order
  if (!order) {
    if (options.json) {
      json({ order: null, reason: lookup?.reason ?? null })
      return
    }
    failure(lookup?.reason ?? 'No order found for this domain')
    return
  }

  if (options.json) {
    json(order)
    return
  }

  newline()
  header(`${icons.lock} ACME Order for Domain ${domainId}`)
  keyValue('Order ID', order.id)
  keyValue('Status', statusBadge(order.status))
  keyValue('Email', order.email)
  keyValue('Order URL', order.order_url)
  if (order.finalize_url) {
    keyValue('Finalize URL', order.finalize_url)
  }
  if (order.certificate_url) {
    keyValue('Certificate URL', order.certificate_url)
  }
  keyValue('Created', formatDate(domainTimestamp(order.created_at).toISOString()))
  keyValue('Updated', formatDate(domainTimestamp(order.updated_at).toISOString()))
  if (order.expires_at) {
    keyValue('Expires', formatDate(domainTimestamp(order.expires_at).toISOString()))
  }

  if (order.challenge_validation) {
    newline()
    header('Challenge Validation')
    keyValue('Type', order.challenge_validation.type)
    keyValue('Status', statusBadge(order.challenge_validation.status))
    keyValue('Token', order.challenge_validation.token)
    keyValue('URL', order.challenge_validation.url)
    if (order.challenge_validation.validated) {
      keyValue('Validated', order.challenge_validation.validated)
    }
    if (order.challenge_validation.error) {
      newline()
      warning(`Challenge Error: ${order.challenge_validation.error.detail ?? 'Unknown error'}`)
    }
  }

  if (order.error) {
    newline()
    warning(`Error: ${order.error}`)
    if (order.error_type) {
      keyValue('Error Type', order.error_type)
    }
  }

  newline()
}

async function createOrder(options: OrderCreateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const domainId = parseInt(options.domainId, 10)
  if (isNaN(domainId)) {
    failure('Invalid domain ID')
    return
  }

  const result = await withSpinner(`Creating ACME order for domain ${domainId}...`, async () => {
    const { data, error } = await createOrRecreateOrder({
      client,
      path: { domain_id: domainId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  if (!result) {
    failure('No response received')
    return
  }

  newline()
  success(`ACME order created for ${result.domain}`)
  keyValue('Status', statusBadge(result.status))

  if (result.txt_records && result.txt_records.length > 0) {
    newline()
    header('DNS TXT Records to Add')
    for (const record of result.txt_records) {
      box(
        `Type: TXT\n` +
        `Name: ${record.name}\n` +
        `Value: ${record.value}`,
        'Add this DNS record'
      )
      newline()
    }
    info('After adding DNS records, run:')
    info(`  temps domains orders finalize --domain-id ${domainId}`)
  } else {
    newline()
    info('HTTP-01 challenge will be validated automatically')
    info(`Run: temps domains orders finalize --domain-id ${domainId}`)
  }
}

async function finalizeOrder(options: OrderFinalizeOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const domainId = parseInt(options.domainId, 10)
  if (isNaN(domainId)) {
    failure('Invalid domain ID')
    return
  }

  const result = await withSpinner(`Finalizing ACME order for domain ${domainId}...`, async () => {
    const { data, error } = await finalizeOrderApi({
      client,
      path: { domain_id: domainId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  if (!result) {
    failure('No response received')
    return
  }

  newline()
  if (isProvisionedStatus(result.status)) {
    success(`ACME order finalized for ${result.domain}`)
    keyValue('Status', statusBadge(result.status))
    if (result.expiration_time) {
      keyValue('Certificate Expires', formatDate(domainTimestamp(result.expiration_time).toISOString()))
    }
  } else {
    warning(`Order finalization returned status: ${result.status}`)
    keyValue('Domain', result.domain)
    keyValue('Status', statusBadge(result.status))
    if (result.last_error) {
      warning(`Error: ${result.last_error}`)
    }
  }
  newline()
}

async function cancelOrder(options: OrderCancelOptions): Promise<void> {
  await requireAuth()

  const domainId = parseInt(options.domainId, 10)
  if (isNaN(domainId)) {
    failure('Invalid domain ID')
    return
  }

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    const confirmed = await promptConfirm({
      message: `Cancel ACME order for domain ID ${domainId}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await setupClient()

  const result = await withSpinner(`Cancelling ACME order for domain ${domainId}...`, async () => {
    const { data, error } = await cancelDomainOrder({
      client,
      path: { domain_id: domainId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  newline()
  success(`ACME order cancelled for domain ${domainId}`)
  if (result) {
    keyValue('Domain', result.domain)
    keyValue('Status', statusBadge(result.status))
  }
  newline()
}

// --- DNS Challenge Setup ---

async function dnsChallengeSetup(options: DnsChallengeOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const domainId = parseInt(options.domainId, 10)
  if (isNaN(domainId)) {
    failure('Invalid domain ID')
    return
  }

  const providerId = parseInt(options.providerId, 10)
  if (isNaN(providerId)) {
    failure('Invalid DNS provider ID')
    return
  }

  const result = await withSpinner(`Setting up DNS challenge for domain ${domainId}...`, async () => {
    const { data, error } = await setupDnsChallengeApi({
      client,
      path: { domain_id: domainId },
      body: { dns_provider_id: providerId },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  if (!result) {
    failure('No response received')
    return
  }

  newline()
  if (result.success) {
    success(result.message)
    keyValue('Records Created', `${result.records_created}/${result.total_records}`)
  } else {
    warning(result.message)
    keyValue('Records Created', `${result.records_created}/${result.total_records}`)
  }

  if (result.results && result.results.length > 0) {
    newline()
    header('DNS Record Results')
    for (const record of result.results) {
      const statusIcon = record.success ? colors.success('OK') : colors.error('FAIL')
      console.log(`  ${statusIcon}  ${colors.bold(record.name)}`)
      console.log(`       Value: ${colors.muted(record.value)}`)
      console.log(`       ${record.message}`)
    }
  }

  if (result.success) {
    newline()
    info('DNS records created. You can now finalize the order:')
    info(`  temps domains orders finalize --domain-id ${domainId}`)
  }
  newline()
}

// --- HTTP Challenge Debug ---

async function httpChallengeDebug(options: HttpDebugOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const domainName = options.domain

  const result = await withSpinner(`Fetching HTTP challenge debug info for ${domainName}...`, async () => {
    const { data, error } = await getHttpChallengeDebug({
      client,
      path: { domain: domainName },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })

  if (!result) {
    failure('No response received')
    return
  }

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.globe} HTTP Challenge Debug: ${domainName}`)
  keyValue('Domain', result.domain)
  keyValue('Challenge Exists', result.challenge_exists ? colors.success('Yes') : colors.error('No'))

  if (result.challenge_token) {
    keyValue('Challenge Token', result.challenge_token)
  }
  if (result.challenge_url) {
    keyValue('Challenge URL', result.challenge_url)
  }
  if (result.validation_url) {
    keyValue('Validation URL', result.validation_url)
  }

  newline()
  header('DNS Resolution')
  if (result.dns_a_records.length > 0) {
    keyValue('A Records', result.dns_a_records.join(', '))
  } else {
    keyValue('A Records', colors.muted('none'))
  }
  if (result.dns_aaaa_records.length > 0) {
    keyValue('AAAA Records', result.dns_aaaa_records.join(', '))
  } else {
    keyValue('AAAA Records', colors.muted('none'))
  }
  if (result.dns_error) {
    newline()
    warning(`DNS Error: ${result.dns_error}`)
  }

  if (!result.challenge_exists) {
    newline()
    info('No active HTTP challenge found for this domain.')
    info('Create an order first: temps domains orders create --domain-id <id>')
  }

  newline()
}

// --- HTTP-01 address record ---

async function addressRecord(options: AddressRecordOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const domainId = await withSpinner('Finding domain...', async () => findDomainIdByName(options.domain))
  if (domainId === null) {
    throw new Error(`Domain ${options.domain} not found. List domains with: temps domains list`)
  }

  if (options.create) {
    const created = await withSpinner(`Creating the address record for ${options.domain}...`, async () => {
      const { data, error } = await createAddressRecord({
        client,
        path: { domain_id: domainId },
        body: { proxied: options.proxied ?? false },
      })
      if (error) throw new Error(getErrorMessage(error))
      return data
    })
    if (options.json) {
      json(created)
      return
    }
    success(
      `Created ${created.record_type} ${created.name} → ${created.value}${created.proxied ? ' (proxied)' : ''} with ${created.provider.name} in zone ${created.zone}`,
    )
    info(`Once it resolves, verify: temps domains orders finalize --domain-id ${domainId}`)
    return
  }

  const plan = await withSpinner(`Checking DNS providers for ${options.domain}...`, async () => {
    const { data, error } = await getAddressRecordPlan({ client, path: { domain_id: domainId } })
    if (error) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(plan)
    return
  }

  newline()
  header(`${icons.globe} Address record: ${plan.name}`)
  keyValue('Record', `${plan.record_type} ${plan.name} → ${plan.value ?? colors.muted('unknown address')}`)
  if (plan.provider) keyValue('Provider', `${plan.provider.name} (${plan.provider.provider_type})`)
  if (plan.zone) keyValue('Zone', plan.zone)
  if (plan.record_scope.length > 0) keyValue('Record Scope', plan.record_scope.join(', '))
  newline()
  if (plan.availability === 'ready') {
    info(addressRecordPlanLine(plan))
    if (plan.proxy.note) info(plan.proxy.note)
    info(`Create it: temps domains address-record --domain ${options.domain} --create`)
  } else {
    warning(addressRecordPlanLine(plan))
    info('Or add the record above at your DNS host.')
    if (plan.setup_path) info(`Fix it in the console: ${plan.setup_path}`)
  }
  newline()
}
