// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * For tests: the CLI as a real process, from source on Bun and, bundled as it
 * is published, on Node.
 */

import { copyFileSync, mkdtempSync } from 'node:fs'
import { join } from 'node:path'

export const sourceCli: string[] = [process.execPath, join(import.meta.dir, '..', 'index.ts')]

/** Node, or `null` where it is not installed. */
export const node = Bun.which('node')

/** Bundle the CLI into `dir` as scripts/build.ts does, and return how to run it. */
export async function buildPublishedCli(dir: string): Promise<string[]> {
  const root = join(import.meta.dir, '..', '..')
  const built = await Bun.build({ entrypoints: [join(root, 'src/index.ts')], outdir: join(dir, 'dist'), target: 'node' })
  if (!built.success) throw new AggregateError(built.logs, 'CLI build failed')
  // The bundle reads its version from the package it is in.
  copyFileSync(join(root, 'package.json'), join(dir, 'package.json'))
  return [node ?? 'node', join(dir, 'dist', 'index.js')]
}

/** Run the CLI against `url`, with an empty home below `dir`. */
export function startCli(
  cli: string[],
  argv: string[],
  { dir, url, stdin, stdout = 'pipe' }: { dir: string; url: string; stdin?: string; stdout?: 'pipe' | number },
) {
  const home = mkdtempSync(join(dir, 'home-'))
  return Bun.spawn([...cli, ...argv], {
    cwd: home,
    env: { ...process.env, HOME: home, XDG_CONFIG_HOME: home, TEMPS_API_URL: url, TEMPS_TOKEN: 'test-token' },
    stdin: stdin === undefined ? 'ignore' : new Blob([stdin]),
    stdout,
    stderr: 'pipe',
  })
}
