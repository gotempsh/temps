// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  buildMcpConnectPrompt,
  isPluginName,
  pluginMcpUrl,
  type McpConnectInput,
} from './agent-mcp-connect'

const ORIGIN = 'https://temps.example.com'
const CLI = 'bunx @temps-sdk/cli@0.1.38'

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
    expect(text).toContain(`${CLI} mcp add <your-client> --url ${ORIGIN} --yes`)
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
})

describe('straight to the plugin', () => {
  test('the key can read projects and nothing else, and is never printed', () => {
    const text = direct()
    const command = text.split('\n').find((line) => line.includes('KEY=$('))
    expect(command).toContain(
      '--role custom --permissions projects:read --expires-in 90'
    )
    expect(command).toContain('--name "mcp-reports-$(date +%Y%m%d%H%M%S)"')
    expect(command).toContain(`reports ${ORIGIN}/api/x/reports/mcp`)
    expect(command).toContain('>/dev/null')
    expect(command).toEndWith('unset KEY')
    expect(command).not.toContain('projects:write')
  })

  test('write adds the one permission and says changes are not proposed first', () => {
    const text = direct('write')
    expect(text).toContain('--permissions projects:read,projects:write')
    expect(text).toContain('Ask me before the first change.')
  })

  test('the key is created by a command a shell accepts', () => {
    const command = direct()
      .split('\n')
      .find((line) => line.includes('KEY=$('))
    const checked = Bun.spawnSync(['sh', '-n', '-c', (command ?? '').trim()])
    expect(checked.exitCode).toBe(0)
  })
})

test('a name that is not a plugin name never reaches a command', () => {
  for (const name of ['a;rm', '../x', 'A', '', '$(id)', '-x'])
    expect(isPluginName(name)).toBe(false)
  const text = prompt({ plugin: { name: '$(id)', route: 'plugin' } })
  expect(text).not.toContain('$(id)')
  expect(text).toContain('mcp add <your-client>')
})

test('an address that is not one is left for the person to fill in', () => {
  const text = prompt({ origin: 'javascript:alert(1)' })
  expect(text).not.toContain('javascript')
  expect(text).toContain('<address-of-my-temps-instance>')
})

test('the endpoint is the plugin proxy', () => {
  expect(pluginMcpUrl(ORIGIN, 'reports')).toBe(`${ORIGIN}/api/x/reports/mcp`)
})
