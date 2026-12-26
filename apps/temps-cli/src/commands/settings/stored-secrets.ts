// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps settings stored-secrets`: what protects the secrets in the database,
 * and the switch to data keys.
 */
import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { client, setupClient } from '../../lib/api-client.js'
import { getEncryptionStatus, startDataKeys } from '../../api/sdk.gen.js'
import type { EncryptionStatusResponse } from '../../api/types.gen.js'
import { fail } from '../../lib/command-kit.js'
import { promptConfirm } from '../../ui/prompts.js'
import { withSpinner } from '../../ui/spinner.js'
import { info, json, keyValue, newline, success, warning } from '../../ui/output.js'

interface StoredSecretsOptions {
  useDataKeys?: boolean
  json?: boolean
  yes?: boolean
}

export function describeState(status: EncryptionStatusResponse): string {
  switch (status.state) {
    case 'encryption_key':
      return "encrypted with this server's encryption key"
    case 'starting':
      return 'data keys are ready; new secrets use them within ten minutes'
    case 'reencrypting': {
      const progress = status.reencryption
      const done = progress ? ` (${progress.columns_done} of ${progress.columns} kinds of secrets, pass ${progress.pass})` : ''
      return `being encrypted again with data keys${done}`
    }
    case 'data_keys':
      return 'encrypted with data keys'
  }
}

export function registerStoredSecretsCommand(settings: Command): void {
  settings
    .command('stored-secrets')
    .description('Show what protects the stored secrets, or encrypt them with data keys')
    .option('--use-data-keys', 'Encrypt new secrets with data keys, and the stored ones again in the background')
    .option('--json', 'Output in JSON format')
    .option('-y, --yes', 'Skip the confirmation')
    .action(storedSecretsAction)
}

async function storedSecretsAction(options: StoredSecretsOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  if (options.useDataKeys && !options.yes) {
    warning('Temps releases from before data keys cannot read the stored secrets any more. Update every separate `temps proxy` first.')
    const confirmed = await promptConfirm({ message: 'Use data keys?', default: false })
    if (!confirmed) {
      info('Nothing was changed')
      return
    }
  }
  const status = await withSpinner('Stored secrets...', async () => {
    const answer = options.useDataKeys ? await startDataKeys({ client }) : await getEncryptionStatus({ client })
    if (answer.error || !answer.data) {
      fail(options.useDataKeys ? 'Could not start using data keys' : 'Could not read what protects the stored secrets', answer.error)
    }
    return answer.data
  })
  if (options.json) {
    json(status)
    return
  }
  if (options.useDataKeys) success('Data keys are ready')
  newline()
  keyValue('Stored secrets', describeState(status))
  keyValue('Key provider', status.key_ref)
  const unreadable = status.reencryption?.unreadable ?? []
  if (unreadable.length) {
    newline()
    warning('No key of this server opens these, so they were left as they are. Enter them again:')
    for (const entry of unreadable) console.log(`  ${entry.table}.${entry.column}: ${entry.rows}`)
  }
  newline()
}
