// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The published bundle of the CLI, for scripts/build.ts and for the tests that run it. */

import { join } from 'node:path'
import type { BunPlugin } from 'bun'
import { createProgram } from '../src/cli.js'
import { modulesFor } from '../src/commands/catalog.js'
import { describeTopLevel, type TopLevelCommand } from '../src/commands/top-level.js'

/**
 * Ink connects to the React DevTools when `DEV=true`, with a package that is
 * only a development dependency here and is larger than most commands.
 */
const withoutReactDevtools: BunPlugin = {
  name: 'without-react-devtools',
  setup(build) {
    build.onResolve({ filter: /^react-devtools-core$/ }, ({ path }) => ({ path, namespace: 'not-published' }))
    build.onLoad({ filter: /.*/, namespace: 'not-published' }, () => ({
      contents: 'export default { initialize() {}, connectToDevTools() {} }',
      loader: 'js',
    }))
  },
}

/** Write the list of top-level commands into `src/commands/top-level.ts`, which explains it. */
function withTopLevelCommands(commands: TopLevelCommand[]): BunPlugin {
  const placeholder = 'TOP_LEVEL_COMMANDS: readonly TopLevelCommand[] | null = null'
  return {
    name: 'top-level-commands',
    setup(build) {
      build.onLoad({ filter: /[\\/]src[\\/]commands[\\/]top-level\.ts$/ }, async ({ path }) => {
        const source = await Bun.file(path).text()
        if (!source.includes(placeholder)) throw new Error(`${path} has no "${placeholder}" to fill in`)
        const filled = placeholder.replace(/null$/, () => JSON.stringify(commands))
        return { contents: source.replace(placeholder, () => filled), loader: 'ts' }
      })
    },
  }
}

/**
 * Bundle the CLI into `outdir`: `index.js`, which `temps` runs, and the files
 * it loads when a command needs them (`src/commands/catalog.ts`).
 */
export async function bundleCli(outdir: string): Promise<Bun.BuildOutput> {
  const root = join(import.meta.dir, '..')
  const commands = describeTopLevel(await createProgram())
  const unreachable = commands.flatMap(({ name, aliases }) => [name, ...aliases]).filter((name) => modulesFor(name).length === 0)
  if (unreachable.length > 0) {
    throw new Error(`No module in src/commands/catalog.ts names these commands, so they could not run: ${unreachable.join(', ')}`)
  }
  const built = await Bun.build({
    entrypoints: [join(root, 'src/index.ts')],
    outdir,
    target: 'node',
    splitting: true,
    plugins: [withoutReactDevtools, withTopLevelCommands(commands)],
  })
  if (!built.success) throw new AggregateError(built.logs, 'CLI build failed')
  return built
}
