// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { parseEnvFile } from './env-file.js'

test('strips the shell-style export prefix from names', () => {
  expect(parseEnvFile('export API_KEY=abc\nexport DB_URL="postgres://x"\nPLAIN=1\n')).toEqual({
    API_KEY: 'abc',
    DB_URL: 'postgres://x',
    PLAIN: '1',
  })
})

test('handles tabs after export, comments and quotes', () => {
  const parsed = parseEnvFile(
    ['# c', 'export\tA=1 # note', "B='x # y'", 'C="a b" # tail', 'D=http://h/#frag', 'exportX=2'].join('\n')
  )
  expect(parsed).toEqual({ A: '1', B: 'x # y', C: 'a b', D: 'http://h/#frag', exportX: '2' })
})
