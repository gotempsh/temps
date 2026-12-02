// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  buildMcpConnectPrompt,
  connectsDirectly,
  type McpConnectInput,
} from './agent-mcp-connect'

const ORIGIN = 'https://temps.example.com'
const CLI = 'bunx @temps-sdk/cli@0.1.38'
/** Every command after the sign-in runs as the account it verified. */
const AS = `${CLI} --target-context temps-example-com`

function prompt(input: Partial<McpConnectInput> = {}): string {
  return buildMcpConnectPrompt({
    origin: ORIGIN,
    cliVersion: '0.1.38',
    access: 'read',
    ...input,
  })
}
const direct = (access: 'read' | 'write' = 'read') =>
  prompt({ access, plugin: { name: 'reports', route: 'plugin' } })

describe('every prompt', () => {
  test.each([
    ['the instance', prompt()],
    [
      'a plugin through Temps',
      prompt({ plugin: { name: 'reports', route: 'temps' } }),
    ],
    ['a plugin directly', direct('write')],
  ])('%s: signs in with the CLI and asks for no secret', (_name, text) => {
    expect(text).toContain(
      `${CLI} login ${ORIGIN} --context temps-example-com --no-wait`
    )
    expect(text).toContain(
      `${CLI} login ${ORIGIN} --context temps-example-com --resume`
    )
    expect(text).toContain('Never ask me for a password or a key.')
    expect(text).not.toMatch(/tk_[A-Za-z0-9]{40}/)
    // Steps are numbered without a gap.
    const steps = [...text.matchAll(/^(\d)\. /gm)].map((m) => Number(m[1]))
    expect(steps).toEqual(steps.map((_, i) => i + 1))
  })
})

describe('through Temps', () => {
  test('read only is the plain command', () => {
    const text = prompt()
    expect(text).toContain(`${AS} mcp add <your-client> --url ${ORIGIN} --yes`)
    expect(text).not.toContain('--write')
    expect(text).not.toContain('confirm_action')
  })

  test('write asks for the write tools, and for a yes before each change', () => {
    const text = prompt({ access: 'write' })
    expect(text).toContain(`--url ${ORIGIN} --write --yes`)
    expect(text).toContain('before you call confirm_action')
  })

  test('a plugin is found by its own section', () => {
    const text = prompt({ plugin: { name: 'reports', route: 'temps' } })
    expect(text).toContain('plugin.reports --help')
    expect(text).toContain(`${ORIGIN}/plugins/reports`)
    expect(text).not.toContain('apikeys create')
  })

  test('replacing comes after the add that proved the new one, and after a yes', () => {
    const text = prompt()
    expect(text.indexOf('mcp status')).toBeLessThan(text.indexOf('mcp add'))
    expect(text.indexOf('mcp add')).toBeLessThan(text.indexOf('mcp remove'))
    expect(text).toContain('wait for my yes')
  })

  test('a section that is missing is not called disabled', () => {
    const text = prompt({ plugin: { name: 'reports', route: 'temps' } })
    expect(text).toContain('tools marked disabled are allowed')
    expect(text).toContain('only write tools shows none')
    expect(text).not.toContain('there is no plugin.reports section')
  })
})

describe('straight to the plugin', () => {
  test('the CLI makes the key and configures the client: no key passes the prompt', () => {
    const text = direct()
    expect(text).toContain(
      `${AS} mcp add <your-client> --plugin reports --url ${ORIGIN} --yes`
    )
    expect(text).toContain(`${AS} mcp remove <your-client> --plugin reports`)
    expect(text).not.toContain('Bearer')
    expect(text).not.toContain('--write')
    // Codex keeps its key in the shell, so it has no such connection.
    expect(text).not.toContain('codex')
  })

  test('write says changes are not proposed first', () => {
    const text = direct('write')
    expect(text).toContain(`--plugin reports --url ${ORIGIN} --write --yes`)
    expect(text).toContain('Ask me before the first change.')
  })

  test('every command is one a shell takes as it is, at an IPv6 address too', () => {
    const text = prompt({
      origin: 'http://[::1]:8080',
      plugin: { name: 'reports', route: 'plugin' },
    })
    const add = text.split('\n').find((line) => line.includes('mcp add'))
    expect(add).toContain("--url 'http://[::1]:8080'")
  })
})

test('a name that is not a plugin name never reaches a command', () => {
  for (const name of [
    'a;rm',
    '../x',
    'A',
    '',
    '$(id)',
    '-x',
    'x-',
    'temps',
    'plugins',
  ])
    expect(connectsDirectly(name)).toBe(false)
  const text = prompt({ plugin: { name: '$(id)', route: 'plugin' } })
  expect(text).not.toContain('$(id)')
  expect(text).toContain('mcp add <your-client>')
})

test('an address that is not one is left for the person to fill in', () => {
  const text = prompt({ origin: 'javascript:alert(1)' })
  expect(text).not.toContain('javascript')
  expect(text).toContain('<address-of-my-temps-instance>')
})

test('a plugin named temps is reached through Temps, never turned into the whole instance', () => {
  for (const route of ['temps', 'plugin'] as const) {
    const text = prompt({ plugin: { name: 'temps', route } })
    expect(text).toContain('Connect yourself to the plugin temps')
    expect(text).toContain('plugin.temps --help')
    expect(text).not.toContain('--plugin')
  }
})
