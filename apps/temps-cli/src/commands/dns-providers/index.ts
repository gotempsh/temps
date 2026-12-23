// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  listDnsProviders,
  createDnsProvider,
  getDnsProvider,
  updateProvider as updateDnsProvider,
  deleteDnsProvider,
  testProviderConnection,
  listProviderZones,
  listManagedDomains,
  addManagedDomain,
  removeManagedDomain,
  verifyManagedDomain,
  lookupDnsARecords,
} from '../../api/sdk.gen.js'
import type { DnsProviderResponse, DnsProviderType, ManagedDomainResponse } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'
import { promptText, promptPassword, promptSelect, promptConfirm } from '../../ui/prompts.js'
import { newline, header, icons, json, colors, success, info, warning, keyValue, failure, cancelled } from '../../ui/output.js'
import { readSecretFromStdin } from '../delivery-profiles/index.js'
import { fieldFlags } from '../../lib/endpoint.js'
import type { AddManagedDomainApiRequest } from '../../api/types.gen.js'

const PROVIDER_TYPES: { name: string; value: DnsProviderType }[] = [
  { name: 'Cloudflare', value: 'cloudflare' },
  { name: 'Bunny DNS', value: 'bunny' },
  { name: 'Namecheap', value: 'namecheap' },
  { name: 'AWS Route53', value: 'route53' },
  { name: 'DigitalOcean', value: 'digitalocean' },
  { name: 'deSEC', value: 'desec' },
  { name: 'Google Cloud DNS', value: 'gcp' },
  { name: 'Azure DNS', value: 'azure' },
  { name: 'PowerDNS (self-hosted)', value: 'powerdns' },
  { name: 'Manual', value: 'manual' },
  { name: 'Pebble (local ACME test server only)', value: 'pebble' },
]

// --- Option interfaces ---

/**
 * A `--record-scope` value as the API takes it: the domains, split on commas
 * or whitespace, blanks dropped. An empty value is an empty list, which
 * removes the limit (whole zones).
 */
export function parseRecordScope(value: string): string[] {
  return value
    .split(/[\s,]+/)
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0)
}

interface ListOptions {
  json?: boolean
}

interface CreateOptions {
  name?: string
  type?: string
  description?: string
  apiToken?: string
  accountId?: string
  accessKeyId?: string
  secretAccessKey?: string
  region?: string
  apiUser?: string
  apiKey?: string
  username?: string
  clientIp?: string
  projectId?: string
  serviceAccountEmail?: string
  privateKeyId?: string
  privateKey?: string
  tenantId?: string
  clientId?: string
  clientSecret?: string
  subscriptionId?: string
  resourceGroup?: string
  managementUrl?: string
  apiUrl?: string
  serverId?: string
  apiKeyStdin?: boolean
  apiTokenStdin?: boolean
  secretAccessKeyStdin?: boolean
  clientSecretStdin?: boolean
  privateKeyStdin?: boolean
  recordScope?: string
  yes?: boolean
}

interface ShowOptions {
  id: string
  json?: boolean
}

interface UpdateOptions {
  id: string
  name?: string
  description?: string
  apiKey?: string
  apiKeyStdin?: boolean
  active?: string
  recordScope?: string
}

interface RemoveOptions {
  id: string
  force?: boolean
  yes?: boolean
}

interface TestOptions {
  id: string
}

interface ZonesOptions {
  id: string
  json?: boolean
}

interface DomainsListOptions {
  id: string
  json?: boolean
}

interface DomainsAddOptions {
  id: string
  domain: string
  autoManage?: boolean
}

interface DomainsRemoveOptions {
  providerId: string
  domain: string
  force?: boolean
  yes?: boolean
}

interface DomainsVerifyOptions {
  providerId: string
  domain: string
}

interface LookupOptions {
  domain: string
  json?: boolean
}

// --- Secrets from stdin ---

// Each secret flag has a `-stdin` twin so automation can pipe the value in
// instead of passing it on the command line, where it would land in shell
// history and be visible to other users via `ps`. Every provider has exactly
// one secret, and stdin can only be read once, so at most one twin is allowed.
const STDIN_SECRET_FLAGS = [
  { stdinKey: 'apiKeyStdin', valueKey: 'apiKey', flag: '--api-key' },
  { stdinKey: 'apiTokenStdin', valueKey: 'apiToken', flag: '--api-token' },
  { stdinKey: 'secretAccessKeyStdin', valueKey: 'secretAccessKey', flag: '--secret-access-key' },
  { stdinKey: 'clientSecretStdin', valueKey: 'clientSecret', flag: '--client-secret' },
  { stdinKey: 'privateKeyStdin', valueKey: 'privateKey', flag: '--private-key' },
] as const

type StdinSecretOptions = Partial<
  Record<(typeof STDIN_SECRET_FLAGS)[number]['stdinKey'], boolean> &
    Record<(typeof STDIN_SECRET_FLAGS)[number]['valueKey'], string>
>

/**
 * Resolve any `--<secret>-stdin` flag into its value flag by reading stdin.
 * Returns a copy of `options` with the secret filled in (trimmed). Throws when
 * more than one stdin flag is given, when a flag and its stdin twin are both
 * given, or when stdin is empty. `readStdin` is injectable for tests.
 */
export async function resolveStdinSecret<T extends StdinSecretOptions>(
  options: T,
  readStdin: () => Promise<string | undefined> = readSecretFromStdin,
): Promise<T> {
  const requested = STDIN_SECRET_FLAGS.filter((entry) => options[entry.stdinKey])
  const entry = requested[0]
  if (entry === undefined) {
    return options
  }
  if (requested.length > 1) {
    throw new Error(
      `Only one secret can be read from stdin per command, got ${requested
        .map((entry) => `${entry.flag}-stdin`)
        .join(', ')}`,
    )
  }
  if (options[entry.valueKey] !== undefined) {
    throw new Error(`Use either ${entry.flag} or ${entry.flag}-stdin, not both`)
  }
  const secret = await readStdin()
  if (!secret) {
    throw new Error(`${entry.flag}-stdin was given but no value was piped on stdin`)
  }
  return { ...options, [entry.valueKey]: secret }
}

// --- Credential resolution ---

// Maps flags already supplied on the command line to the credentials payload
// the API expects. Returns undefined when required flags are missing, which
// tells the caller to fall back to interactive prompts — unless --yes was
// passed, in which case automation has no prompts to fall back to and this
// throws the same actionable error the interactive path would have avoided.
export function resolveDnsProviderCredentials(
  providerType: DnsProviderType,
  options: CreateOptions,
): Record<string, unknown> | undefined {
  switch (providerType) {
    case 'cloudflare': {
      if (options.apiToken) {
        return {
          type: 'cloudflare',
          api_token: options.apiToken,
          ...(options.accountId && { account_id: options.accountId }),
        }
      }
      if (options.yes) {
        throw new Error('--api-token is required for Cloudflare when using --yes flag')
      }
      return undefined
    }

    case 'bunny': {
      if (options.apiKey) {
        return { type: 'bunny', api_key: options.apiKey }
      }
      if (options.yes) {
        throw new Error(
          '--api-key-stdin (recommended) or --api-key is required for Bunny when using --yes flag',
        )
      }
      return undefined
    }

    case 'route53': {
      if (options.accessKeyId && options.secretAccessKey) {
        return {
          type: 'route53',
          access_key_id: options.accessKeyId,
          secret_access_key: options.secretAccessKey,
          region: options.region || 'us-east-1',
        }
      }
      if (options.yes) {
        throw new Error('--access-key-id and --secret-access-key are required for Route53 when using --yes flag')
      }
      return undefined
    }

    case 'digitalocean': {
      if (options.apiToken) {
        return { type: 'digitalocean', api_token: options.apiToken }
      }
      if (options.yes) {
        throw new Error('--api-token is required for DigitalOcean when using --yes flag')
      }
      return undefined
    }

    case 'desec': {
      if (options.apiToken) {
        return { type: 'desec', api_token: options.apiToken }
      }
      if (options.yes) {
        throw new Error('--api-token is required for deSEC when using --yes flag')
      }
      return undefined
    }

    case 'namecheap': {
      if (options.apiUser && options.apiKey && options.username && options.clientIp) {
        return {
          type: 'namecheap',
          api_user: options.apiUser,
          api_key: options.apiKey,
          username: options.username,
          client_ip: options.clientIp,
        }
      }
      if (options.yes) {
        throw new Error('--api-user, --api-key, --username, and --client-ip are required for Namecheap when using --yes flag')
      }
      return undefined
    }

    case 'gcp': {
      if (options.projectId && options.serviceAccountEmail && options.privateKeyId && options.privateKey) {
        return {
          type: 'gcp',
          project_id: options.projectId,
          service_account_email: options.serviceAccountEmail,
          private_key_id: options.privateKeyId,
          private_key: options.privateKey,
        }
      }
      if (options.yes) {
        throw new Error('--project-id, --service-account-email, --private-key-id, and --private-key are required for GCP when using --yes flag')
      }
      return undefined
    }

    case 'azure': {
      if (options.tenantId && options.clientId && options.clientSecret && options.subscriptionId && options.resourceGroup) {
        return {
          type: 'azure',
          tenant_id: options.tenantId,
          client_id: options.clientId,
          client_secret: options.clientSecret,
          subscription_id: options.subscriptionId,
          resource_group: options.resourceGroup,
        }
      }
      if (options.yes) {
        throw new Error('--tenant-id, --client-id, --client-secret, --subscription-id, and --resource-group are required for Azure when using --yes flag')
      }
      return undefined
    }

    case 'powerdns': {
      if (options.apiUrl && options.apiKey) {
        return {
          type: 'powerdns',
          api_url: options.apiUrl,
          api_key: options.apiKey,
          ...(options.serverId && { server_id: options.serverId }),
        }
      }
      if (options.yes) {
        throw new Error(
          '--api-url and --api-key-stdin (recommended) or --api-key are required for PowerDNS when using --yes flag',
        )
      }
      return undefined
    }

    case 'manual':
      return { type: 'manual' }

    case 'pebble': {
      if (options.managementUrl) {
        return { type: 'pebble', management_url: options.managementUrl }
      }
      if (options.yes) {
        throw new Error('--management-url is required for Pebble when using --yes flag')
      }
      return undefined
    }

    default:
      throw new Error(`Unsupported provider type: ${providerType}`)
  }
}

// --- Command registration ---

export function registerDnsProvidersCommands(program: Command): void {
  const dnsProviders = program
    .command('dns-provider')
    .alias('dnsp')
    .description('Manage DNS providers and managed domains')

  dnsProviders
    .command('list')
    .alias('ls')
    .description('List all DNS providers')
    .option('--json', 'Output in JSON format')
    .action(listAction)

  dnsProviders
    .command('create')
    .alias('add')
    .description('Create a new DNS provider')
    .option('-n, --name <name>', 'Provider name')
    .option('-t, --type <type>', 'Provider type (cloudflare, bunny, route53, digitalocean, desec, namecheap, gcp, azure, powerdns, manual, pebble)')
    .option('-d, --description <description>', 'Provider description')
    .option(
      '--api-token <token>',
      'API token (Cloudflare, DigitalOcean, deSEC; prefer --api-token-stdin to keep it out of shell history)',
    )
    .option('--api-token-stdin', 'Read the API token from stdin')
    .option('--account-id <id>', 'Cloudflare account ID (optional)')
    .option('--access-key-id <key>', 'AWS access key ID')
    .option(
      '--secret-access-key <secret>',
      'AWS secret access key (prefer --secret-access-key-stdin to keep it out of shell history)',
    )
    .option('--secret-access-key-stdin', 'Read the AWS secret access key from stdin')
    .option('--region <region>', 'AWS region')
    .option('--api-user <user>', 'Namecheap API user')
    .option(
      '--api-key <key>',
      'API key (Bunny, Namecheap, PowerDNS; prefer --api-key-stdin to keep it out of shell history)',
    )
    .option('--api-key-stdin', 'Read the Bunny, Namecheap or PowerDNS API key from stdin')
    .option('--api-url <url>', 'PowerDNS webserver URL, e.g. http://10.0.0.5:8081')
    .option('--server-id <id>', 'PowerDNS server ID (default: localhost)')
    .option('--username <username>', 'Namecheap username')
    .option('--client-ip <ip>', 'Namecheap whitelisted client IP')
    .option('--project-id <id>', 'GCP project ID')
    .option('--service-account-email <email>', 'GCP service account email')
    .option('--private-key-id <id>', 'GCP private key ID')
    .option(
      '--private-key <key>',
      'GCP private key (prefer --private-key-stdin to keep it out of shell history)',
    )
    .option('--private-key-stdin', 'Read the GCP private key from stdin')
    .option('--tenant-id <id>', 'Azure tenant ID')
    .option('--client-id <id>', 'Azure client ID')
    .option(
      '--client-secret <secret>',
      'Azure client secret (prefer --client-secret-stdin to keep it out of shell history)',
    )
    .option('--client-secret-stdin', 'Read the Azure client secret from stdin')
    .option('--subscription-id <id>', 'Azure subscription ID')
    .option('--resource-group <name>', 'Azure resource group')
    .option('--management-url <url>', 'pebble-challtestsrv management API URL (local ACME test server only)')
    .option(
      '--record-scope <domains>',
      'Only manage records under these domains, comma-separated (e.g. apps.example.com). Default: whole zones',
    )
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(createAction)

  dnsProviders
    .command('show')
    .description('Show DNS provider details')
    .requiredOption('--id <id>', 'Provider ID')
    .option('--json', 'Output in JSON format')
    .action(showAction)

  dnsProviders
    .command('update')
    .description('Update a DNS provider')
    .requiredOption('--id <id>', 'Provider ID')
    .option('-n, --name <name>', 'New provider name')
    .option('-d, --description <description>', 'New description')
    .option(
      '--api-key <key>',
      'New API key/token (prefer --api-key-stdin to keep it out of shell history)',
    )
    .option('--api-key-stdin', 'Read the new API key/token from stdin')
    .option('--active <boolean>', 'Set active status (true/false)')
    .option(
      '--record-scope <domains>',
      'Only manage records under these domains, comma-separated (e.g. apps.example.com); "" removes the limit',
    )
    .action(updateAction)

  dnsProviders
    .command('remove')
    .alias('rm')
    .description('Delete a DNS provider')
    .requiredOption('--id <id>', 'Provider ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeAction)

  dnsProviders
    .command('test')
    .description('Test DNS provider connection')
    .requiredOption('--id <id>', 'Provider ID')
    .action(testAction)

  dnsProviders
    .command('zones')
    .description('List DNS zones for a provider')
    .requiredOption('--id <id>', 'Provider ID')
    .option('--json', 'Output in JSON format')
    .action(zonesAction)

  // Domains subcommand group
  const domains = dnsProviders
    .command('domains')
    .description('Manage domains associated with a DNS provider')

  domains
    .command('list')
    .alias('ls')
    .description('List managed domains for a provider')
    .requiredOption('--id <id>', 'Provider ID')
    .option('--json', 'Output in JSON format')
    .action(domainsListAction)

  MANAGED_DOMAIN_EXTRA.addTo(
    domains
      .command('add')
      .description('Add a managed domain to a provider')
      .requiredOption('--id <id>', 'Provider ID')
      .requiredOption('-d, --domain <domain>', 'Domain name')
      .option('--auto-manage', 'Enable auto-management for DNS records'),
  ).action(domainsAddAction)

  domains
    .command('remove')
    .alias('rm')
    .description('Remove a managed domain from a provider')
    .requiredOption('--provider-id <id>', 'Provider ID')
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(domainsRemoveAction)

  domains
    .command('verify')
    .description('Verify a managed domain')
    .requiredOption('--provider-id <id>', 'Provider ID')
    .requiredOption('-d, --domain <domain>', 'Domain name')
    .action(domainsVerifyAction)

  dnsProviders
    .command('lookup')
    .description('Lookup DNS A records for a domain')
    .requiredOption('-d, --domain <domain>', 'Domain name to lookup')
    .option('--json', 'Output in JSON format')
    .action(lookupAction)
}

// --- Action implementations ---

async function listAction(options: ListOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const providers = await withSpinner('Fetching DNS providers...', async () => {
    const { data, error } = await listDnsProviders({ client })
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
  header(`${icons.info} DNS Providers (${providers.length})`)

  if (providers.length === 0) {
    info('No DNS providers configured')
    info('Run: temps dns-providers create')
    newline()
    return
  }

  const columns: TableColumn<DnsProviderResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Type', key: 'provider_type' },
    { header: 'Status', accessor: (p) => p.is_active ? 'enabled' : 'disabled', color: (v) => statusBadge(v === 'enabled' ? 'active' : 'inactive') },
    { header: 'Created', accessor: (p) => new Date(p.created_at).toLocaleDateString() },
  ]

  printTable(providers, columns, { style: 'minimal' })
  newline()
}

async function createAction(rawOptions: CreateOptions): Promise<void> {
  // Read any piped secret before auth so a bad invocation fails immediately.
  const options = await resolveStdinSecret(rawOptions)

  await requireAuth()
  await setupClient()

  // Get provider type from flag or prompt
  let providerType: DnsProviderType
  if (options.type) {
    providerType = options.type as DnsProviderType
  } else if (options.yes) {
    throw new Error('--type is required when using --yes flag')
  } else {
    providerType = await promptSelect({
      message: 'DNS provider type',
      choices: PROVIDER_TYPES,
    }) as DnsProviderType
  }

  // Get name from flag or prompt
  let name: string
  if (options.name) {
    name = options.name
  } else if (options.yes) {
    name = `${providerType}-dns`
  } else {
    name = await promptText({
      message: 'Provider name',
      default: `${providerType}-dns`,
      required: true,
    })
  }

  // Get description from flag or prompt
  let description: string | undefined
  if (options.description !== undefined) {
    description = options.description
  } else if (!options.yes) {
    description = await promptText({
      message: 'Description (optional)',
      default: '',
    })
  }

  if (providerType === 'manual' && !options.yes) {
    info('\nManual mode: You will need to create DNS records manually.')
  }
  if (providerType === 'pebble' && !options.yes) {
    info(
      '\nPebble is a local ACME test server (pebble-challtestsrv) — never point this at a real DNS provider.',
    )
  }

  let credentials: Record<string, unknown> | undefined = resolveDnsProviderCredentials(providerType, options)

  if (!credentials) {
    switch (providerType) {
      case 'cloudflare': {
        info('\nCloudflare DNS requires an API token with DNS:Edit permissions.')
        info('Create one at: https://dash.cloudflare.com/profile/api-tokens')
        newline()

        const cfApiToken = await promptPassword({
          message: 'API Token',
        })

        const cfAccountId = await promptText({
          message: 'Account ID (optional, for zone scoping)',
          default: '',
        })

        credentials = {
          type: 'cloudflare',
          api_token: cfApiToken,
          ...(cfAccountId && { account_id: cfAccountId }),
        }
        break
      }

      case 'bunny': {
        info('\nBunny DNS requires your account API key.')
        info('Find it at: https://panel.bunny.net/account')
        newline()

        const bunnyApiKey = await promptPassword({
          message: 'API Key',
        })

        credentials = {
          type: 'bunny',
          api_key: bunnyApiKey,
        }
        break
      }

      case 'route53': {
        info('\nAWS Route53 requires IAM credentials with Route53 permissions.')
        newline()

        const awsAccessKey = await promptPassword({
          message: 'AWS Access Key ID',
        })

        const awsSecretKey = await promptPassword({
          message: 'AWS Secret Access Key',
        })

        const awsRegion = await promptText({
          message: 'AWS Region',
          default: 'us-east-1',
        })

        credentials = {
          type: 'route53',
          access_key_id: awsAccessKey,
          secret_access_key: awsSecretKey,
          region: awsRegion,
        }
        break
      }

      case 'digitalocean': {
        info('\nDigitalOcean requires a Personal Access Token.')
        info('Create one at: https://cloud.digitalocean.com/account/api/tokens')
        newline()

        const doApiToken = await promptPassword({
          message: 'API Token',
        })

        credentials = {
          type: 'digitalocean',
          api_token: doApiToken,
        }
        break
      }

      case 'desec': {
        info('\ndeSEC requires an API token with access to the domains and DNS RRsets Temps should manage.')
        info('Review token scopes at: https://desec.readthedocs.io/en/latest/auth/tokens.html')
        newline()

        const deSecApiToken = await promptPassword({
          message: 'API Token',
        })

        credentials = {
          type: 'desec',
          api_token: deSecApiToken,
        }
        break
      }

      case 'namecheap': {
        info('\nNamecheap requires API credentials.')
        info('Enable API access at: https://ap.www.namecheap.com/settings/tools/apiaccess/')
        newline()

        const ncApiUser = await promptText({
          message: 'API User',
          required: true,
        })

        const ncApiKey = await promptPassword({
          message: 'API Key',
        })

        const ncUsername = await promptText({
          message: 'Username',
          required: true,
        })

        const ncClientIp = await promptText({
          message: 'Client IP (whitelisted IP)',
          required: true,
        })

        credentials = {
          type: 'namecheap',
          api_user: ncApiUser,
          api_key: ncApiKey,
          username: ncUsername,
          client_ip: ncClientIp,
        }
        break
      }

      case 'gcp': {
        info('\nGoogle Cloud DNS requires a service account JSON key.')
        info('Create one at: https://console.cloud.google.com/iam-admin/serviceaccounts')
        newline()

        const gcpProject = await promptText({
          message: 'Project ID',
          required: true,
        })

        const gcpServiceAccountEmail = await promptText({
          message: 'Service Account Email',
          required: true,
        })

        const gcpPrivateKeyId = await promptText({
          message: 'Private Key ID',
          required: true,
        })

        const gcpPrivateKey = await promptPassword({
          message: 'Private Key (paste full key including BEGIN/END)',
        })

        credentials = {
          type: 'gcp',
          project_id: gcpProject,
          service_account_email: gcpServiceAccountEmail,
          private_key_id: gcpPrivateKeyId,
          private_key: gcpPrivateKey,
        }
        break
      }

      case 'azure': {
        info('\nAzure DNS requires a service principal.')
        info('Create one with: az ad sp create-for-rbac --name "dns-provider"')
        newline()

        const azTenantId = await promptText({
          message: 'Tenant ID',
          required: true,
        })

        const azClientId = await promptText({
          message: 'Client ID',
          required: true,
        })

        const azClientSecret = await promptPassword({
          message: 'Client Secret',
        })

        const azSubscriptionId = await promptText({
          message: 'Subscription ID',
          required: true,
        })

        const azResourceGroup = await promptText({
          message: 'Resource Group',
          required: true,
        })

        credentials = {
          type: 'azure',
          tenant_id: azTenantId,
          client_id: azClientId,
          client_secret: azClientSecret,
          subscription_id: azSubscriptionId,
          resource_group: azResourceGroup,
        }
        break
      }

      case 'powerdns': {
        info('\nPowerDNS needs its HTTP API enabled (api=yes, webserver=yes) and the api-key setting.')
        info('A private or loopback API address must be listed under Settings > Security > Trusted private networks.')
        newline()

        const pdnsApiUrl =
          options.apiUrl ??
          (await promptText({
            message: 'API URL',
            required: true,
            default: 'http://127.0.0.1:8081',
          }))

        const pdnsApiKey = options.apiKey ?? (await promptPassword({ message: 'API Key' }))

        const pdnsServerId =
          options.serverId ??
          (await promptText({
            message: 'Server ID',
            default: 'localhost',
          }))

        credentials = {
          type: 'powerdns',
          api_url: pdnsApiUrl,
          api_key: pdnsApiKey,
          ...(pdnsServerId && { server_id: pdnsServerId }),
        }
        break
      }

      case 'pebble': {
        const pebbleManagementUrl = await promptText({
          message: 'pebble-challtestsrv management API URL',
          required: true,
          default: 'http://localhost:8055',
        })

        credentials = {
          type: 'pebble',
          management_url: pebbleManagementUrl,
        }
        break
      }

      default:
        throw new Error(`Unsupported provider type: ${providerType}`)
    }
  }

  await withSpinner(`Creating ${providerType} DNS provider...`, async () => {
    const { error } = await createDnsProvider({
      client,
      body: {
        name,
        provider_type: providerType,
        credentials: credentials as never,
        ...(description && { description }),
        ...(options.recordScope !== undefined && {
          record_scope: parseRecordScope(options.recordScope),
        }),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`${providerType} DNS provider "${name}" created successfully`)
  info('Run: temps dns-providers test --id <id> to verify the connection')
}

async function showAction(options: ShowOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  const provider = await withSpinner('Fetching provider...', async () => {
    const { data, error } = await getDnsProvider({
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
  keyValue('Status', provider.is_active ? colors.success('enabled') : colors.muted('disabled'))
  keyValue(
    'Record Scope',
    provider.record_scope.length > 0 ? provider.record_scope.join(', ') : colors.muted('whole zones'),
  )
  if (provider.description) {
    keyValue('Description', provider.description)
  }
  if (provider.last_error) {
    keyValue('Last Error', colors.error(provider.last_error))
  }
  if (provider.last_used_at) {
    keyValue('Last Used', new Date(provider.last_used_at).toLocaleString())
  }
  keyValue('Created', new Date(provider.created_at).toLocaleString())
  keyValue('Updated', new Date(provider.updated_at).toLocaleString())
  newline()
}

/**
 * The complete credentials to send when `update --api-key` rotates a
 * provider's key. The update endpoint replaces the stored credentials as a
 * whole and needs the `type` tag, so the body is rebuilt from the provider's
 * masked credentials with the new key in place. Only providers whose other
 * fields come back unmasked can be rebuilt this way; for the rest a key-only
 * body would silently drop stored values, so this refuses with what to do.
 */
export function rotatedCredentials(
  providerType: string,
  maskedCredentials: unknown,
  newKey: string,
): Record<string, unknown> {
  const stored =
    maskedCredentials && typeof maskedCredentials === 'object'
      ? (maskedCredentials as Record<string, unknown>)
      : {}
  const present = (value: unknown) => value !== undefined && value !== null && value !== ''

  switch (providerType) {
    case 'bunny':
      return { type: 'bunny', api_key: newKey }
    case 'digitalocean':
      return { type: 'digitalocean', api_token: newKey }
    case 'desec':
      return { type: 'desec', api_token: newKey }
    case 'cloudflare':
      if (present(stored.account_id)) {
        throw new Error(
          'This Cloudflare provider has an account ID, which the API only returns masked, so --api-key would erase it. ' +
            'Update the token from the provider page in the console instead.',
        )
      }
      return { type: 'cloudflare', api_token: newKey }
    case 'powerdns': {
      if (typeof stored.api_url !== 'string' || !present(stored.api_url)) {
        throw new Error('The stored PowerDNS credentials have no API URL; update them from the console instead.')
      }
      return {
        type: 'powerdns',
        api_url: stored.api_url,
        api_key: newKey,
        ...(typeof stored.server_id === 'string' && present(stored.server_id) && { server_id: stored.server_id }),
      }
    }
    case 'namecheap': {
      if (typeof stored.api_user !== 'string' || !present(stored.api_user)) {
        throw new Error('The stored Namecheap credentials have no API user; update them from the console instead.')
      }
      return {
        type: 'namecheap',
        api_user: stored.api_user,
        api_key: newKey,
        ...(typeof stored.client_ip === 'string' && present(stored.client_ip) && { client_ip: stored.client_ip }),
        sandbox: stored.sandbox === true,
      }
    }
    case 'route53':
    case 'gcp':
    case 'azure':
      throw new Error(
        `${providerType} credentials have more than one secret, so a single --api-key cannot replace them. ` +
          'Update them from the provider page in the console instead.',
      )
    default:
      throw new Error(`--api-key does not apply to ${providerType} providers, which have no API key.`)
  }
}

async function updateAction(rawOptions: UpdateOptions): Promise<void> {
  const options = await resolveStdinSecret(rawOptions)

  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  const body: Record<string, unknown> = {}

  if (options.name) {
    body.name = options.name
  }

  if (options.description !== undefined) {
    body.description = options.description
  }

  if (options.apiKey) {
    const { data: existing, error: getError } = await getDnsProvider({ client, path: { id } })
    if (getError || !existing) {
      throw new Error(
        `Failed to load DNS provider ${id} to rotate its key: ${getErrorMessage(getError) ?? 'not found'}`,
      )
    }
    body.credentials = rotatedCredentials(existing.provider_type, existing.credentials, options.apiKey)
  }

  if (options.active !== undefined) {
    body.is_active = options.active === 'true'
  }

  if (options.recordScope !== undefined) {
    body.record_scope = parseRecordScope(options.recordScope)
  }

  if (Object.keys(body).length === 0) {
    failure('No fields to update. Provide at least one of --name, --description, --api-key, --active, or --record-scope')
    return
  }

  const provider = await withSpinner('Updating DNS provider...', async () => {
    const { data, error } = await updateDnsProvider({
      client,
      path: { id },
      body,
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success(`DNS provider #${id} updated`)

  if (options.name) {
    info(`Name: ${options.name}`)
  }
  if (options.description !== undefined) {
    info(`Description: ${options.description || '(cleared)'}`)
  }
  if (options.apiKey) {
    info('Credentials: updated')
  }
  if (options.active !== undefined) {
    info(`Active: ${options.active}`)
  }
}

async function removeAction(options: RemoveOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  // Get provider details first
  const { data: provider, error: getError } = await getDnsProvider({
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
      message: `Remove DNS provider "${provider.name}" (${provider.provider_type})?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Removing DNS provider...', async () => {
    const { error } = await deleteDnsProvider({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('DNS provider removed')
}

async function testAction(options: TestOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  const result = await withSpinner('Testing provider connection...', async () => {
    const { data, error } = await testProviderConnection({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (result?.success) {
    success('Connection test successful!')
    info(result.message || 'The provider can connect to the DNS service')
  } else {
    warning('Connection test failed')
    if (result?.message) {
      info(`Message: ${result.message}`)
    }
  }
}

async function zonesAction(options: ZonesOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  const zones = await withSpinner('Fetching zones...', async () => {
    const { data, error } = await listProviderZones({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data?.zones ?? []
  })

  if (options.json) {
    json(zones)
    return
  }

  newline()
  header(`${icons.info} Available Zones (${zones.length})`)

  if (zones.length === 0) {
    info('No zones found in this provider')
    newline()
    return
  }

  for (const zone of zones) {
    console.log(`  ${colors.bold(zone.name)} ${colors.muted(`(${zone.id})`)}`)
    if (zone.status) {
      console.log(`    Status: ${statusBadge(zone.status === 'active' ? 'active' : 'inactive')}`)
    }
    if (zone.nameservers && zone.nameservers.length > 0) {
      console.log(`    Nameservers: ${colors.muted(zone.nameservers.join(', '))}`)
    }
  }
  newline()
}

async function domainsListAction(options: DomainsListOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  const domainsData = await withSpinner('Fetching managed domains...', async () => {
    const { data, error } = await listManagedDomains({
      client,
      path: { id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(domainsData)
    return
  }

  newline()
  header(`${icons.info} Managed Domains (${domainsData.length})`)

  if (domainsData.length === 0) {
    info('No managed domains for this provider')
    info(`Run: temps dns-providers domains add --id ${id} --domain example.com`)
    newline()
    return
  }

  const columns: TableColumn<ManagedDomainResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Domain', key: 'domain', color: (v) => colors.bold(v) },
    { header: 'Verified', accessor: (d) => d.verified ? 'yes' : 'no', color: (v) => statusBadge(v === 'yes' ? 'active' : 'inactive') },
    { header: 'Auto-Manage', accessor: (d) => d.auto_manage ? 'yes' : 'no' },
    { header: 'Zone', accessor: (d) => d.zone_id || '-', color: (v) => colors.muted(v) },
    { header: 'Verified At', accessor: (d) => d.verified_at ? new Date(d.verified_at).toLocaleDateString() : '-' },
  ]

  printTable(domainsData, columns, { style: 'minimal' })
  newline()
}

const MANAGED_DOMAIN_EXTRA = fieldFlags<AddManagedDomainApiRequest>({
  generated_hostname_mode: { kind: 'string', help: 'Layout of generated hostnames', values: ['standard', 'flat'] },
  proxied_by_default: { kind: 'bool', help: 'Create records proxied through the provider (Cloudflare) by default' },
  sync_generated_records: { kind: 'bool', help: "Keep generated hostnames' DNS records in this zone in sync" },
})

async function domainsAddAction(options: DomainsAddOptions): Promise<void> {
  const extra = await MANAGED_DOMAIN_EXTRA.read(options)
  await requireAuth()
  await setupClient()

  const id = parseInt(options.id, 10)
  if (isNaN(id)) {
    failure('Invalid provider ID')
    return
  }

  const result = await withSpinner(`Adding domain ${options.domain}...`, async () => {
    const { data, error } = await addManagedDomain({
      client,
      path: { id },
      body: {
        domain: options.domain,
        ...(options.autoManage !== undefined && { auto_manage: options.autoManage }),
        ...extra,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  success(`Domain "${options.domain}" added to provider #${id}`)

  if (result && !result.verified) {
    info(`Run: temps dns-providers domains verify --provider-id ${id} --domain ${options.domain}`)
  }
}

async function domainsRemoveAction(options: DomainsRemoveOptions): Promise<void> {
  await requireAuth()

  const providerId = parseInt(options.providerId, 10)
  if (isNaN(providerId)) {
    failure('Invalid provider ID')
    return
  }

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    const confirmed = await promptConfirm({
      message: `Remove managed domain "${options.domain}" from provider #${options.providerId}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await setupClient()

  await withSpinner(`Removing domain ${options.domain}...`, async () => {
    const { error } = await removeManagedDomain({
      client,
      path: { provider_id: providerId, domain: options.domain },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`Domain "${options.domain}" removed from provider #${providerId}`)
}

async function domainsVerifyAction(options: DomainsVerifyOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const providerId = parseInt(options.providerId, 10)
  if (isNaN(providerId)) {
    failure('Invalid provider ID')
    return
  }

  const result = await withSpinner(`Verifying domain ${options.domain}...`, async () => {
    const { data, error } = await verifyManagedDomain({
      client,
      path: { provider_id: providerId, domain: options.domain },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (result?.verified) {
    success(`Domain "${options.domain}" verified successfully`)
    if (result.verified_at) {
      info(`Verified at: ${new Date(result.verified_at).toLocaleString()}`)
    }
    if (result.zone_access_ok == null) {
      // The provider showed that the zone exists, not that the token may
      // change it (deSEC limits writes per record set).
      warning(
        'Write access is not confirmed until the first DNS change: the token\'s policy must allow writing the records Temps manages in this zone.'
      )
    }
  } else {
    warning(`Domain "${options.domain}" could not be verified`)
    if (result?.verification_error) {
      info(`Error: ${result.verification_error}`)
    }
  }
}

async function lookupAction(options: LookupOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const result = await withSpinner(`Looking up DNS A records for ${options.domain}...`, async () => {
    const { data, error } = await lookupDnsARecords({
      client,
      query: { domain: options.domain },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.info} DNS A Records for ${options.domain}`)

  if (!result || result.records.length === 0) {
    info('No A records found')
    newline()
    return
  }

  keyValue('Domain', result.domain)
  keyValue('Records Found', result.count)
  keyValue('DNS Servers', result.dns_servers.join(', '))

  newline()
  header('A Records')
  for (const record of result.records) {
    console.log(`  ${colors.bold(record)}`)
  }
  newline()
}
