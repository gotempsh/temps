// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Builds the console and fails when a page downloads what it does not show.
 *
 * Both rules are about what the browser fetches before the page can render:
 * the page's own chunks with everything they import statically, never what
 * they load later with an `import()` of their own.
 *   - heavy libraries must not be in them;
 *   - together they stay under a size, with room to grow.
 *
 * `bun run check:bundle`, which builds into `dist` as `bun run build` does.
 * When a rule fails, `import()` the heavy part where it is shown
 * (`src/lib/lazy-page.tsx`), or raise the limit here and say why in the PR.
 */
import { statSync } from 'node:fs'
import path from 'node:path'
import { createRsbuild, loadConfig } from '@rsbuild/core'

process.env.NODE_ENV = 'production'
const root = path.resolve(import.meta.dirname, '..')

/** Shown by a page or two each, by a path their modules have. */
const ON_DEMAND = {
  'the full Lucide icon set': '/lucide-react/dist/esm/icons/index.',
  'three.js': '/node_modules/three/',
  'the globe renderer': '/node_modules/@react-three/',
  'the replay player': '/node_modules/rrweb-player/',
}

/**
 * `imports` are the requests, as written in the source, of the dynamic imports
 * that open the page; `maxKb` is script before compression.
 */
const SHELL = ['./App']
const SERVICE = [...SHELL, './pages/ProjectDetail']
const PAGES = [
  { name: 'Login', imports: SHELL, maxKb: 3200 },
  {
    name: 'Service overview',
    imports: [...SERVICE, '@/components/project-frame/ProjectOverviewPage'],
    maxKb: 3600,
  },
  {
    name: 'Service errors',
    imports: [...SERVICE, '@/components/projects/ErrorTracking'],
    maxKb: 3600,
  },
  {
    name: 'Service analytics',
    imports: [...SERVICE, '@/components/project/ProjectAnalytics'],
    maxKb: 4600,
  },
]

const { content: rsbuildConfig } = await loadConfig({ cwd: root })
const rsbuild = await createRsbuild({ cwd: root, rsbuildConfig })
const { stats } = await rsbuild.build()
const { chunks } = stats.toJson({
  all: false,
  chunks: true,
  chunkModules: true,
  chunkOrigins: true,
  nestedModules: true,
  ids: true,
  // Without these the stats fold most modules into "+ 90 more" entries.
  dependentModules: true,
  groupModulesByPath: false,
  chunkModulesSpace: Infinity,
  nestedModulesSpace: Infinity,
})

/** Every module of a chunk, the ones merged into another included. */
function* modulePaths(modules) {
  for (const module of modules ?? []) {
    yield (module.name ?? module.identifier ?? '').replaceAll('\\', '/')
    yield* modulePaths(module.modules)
  }
}

const problems = []
for (const { name, imports, maxKb } of PAGES) {
  const own = chunks.filter((chunk) => chunk.initial)
  for (const request of imports) {
    const opened = chunks.filter((chunk) =>
      chunk.origins.some((origin) => origin.request === request)
    )
    // A renamed page must not turn its check into one that always passes.
    if (opened.length === 0)
      problems.push(`${name}: nothing imports ${request}`)
    own.push(...opened)
  }
  const pageChunks = [...new Set(own)]
  const files = pageChunks
    .flatMap((chunk) => chunk.files)
    .filter((file) => file.endsWith('.js'))
  const kb = Math.round(
    files.reduce(
      (sum, file) =>
        sum + statSync(path.join(rsbuild.context.distPath, file)).size,
      0
    ) / 1024
  )
  console.log(`${name}: ${files.length} scripts, ${kb} KB (limit ${maxKb} KB)`)
  if (kb > maxKb) problems.push(`${name}: ${kb} KB of script, over ${maxKb} KB`)

  const paths = pageChunks.flatMap((chunk) => [...modulePaths(chunk.modules)])
  for (const [library, part] of Object.entries(ON_DEMAND)) {
    const found = paths.find((modulePath) => modulePath.includes(part))
    if (found) problems.push(`${name}: downloads ${library} (${found})`)
  }
}

// The rules must be able to fail: each library is in the build somewhere.
const all = chunks.flatMap((chunk) => [...modulePaths(chunk.modules)])
for (const [library, part] of Object.entries(ON_DEMAND)) {
  if (!all.some((modulePath) => modulePath.includes(part))) {
    problems.push(`no chunk has ${library}: its path in ON_DEMAND is stale`)
  }
}

if (problems.length > 0) {
  console.error(`\nBundle check failed:\n- ${problems.join('\n- ')}`)
  process.exit(1)
}
