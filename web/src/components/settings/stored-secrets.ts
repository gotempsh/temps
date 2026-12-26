// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  EncryptionStatusResponse,
  OtherConnectionResponse,
  StoredSecretsCheckResponse,
  UnreadableValuesResponse,
} from '@/api/client/types.gen'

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
  }
}

/** How often to look again: only while something is going on. */
export function refreshInterval(
  status: EncryptionStatusResponse | undefined
): number | false {
  return status?.state === 'starting' || status?.state === 'reencrypting'
    ? 10_000
    : false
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

/** What `check` asks to be confirmed; a backup always is. */
export function neededConfirmations(
  check: StoredSecretsCheckResponse
): Confirmation[] {
  const needed: Confirmation[] = ['backup_taken']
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
