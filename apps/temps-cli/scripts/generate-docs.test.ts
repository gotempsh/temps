// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { Command } from 'commander'
import { join } from 'node:path'
import { createProgram } from '../src/cli.js'
import { registerImportDataCommands } from '../src/commands/services/import-data.js'
import { registerEnvironmentWorkloadCommands } from '../src/commands/environments/workload.js'
import { registerUsersCommands } from '../src/commands/users/index.js'
import { escapeForMdx, extractCommandInfo, generateMarkdown } from './generate-docs.js'

function fixtureCommand(): Command {
  return new Command('fixture')
    .exitOverride()
    .configureOutput({ writeErr: () => {} })
}

describe('documentation option requirements', () => {
  test('a value-taking option can be omitted but requires a value when supplied', () => {
    const command = fixtureCommand().option('--input <value>', 'Optional input')

    expect(extractCommandInfo(command).options[0]?.required).toBe(false)
    expect(() => command.parse([], { from: 'user' })).not.toThrow()
    expect(() => command.parse(['--input'], { from: 'user' })).toThrow(
      'argument missing',
    )
  })

  test('a mandatory flag remains required when its argument is optional', () => {
    const command = fixtureCommand().requiredOption('--mode [value]', 'Required mode')

    expect(extractCommandInfo(command).options[0]?.required).toBe(true)
    expect(() => command.parse([], { from: 'user' })).toThrow('required option')
    expect(() => command.parse(['--mode'], { from: 'user' })).not.toThrow()
  })

  test('a mandatory flag with a value is documented as required', () => {
    const command = fixtureCommand().requiredOption('--target <name>', 'Target name')

    expect(extractCommandInfo(command).options[0]?.required).toBe(true)
    expect(() => command.parse([], { from: 'user' })).toThrow('required option')
    expect(() => command.parse(['--target', 'example'], { from: 'user' })).not.toThrow()
  })

  test('database import flags retain their actual mandatory and optional contract', () => {
    const services = fixtureCommand().name('services')
    registerImportDataCommands(services)
    const commands = extractCommandInfo(services).subcommands
    const importOptions = new Map(
      commands
        .find((command) => command.name === 'services import-data')
        ?.options.map((option) => [option.flags, option.required]),
    )
    expect(importOptions.get('--id <id>')).toBe(true)
    expect(importOptions.get('--target <name>')).toBe(true)
    for (const flag of [
      '--source-url-env <var>',
      '--source-url <url>',
      '--confirm-target <name>',
      '--timeout <minutes>',
    ]) {
      expect(importOptions.get(flag)).toBe(false)
    }
    const pageOptions = new Map(
      commands
        .find((command) => command.name === 'services import-data-runs')
        ?.options.map((option) => [option.flags, option.required]),
    )
    expect(pageOptions.get('--id <id>')).toBe(true)
    expect(pageOptions.get('--page <n>')).toBe(false)
    expect(pageOptions.get('--page-size <n>')).toBe(false)
  })
})


test('reference headings include required, optional and variadic arguments', () => {
  const command = fixtureCommand().argument('<environment>').argument('[files...]')
  const info = extractCommandInfo(command)
  for (const format of ['markdown', 'mdx'] as const) {
    expect(generateMarkdown([info], 2, format)).toContain('`fixture <environment> [files...]`')
  }
})

test('workload and recovery references match their CLI contracts', () => {
  const env = fixtureCommand().name('env')
  registerEnvironmentWorkloadCommands(env)
  const commands = extractCommandInfo(env)
  const docs = generateMarkdown([commands])
  expect(docs).toContain('`env placement explain <environment>`')
  expect(docs).toContain('`env isolation set <environment> <isolation>`')
  expect(docs).toContain('Project slug or ID')
  expect(docs).toContain('only when ingress mode is enforce')
  expect(docs).toContain('login_enforced')
  const volumes = commands.subcommands.find(c => c.name === 'env volumes')!
  for (const [name, flag] of [['create', '--name'], ['attach', '--mount-path']]) {
    const cmd = volumes.subcommands.find(c => c.name === `env volumes ${name}`)!
    expect(cmd.arguments).toContain('<environment>')
    expect(cmd.options.find(o => o.flags.includes(flag!))?.required).toBe(true)
  }
  const root = fixtureCommand()
  registerUsersCommands(root)
  expect(generateMarkdown(extractCommandInfo(root).subcommands)).toContain('Password sign-in is blocked when require_mfa_for_admins applies')
})

test('a pipe in an option flag is escaped so it does not split the table row', () => {
  const command = fixtureCommand().option('--consent <accept|refuse>', 'Consent choice')
  for (const format of ['markdown', 'mdx'] as const) {
    const row = generateMarkdown([extractCommandInfo(command)], 2, format)
      .split('\n')
      .find((line) => line.includes('--consent'))!
    expect(row).toContain('`--consent <accept\\|refuse>`')
    expect(row.replace(/\\\|/g, '').split('|')).toHaveLength(6)
  }
})

test('placeholders in mdx text are escaped outside code spans, so they do not open JSX tags', () => {
  expect(escapeForMdx('narrowed as <project_id>:<environment_id>')).toBe(
    'narrowed as \\<project_id>:\\<environment_id>'
  )
  expect(escapeForMdx('run `temps data info <service>` first')).toBe(
    'run `temps data info <service>` first'
  )
  const command = fixtureCommand()
    .description('Files land in /run/secrets/<KEY>')
    .option('--projects <projects>', 'IDs, each as <project_id>:<environment_id>')
  const root = fixtureCommand().name('root')
  root.addCommand(command)
  const info = extractCommandInfo(root)
  const mdx = generateMarkdown([info], 2, 'mdx')
  const markdown = generateMarkdown([info], 2, 'markdown')
  const outsideCode = mdx.replace(/`[^`]*`/g, '')
  expect(outsideCode).not.toMatch(/(^|[^\\])<[A-Za-z_]/)
  expect(mdx).toContain('`--projects <projects>`')
  expect(markdown).toContain('each as \\<project_id>:\\<environment_id>')
})

test('placeholders and braces in descriptions are literal text in MDX', () => {
  const parent = new Command('fixture').description('Make <member> the hub')
  parent
    .command('join')
    .description('Named worker-<random>, see `temps join <node>`')
    .option('--config <json>', 'Settings, e.g. {"path":"/healthz"} (<=1 MiB)')
  const info = extractCommandInfo(parent)

  const mdx = generateMarkdown([info], 2, 'mdx')
  expect(mdx).toContain('Make \\<member> the hub')
  expect(mdx).toContain('- `join` - Named worker-\\<random>, see `temps join <node>`')
  expect(mdx).toContain('Settings, e.g. \\{"path":"/healthz"} (\\<=1 MiB)')

  const markdown = generateMarkdown([info])
  expect(markdown).toContain('Make \\<member> the hub')
  expect(markdown).toContain('see `temps join <node>`')
  expect(markdown).toContain('e.g. {"path":"/healthz"} (<=1 MiB)')
})

test('a flag is required only when nothing else can give its value', async () => {
  const program = await createProgram()
  const rows = (path: string[]) => {
    let command: Command = program
    for (const name of path) command = command.commands.find((sub) => sub.name() === name)!
    const lines = generateMarkdown([extractCommandInfo(command)]).split('\n')
    return (flag: string) => lines.find((line) => line.startsWith(`| \`${flag}`))
  }
  // Query values: only their own flags set them.
  const event = rows(['analytics', 'get-event-detail'])
  expect(event('--start-date')).toEndWith('| - | Yes |')
  expect(event('--end-date')).toEndWith('| - | Yes |')
  // A secret comes from stdin or a file, and a body field also from --from-file.
  const token = rows(['environments', 'reachability', 'check-cloudflare-token'])
  expect(token('--token-stdin')).toEndWith('| - | Value needed |')
  expect(token('--token-file')).toEndWith('| - | Value needed |')
  expect(token('--from-file')).toEndWith('| - | No |')
})

test('the reference documents the same top-level commands as `temps --help`', async () => {
  const generator = Bun.spawnSync([
    process.execPath,
    join(import.meta.dir, 'generate-docs.ts'),
    '--format',
    'json',
  ])
  expect(generator.exitCode).toBe(0)
  const commands = JSON.parse(generator.stdout.toString()) as {
    name: string
    subcommands: { name: string }[]
  }[]
  const documented = commands.map((command) => command.name)
  const shown = (await createProgram())
    .commands.filter((command) => !(command as Command & { _hidden?: boolean })._hidden)
    .map((command) => command.name())
  expect(documented.sort()).toEqual(shown.sort())
  const plugin = commands.find((command) => command.name === 'plugin')
  expect(plugin?.subcommands.map((sub) => sub.name)).not.toContain('plugin publish')
}, 30_000)

test('the generator fails when it cannot produce the reference', () => {
  const missing = join(import.meta.dir, 'generate-docs.ts', 'CLI.md')
  const generator = Bun.spawnSync([process.execPath, join(import.meta.dir, 'generate-docs.ts'), '--output', missing])
  expect(generator.stderr.toString()).not.toBe('')
  expect(generator.exitCode).toBe(1)
}, 30_000)
