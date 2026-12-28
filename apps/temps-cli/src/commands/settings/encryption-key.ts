// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps settings encryption-key`: whether the server runs with the key its
 * stored secrets were encrypted with, and where it reads the key from.
 */
import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { client, setupClient } from '../../lib/api-client.js'
import { getEncryptionKey } from '../../api/sdk.gen.js'
import type { EncryptionKeyResponse } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { info, json, keyValue, newline, success, warning } from '../../ui/output.js'
import { fail } from '../../lib/command-kit.js'

export function registerEncryptionKeyCommand(settings: Command): void {
  settings
    .command('encryption-key')
    .description('Show whether the server runs with the encryption key its stored secrets need')
    .option('--json', 'Output in JSON format')
    .action(encryptionKeyAction)
}

async function encryptionKeyAction(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()
  const key = await withSpinner('Encryption key...', async () => {
    const answer = await getEncryptionKey({ client })
    if (answer.error || !answer.data) fail('Could not read what is known about the encryption key', answer.error)
    return answer.data
  })
  if (options.json) {
    json(key)
    return
  }
  newline()
  show(key)
  if (key.source) keyValue('Read from', key.source)
  newline()
}

function show(key: EncryptionKeyResponse): void {
  if (key.state === 'confirmed') {
    success('This is the encryption key of this installation')
    return
  }
  if (key.state === 'not_confirmed') {
    info('Nothing that is stored shows yet whether this is the right encryption key')
    return
  }
  const opened = key.secrets_tried > 0 ? `: it opened ${key.secrets_opened} of ${key.secrets_tried}` : ''
  warning(
    `The encryption key does not fit the stored secrets${opened}. ` +
      'Nothing stored was changed. Put the original key back and restart Temps' +
      (key.secrets_tried > 0 ? '. If it is lost, enter the secrets again' : ''),
  )
  if (key.since) keyValue('Since', key.since)
  if (key.unopened.length > 0) keyValue('Not opened', key.unopened.join(', '))
}
