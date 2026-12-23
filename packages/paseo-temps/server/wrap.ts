// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Which Paseo agents run in a Temps sandbox, and the launch wrap that puts
 * them there.
 *
 * Paseo starts a provider's harness as `[...wrap, command, ...args]`. With
 * the wrap `temps run --workspace <cwd> --sync-every 5 --`, the harness
 * (`claude`, or Codex's `app-server`) runs in the sandbox linked to the
 * agent's directory, its credential comes from the daemon's environment,
 * and its changes are applied back to the directory every few seconds so
 * Paseo's diff view follows along. Changes come back as git patches, so a
 * directory outside git runs without `--sync-every`, which the CLI refuses
 * there; it says that the changes stay in the sandbox.
 *
 * Each wrapped agent keeps one terminal open on the Temps server while it
 * runs, and the server allows 4 per user: a fifth agent started meanwhile is
 * refused with that reason until one ends.
 *
 * `--workspace` matters: Paseo starts Codex's app-server from the daemon's
 * own directory and passes each thread's directory over JSON-RPC, so the
 * process cwd does not say which workspace an agent belongs to.
 */

import { accessSync, constants, existsSync, realpathSync, statSync } from 'node:fs'
import { delimiter, dirname, isAbsolute, join, resolve } from 'node:path'

/** Opt in per provider: any provider id ending in this suffix. */
export const PROVIDER_SUFFIX = '-temps'
/** Opt in per agent: this label set to `sandbox`. */
export const LABEL_KEY = 'temps'
export const LABEL_VALUE = 'sandbox'

/** How often the sandbox's changes are applied to the local directory. */
export const SYNC_EVERY_SECONDS = 5

export function wantsSandbox(provider: string, labels: Readonly<Record<string, string>>): boolean {
  return provider.endsWith(PROVIDER_SUFFIX) || labels[LABEL_KEY] === LABEL_VALUE
}

/**
 * Whether `dir` is in a git checkout: a `.git` (a file in a worktree) there
 * or above. Above where the directory really is, as git and the CLI see it:
 * a symlink into a checkout's subdirectory is in that checkout, and one
 * leading out of a checkout is not.
 */
function inGitCheckout(dir: string): boolean {
  let start = resolve(dir)
  try {
    start = realpathSync(start)
  } catch {
    // A directory that does not exist (yet) is judged by its name.
  }
  for (let d = start; ; d = dirname(d)) {
    if (existsSync(join(d, '.git'))) return true
    if (dirname(d) === d) return false
  }
}

export function launchWrap(tempsBin: string, cwd: string): [string, ...string[]] {
  const sync = inGitCheckout(cwd) ? ['--sync-every', String(SYNC_EVERY_SECONDS)] : []
  return [tempsBin, 'run', '--workspace', cwd, ...sync, '--']
}

/**
 * Absolute path of the `temps` CLI on the daemon host: the first executable
 * `temps` on PATH. Paseo requires the wrap's executable to be absolute.
 */
export function findTemps(path: string | undefined): string | null {
  for (const dir of (path ?? '').split(delimiter)) {
    if (!dir || !isAbsolute(dir)) continue
    const candidate = join(dir, 'temps')
    try {
      // A directory named `temps` is searchable (X_OK) but not the CLI;
      // `statSync` follows a symlink to the real binary.
      accessSync(candidate, constants.X_OK)
      if (!statSync(candidate).isFile()) continue
      return candidate
    } catch {
      // not here
    }
  }
  return null
}
