// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * A run loads only the command it was given. These tests pin what that must
 * not change (every command, its help, the suggestions) and what would undo it
 * (an import that reaches the commands from the entry file).
 */

import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { Command } from 'commander'
import { mkdtempSync, readdirSync, readFileSync, rmSync, statSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, relative, resolve } from 'node:path'
import pkg from '../package.json' with { type: 'json' }
import { createProgram, loadProgram } from './cli.js'
import { modulesFor } from './commands/catalog.js'
import { addListedCommands, describeTopLevel } from './commands/top-level.js'
import { buildPublishedCli, node, sourceCli, startCli } from './lib/published-cli.js'

const src = import.meta.dir

/** The modules of ours that `file` imports, split by when they load. */
function importsOf(file: string): { static: string[]; dynamic: string[] } {
  const loader = file.endsWith('.tsx') ? 'tsx' : file.endsWith('.ts') ? 'ts' : 'js'
  // Type-only imports are gone here, as they are when the code runs.
  const found = new Bun.Transpiler({ loader }).scanImports(readFileSync(file, 'utf8').replace(/^#!.*/, ''))
  const local = (kinds: string[]) =>
    found
      .filter(({ kind, path }) => kinds.includes(kind) && path.startsWith('.') && !path.endsWith('.json'))
      .map(({ path }) => {
        const target = resolve(dirname(file), path)
        const candidates = [target.replace(/\.js$/, '.ts'), target.replace(/\.jsx?$/, '.tsx'), target, `${target}.ts`, join(target, 'index.ts')]
        const real = candidates.find((candidate) => statSync(candidate, { throwIfNoEntry: false })?.isFile())
        if (!real) throw new Error(`${file} imports ${path}, which is not there`)
        return real
      })
  return { static: local(['import-statement', 'require-call']), dynamic: local(['dynamic-import']) }
}

/** Every file that loading `entry` loads before anything asks for more. */
function loadedBy(entry: string): string[] {
  const seen = new Set([entry])
  for (const file of seen) for (const next of importsOf(file).static) seen.add(next)
  return [...seen]
}

function sources(dir: string): string[] {
  return readdirSync(dir, { recursive: true, encoding: 'utf8' })
    .filter((name) => /\.tsx?$/.test(name) && !/\.test\.tsx?$/.test(name))
    .map((name) => join(dir, name))
}

const walk = (command: Command): Command[] => [command, ...command.commands.flatMap(walk)]

/** The help of a command and everything below it, as it is printed. */
function printedHelp(command: Command): string[] {
  return walk(command).map((one) => {
    let text = ''
    one.configureOutput({ writeOut: (chunk) => (text += chunk), getOutHelpWidth: () => 100 })
    one.outputHelp()
    return `${(one as Command & { _hidden?: boolean })._hidden ? 'hidden ' : ''}${one.aliases().join()}\n${text}`
  })
}

describe('what the entry file loads', () => {
  test('no command and no API client, only the list of where they are', () => {
    const loaded = loadedBy(join(src, 'index.ts')).map((file) => relative(src, file))
    expect(loaded).toContain('cli.ts')
    expect(loaded.filter((file) => file.startsWith('commands/')).sort()).toEqual([
      'commands/catalog.ts',
      'commands/top-level.ts',
    ])
    expect(loaded.filter((file) => file.startsWith('api/'))).toEqual([])
  })

  test('the code that command groups share loads no group', () => {
    const shared = sources(join(src, 'lib')).filter((file) => !/mock-api|published-cli/.test(file))
    for (const file of shared) {
      const groups = loadedBy(file).filter((one) => /commands\/[^/]+\/index\.ts$/.test(relative(src, one)))
      expect(groups, relative(src, file)).toEqual([])
    }
  })

  test('a command loads everything it needs before it starts', () => {
    // An upgrade replaces the files of the CLI while a command runs, so one
    // that imports its own code later would fail with a missing file.
    const late = sources(src)
      .filter((file) => importsOf(file).dynamic.length > 0)
      .map((file) => relative(src, file))
    expect(late.sort()).toEqual(['cli.ts', 'commands/catalog.ts'])
  })
})

describe('one command loaded alone', () => {
  test('is the same command, with the same help, as in the whole CLI', async () => {
    const whole = await createProgram()
    expect(whole.commands.length).toBeGreaterThan(80)
    for (const command of whole.commands) {
      const name = command.name()
      const alone = (await loadProgram([name])).commands.find((one) => one.name() === name)
      expect(alone, `temps ${name} is not loaded: add it to src/commands/catalog.ts`).toBeDefined()
      expect(printedHelp(alone!), `temps ${name}`).toEqual(printedHelp(command))
      // An alias loads the same modules as the name.
      for (const alias of command.aliases()) expect(modulesFor(alias), `temps ${alias}`).toEqual(modulesFor(name))
    }
  })

  const loaded = async (...args: string[]) => (await loadProgram(args)).commands.map((command) => command.name())

  test('is found wherever Commander would find it', async () => {
    expect(await loaded('projects', 'list')).toEqual(['projects'])
    expect(await loaded('p', 'list')).toEqual(['projects'])
    expect(await loaded('--debug', '--target-context', 'services', 'projects', 'list')).toEqual(['projects'])
    expect(await loaded('--no-color', 'help', 'projects')).toEqual(['projects'])
    // An unknown global option hides the command from Commander too.
    expect((await loaded('--unknown', 'projects')).length).toBeGreaterThan(80)
  })

  test('keeps the commands other modules add to it', async () => {
    const subcommands = async (name: string) => (await loadProgram([name])).commands[0]!.commands.map((one) => one.name())
    // From monitors/endpoints.ts, backups/database-endpoints.ts and plugin/endpoints.ts.
    expect(await subcommands('monitors')).toEqual(expect.arrayContaining(['list', 'http-checks']))
    expect(await loaded('shield')).toEqual(['shield'])
    expect(await subcommands('plugin')).toEqual(expect.arrayContaining(['add', 'dev', 'init', 'build']))
  })
})

test('the recorded list prints like the commands it stands for', async () => {
  const { commands } = await createProgram()
  const real = new Command('temps')
  for (const command of commands) real.addCommand(command)
  const listed = new Command('temps')
  addListedCommands(listed, describeTopLevel(real))
  expect(listed.helpInformation()).toBe(real.helpInformation())
})

describe.skipIf(!node)('the published CLI', () => {
  const dir = mkdtempSync(join(tmpdir(), 'temps-loading-'))
  let cli: string[]
  beforeAll(async () => {
    cli = await buildPublishedCli(dir)
  }, 60_000)
  afterAll(() => rmSync(dir, { recursive: true, force: true }))

  async function run(command: string[], argv: string[]) {
    const child = startCli(command, argv, { dir, url: 'http://127.0.0.1:9' })
    const [stdout, stderr, code] = await Promise.all([
      new Response(child.stdout as ReadableStream).text(),
      new Response(child.stderr).text(),
      child.exited,
    ])
    return { stdout, stderr, code }
  }

  test('answers like the source for help, mistakes and the version', async () => {
    const cases = [
      [],
      ['--help'],
      ['help'],
      ['--version'],
      ['projcts'],
      ['help', 'nothing-like-it'],
      ['--unknown', 'projects'],
      ['--target-context'],
      ['projects'],
      ['projects', 'lst'],
      ['help', 'projects'],
      ['ssh', '--help'],
    ]
    await Promise.all(
      cases.map(async (argv) => {
        const [published, source] = await Promise.all([run(cli, argv), run(sourceCli, argv)])
        expect({ argv, ...published }).toEqual({ argv, ...source })
      }),
    )
    expect((await run(cli, ['projcts'])).stderr).toContain('Did you mean projects?')
  }, 60_000)

  test('loads no command from its entry file, and none of them load more later', () => {
    const dist = join(dir, 'dist')
    const files = readdirSync(dist).filter((name) => name.endsWith('.js'))
    const entry = loadedBy(join(dist, 'index.js'))
    expect(entry.length).toBeLessThan(files.length / 4)
    // Besides the list of commands itself: the hook that runs before a command
    // (`docs` has its own copy of cli.ts), and Ink's developer tools, which are
    // an empty module here.
    const allowed = ['announceCommandMaturity } = await import(', 'so Ink tried to import']
    const late = files
      .filter((name) => !entry.includes(join(dist, name)) && importsOf(join(dist, name)).dynamic.length > 0)
      .filter((name) => !allowed.some((text) => readFileSync(join(dist, name), 'utf8').includes(text)))
    expect(late).toEqual([])
  })

  test('carries no development dependency', () => {
    const dist = join(dir, 'dist')
    const files = readdirSync(dist).filter((name) => name.endsWith('.js'))
    const carried = files.filter((name) => readFileSync(join(dist, name), 'utf8').includes('node_modules/react-devtools-core'))
    expect(carried).toEqual([])
  })

  test('says what to do when its files are not all there', async () => {
    const broken = mkdtempSync(join(tmpdir(), 'temps-loading-broken-'))
    try {
      const command = await buildPublishedCli(broken)
      const dist = join(broken, 'dist')
      const entry = new Set(loadedBy(join(dist, 'index.js')))
      for (const name of readdirSync(dist)) if (!entry.has(join(dist, name))) rmSync(join(dist, name))
      const { code, stderr } = await run(command, ['projects', 'list'])
      expect(code).toBe(1)
      expect(stderr).toContain('run the command again')
      expect((await run(command, ['--help'])).code).toBe(0)
    } finally {
      rmSync(broken, { recursive: true, force: true })
    }
  }, 60_000)
})

test('the single executable runs away from the package it was built from', async () => {
  const { scripts } = (await Bun.file(join(src, '..', 'package.json')).json()) as { scripts: Record<string, string> }
  const dir = mkdtempSync(join(tmpdir(), 'temps-executable-'))
  try {
    const file = join(dir, 'temps')
    // Split first: the temporary directory may have spaces in its name.
    const [, ...build] = scripts['build:bin']!.split(' ').map((word) => (word === 'bin/temps' ? file : word))
    expect(build).toContain(file)
    const built = Bun.spawnSync([process.execPath, ...build], { cwd: join(src, '..') })
    expect({ code: built.exitCode, stderr: built.exitCode ? built.stderr.toString() : '' }).toEqual({ code: 0, stderr: '' })
    const run = (...argv: string[]) => Bun.spawnSync([file, ...argv], { cwd: dir, env: { ...process.env, HOME: dir, XDG_CONFIG_HOME: dir } })
    const version = run('--version')
    expect({ out: version.stdout.toString().trim(), err: version.stderr.toString() }).toEqual({ out: pkg.version, err: '' })
    // And finds the commands it loads on demand inside itself.
    expect(run('projects', '--help').stdout.toString()).toContain('temps projects')
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}, 60_000)
