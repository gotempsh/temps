// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { rmSync } from 'node:fs'
import { mkdtemp } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const SIGNALS: NodeJS.Signals[] = ['SIGINT', 'SIGTERM', 'SIGHUP']

/**
 * A new directory only this user can read. `remove` deletes it; so does the
 * end of the process, Ctrl+C included, if that comes first.
 */
export async function makeTemporaryDirectory(
  prefix: string
): Promise<{ path: string; remove: () => void }> {
  const path = await mkdtemp(join(tmpdir(), prefix))
  const remove = (): void => {
    process.removeListener('exit', remove)
    for (const signal of SIGNALS) process.removeListener(signal, onSignal)
    try {
      rmSync(path, { recursive: true, force: true })
    } catch {
      // A leftover in the temporary directory must not fail what was done with it.
    }
  }
  const onSignal = (signal: NodeJS.Signals): void => {
    remove()
    // No longer handled here, so the signal now ends the process as it would
    // have, unless someone else handles it.
    process.kill(process.pid, signal)
  }
  process.once('exit', remove)
  for (const signal of SIGNALS) process.once(signal, onSignal)
  return { path, remove }
}
