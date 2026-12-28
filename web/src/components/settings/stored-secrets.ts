// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  EncryptionStatusResponse,
  OtherConnectionResponse,
  StartBackupPlanResponse,
  StartBackupResponse,
  StoredSecretsCheckResponse,
  UnreadableValuesResponse,
} from '@/api/client/types.gen'
import { formatBytesDecimal } from '@/lib/server-monitoring'

export interface StoredSecretsSummary {
  title: string
  detail: string
  /** How much of the current pass is done, while one runs. */
  percent?: number
}

export function storedSecretsSummary(
  status: EncryptionStatusResponse
): StoredSecretsSummary {
  switch (status.state) {
    case 'encryption_key':
      return {
        title: 'Encrypted with this server’s encryption key',
        detail:
          'Data keys let you replace that key, or keep it in a service such as Vault.',
      }
    case 'backing_up':
      return {
        title: 'Backing up the database',
        detail:
          'Data keys start once the backup is checked. Everything keeps working meanwhile.',
      }
    case 'starting':
      return {
        title: 'Data keys are ready',
        detail:
          'New secrets use them within ten minutes, once every Temps process has them.',
      }
    case 'reencrypting': {
      const progress = status.reencryption
      if (!progress) {
        return {
          title: 'Encrypting stored secrets again',
          detail: 'New secrets already use the data keys.',
          percent: 0,
        }
      }
      const { columns, columns_done, pass } = progress
      return {
        title:
          pass > 1
            ? 'Checking the stored secrets once more'
            : 'Encrypting stored secrets again',
        detail: `${columns_done} of ${columns} kinds of secrets done. Everything keeps working meanwhile.`,
        percent: columns > 0 ? Math.round((100 * columns_done) / columns) : 0,
      }
    }
    case 'incomplete':
      return {
        title: 'Encrypted with data keys, with exceptions',
        detail:
          'Everything Temps can encrypt again is done. It goes on once the rest below is dealt with.',
      }
    case 'data_keys':
      return {
        title: 'Encrypted with data keys',
        detail: 'The key provider protects the data keys.',
      }
    case 'keys_gone':
      return {
        title: 'Secrets cannot be saved',
        detail:
          'The database was restored or replaced while Temps was running, and no longer has the keys that encrypt them. Finish the restore, then restart Temps.',
      }
    case 'keys_damaged':
      return {
        title: 'Secrets cannot be saved',
        detail:
          'A key that encrypts them was deleted or changed in the database. Restore encryption_installation, encryption_data_keys and encryption_data_key_wraps from a backup. Do not restart Temps before that: it still has the keys.',
      }
  }
}

/** How often to look again: only while something is going on. */
export function refreshInterval(
  status: EncryptionStatusResponse | undefined
): number | false {
  switch (status?.state) {
    case 'backing_up':
      return 3_000
    case 'starting':
    case 'reencrypting':
      return 10_000
    default:
      return false
  }
}

/** How long the backup from before data keys stays, or since when it is gone. */
export function backupKeptUntil(backup: StartBackupResponse): string {
  const on = (at: string) => new Date(at).toLocaleDateString()
  switch (backup.state) {
    case 'running':
      return 'Being made and compared with the database.'
    case 'failed':
      return 'Not made.'
    case 'deleted':
      return 'Deleted, because every secret was encrypted again and checked.'
    case 'kept':
      return backup.deleted_after
        ? `On ${backup.host}. Temps deletes it on ${on(backup.deleted_after)}.`
        : `On ${backup.host}. Temps deletes it a week after every secret is encrypted again. It opens only with the encryption key of this server.`
  }
}

/** What the backup takes, before anybody asks for it. */
export function backupNeeds(plan: StartBackupPlanResponse): string {
  if (!plan.automatic) {
    return `Temps cannot make the backup here${plan.problem ? `: ${plan.problem}` : ''}.`
  }
  if (!plan.fits) return plan.problem ?? 'There is no room for the backup.'
  return `Temps first backs up the database to ${plan.directory} and checks it. That needs at most ${formatBytesDecimal(plan.needed_bytes)}; ${formatBytesDecimal(plan.free_bytes)} are free.`
}

/** `table.column: ids`, and how many rows more there are than ids. */
export function valuesLabel(values: UnreadableValuesResponse): string {
  const more = values.rows - values.row_ids.length
  const named = values.row_ids.join(', ')
  const rest = more > 0 ? `${named ? ' and ' : ''}${more} more` : ''
  return `${values.table}.${values.column}: ${named}${rest}`
}

export function connectionLabel(connection: OtherConnectionResponse): string {
  const from = connection.client_address
    ? ` from ${connection.client_address}`
    : ''
  return `${connection.application_name || 'unnamed'}${from} (process ${connection.pid})`
}

/** What an administrator has to confirm by name before data keys start. */
export type Confirmation =
  | 'backup_taken'
  | 'accept_unreadable'
  | 'accept_unregistered'
  | 'accept_other_connections'

/** What `check` asks to be confirmed; a backup only where Temps makes none. */
export function neededConfirmations(
  check: StoredSecretsCheckResponse
): Confirmation[] {
  const needed: Confirmation[] = check.backup.automatic ? [] : ['backup_taken']
  if (!check.every_value_opens) needed.push('accept_unreadable')
  if (check.unregistered.length > 0) needed.push('accept_unregistered')
  if (check.other_connections.length > 0)
    needed.push('accept_other_connections')
  return needed
}

export function unreadableRows(unreadable: UnreadableValuesResponse[]): string {
  const rows = unreadable.reduce((sum, entry) => sum + entry.rows, 0)
  return rows === 1 ? '1 secret' : `${rows} secrets`
}

export function problemDetail(error: unknown): string | undefined {
  if (error && typeof error === 'object' && 'detail' in error) {
    const { detail } = error as { detail?: unknown }
    return typeof detail === 'string' ? detail : undefined
  }
  return undefined
}

/** What is asked before values are given up. */
export function giveUpQuestion(
  choice: {
    values: UnreadableValuesResponse
    action: 'accept' | 'delete'
  } | null
): { title: string; description: string; confirmLabel: string } {
  if (!choice) return { title: '', description: '', confirmLabel: '' }
  const { values, action } = choice
  const name = `${values.table}.${values.column}`
  return action === 'delete'
    ? {
        title: 'Delete unused secrets?',
        description: `Temps deletes the rows in ${name} ${values.deletable ?? ''} that no key opens. This cannot be undone.`,
        confirmLabel: 'Delete',
      }
    : {
        title: 'Leave these secrets as they are?',
        description: `${unreadableRows([values])} in ${name} cannot be read. They stay in the database and are not reported any more. A new value in the same place is checked again.`,
        confirmLabel: 'Leave as is',
      }
}
