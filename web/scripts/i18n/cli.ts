// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  catalogProblems,
  confirm,
  driftProblems,
  readEnglish,
} from './catalogs'
import {
  baselineProblems,
  readBaseline,
  scanConsole,
  writeBaseline,
} from './source'

/**
 * The console's texts from the command line (see `web/AGENTS.md`):
 *
 *   bun run i18n:check                       everything CI checks
 *   bun run i18n:check --list pages          text still written in the code
 *   bun run i18n:check --update-baseline     lower the counts after moving text
 *   bun run i18n:accept [area:key …]         confirm translations
 */
const [command, ...args] = process.argv.slice(2)

function report(problems: string[]): void {
  for (const problem of problems) console.log(problem)
  console.log(
    problems.length === 0
      ? 'The console texts are complete.'
      : `\n${problems.length} problem${problems.length === 1 ? '' : 's'}.`
  )
  process.exitCode = problems.length === 0 ? 0 : 1
}

if (command === 'accept') {
  const left = confirm(args)
  if (left.length > 0)
    console.log(
      `These English texts changed. Once their translations are right, name them:\n  bun run i18n:accept ${left.join(' ')}`
    )
  process.exitCode = left.length === 0 ? 0 : 1
} else {
  const scan = scanConsole(readEnglish())
  const list = args.indexOf('--list')
  if (list >= 0) {
    const under = args[list + 1] ?? ''
    for (const [file, { text, format }] of scan.findings)
      if (file.startsWith(under))
        for (const { line, text: found } of [...text, ...format])
          console.log(`src/${file}:${line}: ${found}`)
  } else if (args.includes('--update-baseline')) {
    writeBaseline(scan.counts)
  } else {
    report([
      ...catalogProblems(),
      ...driftProblems(),
      ...scan.calls,
      ...scan.unused,
      ...baselineProblems(scan.counts, readBaseline()),
    ])
  }
}
