// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What `temps --help` and the suggestions for a mistyped command need to know
 * about each top-level command, so that they can be printed without loading any.
 */

import { Argument, Command } from 'commander'

export interface TopLevelCommand {
  name: string
  aliases: string[]
  description: string
  hidden: boolean
  /** Whether the list shows `[options]` after the name. */
  options: boolean
  /** Positional arguments as Commander declares them: `<name>`, `[path...]`. */
  arguments: string[]
}

/**
 * The list, in the published CLI: `scripts/bundle.ts` fills it in from the
 * commands it bundles. From source it is `null`, and the commands are loaded.
 */
export const TOP_LEVEL_COMMANDS: readonly TopLevelCommand[] | null = null

/** What the list says about the commands of `program`. */
export function describeTopLevel(program: Command): TopLevelCommand[] {
  return program.commands.map((command) => ({
    name: command.name(),
    aliases: command.aliases(),
    description: command.summary() || command.description(),
    hidden: (command as Command & { _hidden?: boolean })._hidden === true,
    options: command.options.length > 0,
    arguments: command.registeredArguments.map((arg) => {
      const name = `${arg.name()}${arg.variadic ? '...' : ''}`
      return arg.required ? `<${name}>` : `[${name}]`
    }),
  }))
}

/** Give `program` commands that are listed like the real ones and do nothing. */
export function addListedCommands(program: Command, commands: readonly TopLevelCommand[]): void {
  for (const listed of commands) {
    const command = new Command(listed.name).aliases(listed.aliases).description(listed.description)
    if (listed.options) command.option('--listed', 'Stands for the options of the command')
    for (const argument of listed.arguments) command.addArgument(new Argument(argument))
    program.addCommand(command, { hidden: listed.hidden })
  }
}
