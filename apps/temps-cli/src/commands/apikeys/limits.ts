// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps apikeys limits`: how long a new API key or project token may live
 * on this server, and after how long an unused one is pointed out.
 */
import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { client, setupClient } from '../../lib/api-client.js'
import { getCredentialLimits } from '../../api/sdk.gen.js'
import type { ApiKeyResponse, CredentialLimits } from '../../api/types.gen.js'
import { fail } from '../../lib/command-kit.js'
import { withSpinner } from '../../ui/spinner.js'
import { json, keyValue, newline } from '../../ui/output.js'

/** Why the server points a key out in the list. */
export function reasons(key: Pick<ApiKeyResponse, 'outside_limits' | 'unused' | 'expires_at'>): string {
  return [
    key.outside_limits && (key.expires_at ? 'lives too long' : 'never expires'),
    key.unused && 'unused',
  ].filter(Boolean).join(', ')
}

/** The limits as the rows `temps apikeys limits` prints. */
export function limitRows(limits: CredentialLimits): Array<[string, string]> {
  const days = (value: number | null | undefined, none: string) => (value == null ? none : `${value} days`)
  return [
    ['Longest lifetime', days(limits.max_lifetime_days, 'no limit')],
    // A longest lifetime means every key expires, whatever the flag says.
    ['Expiry required', limits.require_expiry || limits.max_lifetime_days != null ? 'yes' : 'no'],
    ['Pointed out when unused for', days(limits.unused_warning_days, 'never')],
  ]
}

export function registerLimitsCommand(apikeys: Command): void {
  apikeys
    .command('limits')
    .description('Show how long a new API key or project token may live on this server')
    .option('--json', 'Output in JSON format')
    .action(showLimits)
}

async function showLimits(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()
  const limits = await withSpinner('Key limits...', async () => {
    const { data, error } = await getCredentialLimits({ client })
    if (error || !data) fail('Could not read the key limits', error)
    return data
  })
  if (options.json) {
    json(limits)
    return
  }
  newline()
  for (const [label, value] of limitRows(limits)) keyValue(label, value)
  newline()
}
