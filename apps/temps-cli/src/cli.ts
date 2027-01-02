// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Command } from 'commander'
import { COMMAND_MODULES, modulesFor, type CommandModule } from './commands/catalog.js'
import { addListedCommands, TOP_LEVEL_COMMANDS } from './commands/top-level.js'
import chalk from 'chalk'
import { colors, icons } from './ui/output.js'
import { setQuietMode } from './ui/spinner.js'
import { CliError, handleError } from './utils/errors.js'
import { EXIT_FAILURE, markFailed } from './utils/exit-status.js'
import { listContexts, contextExists } from './config/contexts.js'
import pkg from '../package.json' with { type: 'json' }

const VERSION = pkg.version

const LOGO = `
${chalk.cyan('╔════════════════════════════════════════╗')}
${chalk.cyan('║')}  ${chalk.bold.white('⚡ TEMPS CLI')}                          ${chalk.cyan('║')}
${chalk.cyan('║')}  ${chalk.gray('Deployment Platform for Modern Apps')}   ${chalk.cyan('║')}
${chalk.cyan('╚════════════════════════════════════════╝')}
`

/** `temps` with its global options and no commands. */
function createRoot(): Command {
  const program = new Command()

  program
    .name('temps')
    .description('CLI for Temps deployment platform')
    .version(VERSION, '-V, --version', 'Display version number')
    .option('--no-color', 'Disable colored output')
    .option('--debug', 'Enable debug output')
    .option(
      '--target-context <name>',
      'Target this context for this command only, without changing the ' +
        'active context (see `temps context list`). Prefer this over ' +
        '`temps context use` / relying on `login`\'s side effect of ' +
        'flipping which context is active — that shared, mutable state is ' +
        'easy to drift out from under you (e.g. across scripts, shells, or ' +
        'agent sessions) and a command then silently runs against the ' +
        'wrong server. Equivalent to setting TEMPS_CONTEXT for just this ' +
        'invocation. Named distinctly from `login`/`logout`\'s own ' +
        '`--context <name>` (which names a context to save/remove, not ' +
        'target) so the two never collide when both could apply to the ' +
        'same invocation.'
    )
    .hook('preAction', async (thisCommand, actionCommand) => {
      const opts = thisCommand.opts()
      if (opts.debug) {
        process.env.DEBUG = '1'
      }
      if (opts.noColor) {
        chalk.level = 0
      }
      if (opts.targetContext) {
        // Validate eagerly and exit rather than letting an unrecognized name
        // silently fall through to whatever the legacy single-instance
        // store (or on-disk `isActive` flag) happens to point at — that
        // silent fallback is exactly the failure mode this flag exists to
        // prevent. A typo in --target-context must be loud, not quietly wrong.
        const contexts = await listContexts()
        if (!contextExists(opts.targetContext, contexts)) {
          const names = contexts.map((c) => c.name).join(', ') || '(none configured)'
          process.stderr.write(
            `Error: --target-context "${opts.targetContext}" does not match any configured context.\n` +
              `Available: ${names}\n` +
              `Run \`temps context list\` to see all contexts, or \`temps login <url>\` to add this one.\n`
          )
          // Hard exit — a preAction hook returning doesn't stop the action
          // handler from still running afterward, and letting an invalid
          // --target-context silently continue (e.g. falling back to the
          // legacy single-instance store) is exactly the failure mode this
          // flag exists to prevent.
          process.exit(1)
        }
        process.env.TEMPS_CONTEXT = opts.targetContext
      }
      // Any leaf command invoked with --json should render machine-readable
      // output only: suppress spinners and other terminal chrome so callers
      // can pipe stdout to `jq` or parse it directly.
      if (actionCommand?.opts().json) {
        setQuietMode(true)
      }
      if (actionCommand) {
        // Loaded here, before the command starts, so that help and --version do
        // not load the API client it needs.
        const { announceCommandMaturity } = await import('./lib/feature-maturity.js')
        await announceCommandMaturity(actionCommand, thisCommand)
      }
    })

  // Custom help
  program.addHelpText('beforeAll', LOGO)

  program.addHelpText(
    'after',
    `
${colors.bold('Quick Start:')}
  ${colors.muted('$')} temps login                    ${colors.muted('# Authenticate with Temps')}
  ${colors.muted('$')} temps init                     ${colors.muted('# Initialize project in current directory')}
  ${colors.muted('$')} temps up                       ${colors.muted('# Deploy from current directory')}
  ${colors.muted('$')} temps status                   ${colors.muted('# View project status')}

${colors.bold('Common Commands:')}
  ${colors.muted('$')} temps link my-app              ${colors.muted('# Link directory to a project')}
  ${colors.muted('$')} temps open                     ${colors.muted('# Open project URL in browser')}
  ${colors.muted('$')} temps rollback                 ${colors.muted('# Rollback to previous deployment')}
  ${colors.muted('$')} temps env:pull                 ${colors.muted('# Pull env vars to .env file')}
  ${colors.muted('$')} temps env:push                 ${colors.muted('# Push .env file to project')}
  ${colors.muted('$')} temps cloud login               ${colors.muted('# Connect to Temps Cloud')}
  ${colors.muted('$')} temps instances list            ${colors.muted('# Manage server instances')}

${colors.bold('Documentation:')}
  ${colors.primary('https://temps.dev/docs')}

${colors.bold('Support:')}
  ${colors.primary('https://github.com/kfs/temps/issues')}
`
  )

  return program
}

async function loadModules(modules: readonly CommandModule[]): Promise<Command> {
  let register: Array<(program: Command) => void>
  try {
    register = await Promise.all(modules.map((module) => module.load()))
  } catch (error) {
    // The entry file of one version looking for the files of another.
    if (error instanceof Error && (error as NodeJS.ErrnoException).code === 'ERR_MODULE_NOT_FOUND') {
      throw new CliError(
        'Some files of the Temps CLI are missing. If it was being updated while this command started, run the command again; otherwise install it again.\n' +
          error.message,
      )
    }
    throw error
  }
  const program = createRoot()
  // In the order of the catalog, whichever module loaded first.
  for (const add of register) add(program)
  return program
}

/** The whole CLI, with every command. */
export function createProgram(): Promise<Command> {
  return loadModules(COMMAND_MODULES)
}

/**
 * The CLI with only the top-level command that `args` (without the executable
 * and the script) name, which answers exactly as the whole CLI would. Without
 * one, or with a name that does not exist, all there is to print is the list of
 * commands or the nearest name, which needs none of them loaded.
 */
export async function loadProgram(args: string[]): Promise<Command> {
  // Commander finds the command with this same call, so global options before
  // the name are skipped as it does. --version prints and exits here.
  const { operands } = createRoot().parseOptions(args)
  const name = operands[0] === 'help' ? operands[1] : operands[0]
  const modules = name === undefined ? [] : modulesFor(name)
  if (modules.length > 0) return loadModules(modules)
  if (!TOP_LEVEL_COMMANDS) return createProgram()
  const program = createRoot()
  addListedCommands(program, TOP_LEVEL_COMMANDS)
  return program
}

/** Printed when the process is about to exit while the command is still running. */
export const UNFINISHED_COMMAND_MESSAGE =
  'The command stopped before it finished: it was waiting for something that can no longer arrive ' +
  '(for example an answer to a prompt, with no interactive terminal on stdin). ' +
  'Pass the flags it asks for (and --yes where supported) to run it unattended.'

/**
 * Run the CLI. The exit status is decided here for every command (see
 * `utils/exit-status.ts`): an error thrown by an action is reported and exits
 * non-zero through `handleError`, a failure the action printed and returned
 * from has already set `process.exitCode`, and an action whose promise can
 * never settle — the event loop emptied while it was still waiting, which is
 * what an unanswerable prompt does under Bun — exits 1 instead of 0.
 */
export async function run(argv: string[] = process.argv, program?: Command): Promise<void> {
  let finished = false
  const onBeforeExit = (): void => {
    process.removeListener('beforeExit', onBeforeExit)
    if (finished) return
    console.error(`\n${icons.error} ${colors.error(UNFINISHED_COMMAND_MESSAGE)}`)
    markFailed(EXIT_FAILURE)
  }
  process.on('beforeExit', onBeforeExit)

  try {
    const cli = program ?? (await loadProgram(argv.slice(2)))
    await cli.parseAsync(argv)
  } catch (error) {
    handleError(error)
  } finally {
    finished = true
    process.removeListener('beforeExit', onBeforeExit)
  }
}
