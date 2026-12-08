// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps revenue connect`: the two-step setup. Providers issue a signing
 * secret only for a webhook endpoint whose URL they already have, so this
 * creates the integration first, prints its URL and every event to subscribe
 * to, and then takes the secret — now, or later with `update-secret`.
 */

import type { Command } from 'commander'
import {
  getPublicIngressStatus,
  revenueCreateIntegration,
  revenueListProviders,
  revenueUpdateSecret,
} from '../../api/sdk.gen.js'
import type { IntegrationResponse, ProviderDescriptor } from '../../api/types.gen.js'
import { client } from '../../lib/api-client.js'
import { call, connect, resolveProjectFlag } from '../../lib/command-kit.js'
import { promptPassword } from '../../ui/prompts.js'
import { colors, header, icons, info, json as printJson, keyValue, list, newline, success, warning } from '../../ui/output.js'
import { ValidationError } from '../../utils/errors.js'

interface ConnectOptions {
  project?: string
  provider?: string
  json?: boolean
}

/** The provider to connect: the one named, or the only one there is. */
export function selectProvider(providers: ProviderDescriptor[], name: string | undefined): ProviderDescriptor {
  const names = providers.map((p) => p.name).join(', ')
  if (name) {
    const found = providers.find((p) => p.name === name)
    if (!found) throw new ValidationError(`Unknown provider "${name}". Available: ${names}`)
    return found
  }
  if (providers.length !== 1) throw new ValidationError(`Pass --provider <name>. Available: ${names}`)
  return providers[0]!
}

/** The URL the provider calls: the public ingress URL, never the API URL the CLI uses. */
export function webhookUrl(ingressUrl: string, webhookPath: string): string {
  return `${ingressUrl.replace(/\/+$/, '')}/api${webhookPath}`
}

function finishCommand(projectId: number, integrationId: number): string {
  return `temps revenue update-secret ${integrationId} --project ${projectId} --signing-secret-stdin`
}

function printSetup(provider: ProviderDescriptor, integration: IntegrationResponse, url: string): void {
  newline()
  header(`${icons.info} Connect ${provider.display_name}`)
  keyValue('Integration', `#${integration.id}`)
  keyValue('Webhook URL', url)
  newline()
  info(`Add a webhook endpoint with this URL in your ${provider.display_name} dashboard, subscribed to:`)
  list(provider.recommended_events)
  if (provider.name === 'stripe') {
    newline()
    info('In Stripe, choose the Snapshot payload format.')
  }
  newline()
}

type AskSecret = (message: string) => Promise<string>

async function connectProvider(options: ConnectOptions, askSecret: AskSecret): Promise<void> {
  await connect()
  const project = await resolveProjectFlag(options.project)
  const providers = await call('Could not list payment providers', () => revenueListProviders({ client }))
  const provider = selectProvider(providers, options.provider)
  // Read first: without the URL there is nothing to set up yet.
  const ingress = await call('Could not read the public URL', () => getPublicIngressStatus({ client }))
  const integration = await call(`Could not connect ${provider.display_name}`, () =>
    revenueCreateIntegration({ client, path: { project_id: project.id }, body: { provider: provider.name } }),
  )
  const url = webhookUrl(ingress.effective_url, integration.webhook_path)

  if (options.json) {
    printJson({
      ...integration,
      webhook_url: url,
      recommended_events: provider.recommended_events,
      public_url: { configured: ingress.configured, reason: ingress.reason, setup_path: ingress.setup_path },
    })
    return
  }
  printSetup(provider, integration, url)
  if (!ingress.configured) {
    warning(ingress.reason ?? `${provider.display_name} cannot reach this URL.`)
    if (ingress.setup_path) info(`Set a public URL in the console: ${ingress.setup_path}`)
    newline()
  }

  const later = `Finish later with: ${colors.bold(finishCommand(project.id, integration.id))}`
  if (!process.stdin.isTTY) {
    info(`Events are refused until the signing secret is saved. ${later}`)
    return
  }
  const secret = (await askSecret('Signing secret (leave empty to finish later)')).trim()
  if (secret === '') {
    info(`Events are refused until the signing secret is saved. ${later}`)
    return
  }
  await call('Could not save the signing secret', () =>
    revenueUpdateSecret({
      client,
      path: { project_id: project.id, integration_id: integration.id },
      body: { signing_secret: secret },
    }),
  )
  success(`${provider.display_name} connected; it turns active with its first event.`)
}

export function registerRevenueConnect(
  revenue: Command,
  askSecret: AskSecret = (message) => promptPassword({ message }),
): void {
  revenue
    .command('connect')
    .description('Connect a payment provider: get its webhook URL and events, then save the signing secret')
    .option('-p, --project <slug-or-id>', 'Project slug or ID (default: the linked project)')
    .option('--provider <name>', 'Provider name, e.g. stripe (default: the only one available)')
    .option('--json', 'Output the integration, its webhook URL and events as JSON; never asks for the secret')
    .action((options: ConnectOptions) => connectProvider(options, askSecret))
}
