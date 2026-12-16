// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'

// DESIGN.md: links never gain an underline on hover; standalone links use
// `text-primary` and darken on hover.
// The overview plus the folders this feature added links to.
const FOLDERS = ['.', '../../experiments', '../../funnel', '../../people']

test('no overview link gains an underline on hover', () => {
  const offenders = FOLDERS.flatMap((folder) => {
    const dir = join(import.meta.dir, folder)
    return readdirSync(dir)
      .filter((name) => name.endsWith('.tsx') && !name.includes('.test.'))
      .filter((name) =>
        readFileSync(join(dir, name), 'utf8').includes('hover:underline')
      )
      .map((name) => join(folder, name))
  })
  expect(offenders).toEqual([])
})
