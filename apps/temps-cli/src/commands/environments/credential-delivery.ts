// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// `temps environments credential-delivery <environment>`: whether an
// environment's containers get their credentials as environment variables
// or only as files.
import type { Command } from 'commander'
import { client, getErrorMessage } from '../../lib/api-client.js'
import {
  getEnvironmentCredentialDelivery,
  setEnvironmentCredentialDelivery,
} from '../../api/sdk.gen.js'
import { parseDeliveryMode, printDeliveryStatus } from '../../lib/credential-delivery.js'
import { withSpinner } from '../../ui/spinner.js'
import { json, success } from '../../ui/output.js'
import { connect, resolveTarget } from './workload.js'

interface DeliveryOptions {
  project?: string
  mode?: string
  json?: boolean
}

export function registerEnvironmentCredentialDeliveryCommands(environments: Command): void {
  environments
    .command('credential-delivery <environment>')
    .description(
      "Show or set how the environment's containers receive credentials: `env` (environment variables) or `file` (only files under /run/secrets, with NAME_FILE holding the path). Takes effect on the next deployment"
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--mode <mode>', 'env or file')
    .option('--json', 'Output in JSON format')
    .action(deliveryCmd)
}

async function deliveryCmd(environment: string, options: DeliveryOptions): Promise<void> {
  const mode = parseDeliveryMode(options.mode)
  await connect()
  const target = await resolveTarget(options.project, environment)
  const path = { project_id: target.projectId, environment_id: target.environmentId }
  const status = await withSpinner(
    mode === undefined ? 'Fetching credential delivery...' : 'Updating credential delivery...',
    async () => {
      const { data, error } =
        mode === undefined
          ? await getEnvironmentCredentialDelivery({ client, path })
          : await setEnvironmentCredentialDelivery({ client, path, body: { mode } })
      if (error || !data) throw new Error(getErrorMessage(error))
      return data
    }
  )
  if (options.json) {
    json(status)
    return
  }
  const name = `${target.projectSlug}/${target.environmentSlug}`
  if (mode !== undefined) {
    success(`Credential delivery of ${name} is now ${status.mode}; it applies to the next deployment`)
  }
  printDeliveryStatus(`Credential delivery of ${name}`, status)
}
