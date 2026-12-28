// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps settings stored-secrets`: what protects the secrets in the database,
 * and whether they all open. The switch to data keys is in the console: it cannot
 * be undone, so it needs a person with a second factor, and the CLI has a key.
 */
import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { client, setupClient } from '../../lib/api-client.js'
import { checkStoredSecrets, getEncryptionStatus } from '../../api/sdk.gen.js'
import type {
  EncryptionStatusResponse,
  OtherConnectionResponse,
  StartBackupResponse,
  StoredSecretsCheckResponse,
  UnreadableValuesResponse,
} from '../../api/types.gen.js'
import { fail } from '../../lib/command-kit.js'
import { withSpinner } from '../../ui/spinner.js'
import { info, json, keyValue, newline, success, warning } from '../../ui/output.js'

interface StoredSecretsOptions {
  check?: boolean
  json?: boolean
}

export function describeState(status: EncryptionStatusResponse): string {
  switch (status.state) {
    case 'encryption_key':
      return "encrypted with this server's encryption key"
    case 'backing_up':
      return "encrypted with this server's encryption key; the database is being backed up before data keys start"
    case 'starting':
      return 'data keys are ready; new secrets use them within ten minutes'
    case 'reencrypting': {
      const progress = status.reencryption
      const done = progress ? ` (${progress.columns_done} of ${progress.columns} kinds of secrets, pass ${progress.pass})` : ''
      return `being encrypted again with data keys${done}`
    }
    case 'incomplete':
      return 'encrypted with data keys, except for the ones listed'
    case 'data_keys':
      return 'encrypted with data keys'
    case 'keys_gone':
      return 'NOT SAVED: the database was restored or replaced while Temps was running and no longer has the data keys. Finish the restore, then restart Temps'
    case 'keys_damaged':
      return 'NOT SAVED: a data key was deleted or changed in the database. Restore encryption_installation, encryption_data_keys and encryption_data_key_wraps from a backup, and do not restart Temps before that: it still has the keys'
  }
}

/** Where the backup from before data keys is, and until when. */
export function describeBackup(backup: StartBackupResponse): string {
  switch (backup.state) {
    case 'running':
      return `being made: ${backup.path}`
    case 'failed':
      return `failed, and nothing was changed: ${backup.problem ?? 'no reason is known'}`
    case 'kept':
      return `${backup.path} on ${backup.host}, deleted ${backup.deleted_after ? `after ${backup.deleted_after}` : 'a week after every secret is encrypted again'}`
    case 'deleted':
      return 'deleted, because every secret was encrypted again and checked'
  }
}

export function describeValues(values: UnreadableValuesResponse): string {
  const more = values.rows - values.row_ids.length
  const ids = values.row_ids.join(', ')
  return `${values.table}.${values.column}: ${ids}${more > 0 ? `${ids ? ' and ' : ''}${more} more` : ''}`
}

export function describeConnection(connection: OtherConnectionResponse): string {
  const from = connection.client_address ? ` from ${connection.client_address}` : ''
  return `${connection.application_name || 'unnamed'}${from} (process ${connection.pid})`
}

export function registerStoredSecretsCommand(settings: Command): void {
  settings
    .command('stored-secrets')
    .description('Show what protects the stored secrets, or check that every one opens')
    .option('--check', 'Open every stored secret and change nothing')
    .option('--json', 'Output in JSON format')
    .action(storedSecretsAction)
}

async function storedSecretsAction(options: StoredSecretsOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  if (options.check) return checkAction(options)
  const status = await withSpinner('Stored secrets...', async () => {
    const answer = await getEncryptionStatus({ client })
    if (answer.error || !answer.data) fail('Could not read what protects the stored secrets', answer.error)
    return answer.data
  })
  if (options.json) {
    json(status)
    return
  }
  newline()
  keyValue('Stored secrets', describeState(status))
  keyValue('Key provider', status.key_ref)
  if (status.backup) keyValue('Backup from before', describeBackup(status.backup))
  printAccepted(status.reencryption?.accepted ?? 0)
  printUnreadable(status.reencryption?.unreadable ?? [])
  printUnregistered(status.reencryption?.unregistered ?? [])
  const found = status.reencryption?.old_format_found
  if (found) {
    printList(
      `On ${found.found_at}, these were encrypted with the server's key again, although all had been encrypted with data keys. ` +
        'An older Temps wrote them, or somebody put them back from a backup:',
      found.values.map(describeValues),
    )
  }
  if (status.state === 'encryption_key') {
    info('An administrator can switch to data keys in the console: Settings > Security > Stored secrets')
  }
  newline()
}

/** Exits with 1 when a secret does not open, so that a script can rely on it. */
async function checkAction(options: StoredSecretsOptions): Promise<void> {
  const check = await withSpinner('Opening every stored secret...', async () => {
    const answer = await checkStoredSecrets({ client })
    if (answer.error || !answer.data) fail('Could not check the stored secrets', answer.error)
    return answer.data
  })
  if (!check.every_value_opens) process.exitCode = 1
  if (options.json) {
    json(check)
    return
  }
  printCheck(check)
}

function printCheck(check: StoredSecretsCheckResponse): void {
  newline()
  if (check.every_value_opens) success(`Every known stored secret opens: ${check.rows} rows in ${check.columns} columns`)
  printUnreadable(check.unreadable)
  printAccepted(check.accepted)
  printList(
    'These do not open, but an early release stored such values unencrypted, so they may be fine:',
    check.undecided.map(describeValues),
  )
  printList("These are still encrypted with the server's key. They are encrypted again in the background:", check.old_format.map(describeValues))
  printUnregistered(check.unregistered)
  printList(
    'These other database connections are open. Stop or update any that is an older Temps before you start data keys:',
    check.other_connections.map(describeConnection),
  )
  newline()
}

function printUnreadable(unreadable: UnreadableValuesResponse[]): void {
  printList(
    'These cannot be read. Enter the ones you need again; an administrator can accept or delete the rest in the console, under Settings > Security > Stored secrets:',
    unreadable.map(describeValues),
  )
}

function printAccepted(accepted: number): void {
  if (accepted > 0) info(`${accepted} secrets cannot be read and were accepted as lost`)
}

function printUnregistered(columns: string[]): void {
  printList('Temps does not know these columns with secrets, so it leaves them as they are. Update the program they belong to:', columns)
}

function printList(title: string, lines: string[]): void {
  if (!lines.length) return
  newline()
  warning(title)
  for (const line of lines) console.log(`  ${line}`)
}
