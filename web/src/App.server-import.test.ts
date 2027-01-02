// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import path from 'node:path'

// A host application may import `@temps-sdk/console` on its server and mount
// `<TempsConsole>` in the browser only. A process of its own, because the tests
// here run with a DOM and would not notice code that needs one on import.
test('the console can be imported where there is no window', async () => {
  const script = `
    if (typeof window !== 'undefined') throw new Error('this has a window')
    const { TempsConsole } = await import('./src/App.tsx')
    console.log('TempsConsole is a', typeof TempsConsole)
  `
  const child = Bun.spawn([process.execPath, '-e', script], {
    cwd: path.resolve(import.meta.dir, '..'),
    stdout: 'pipe',
    stderr: 'pipe',
  })
  const [stdout, stderr] = await Promise.all([
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
    child.exited,
  ])

  expect(stderr).not.toContain('is not defined')
  expect(stdout).toContain('TempsConsole is a function')
}, 60_000)
