#!/usr/bin/env bun
// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * CLI Documentation Generator
 *
 * Generates markdown/mdx documentation for all temps CLI commands.
 *
 * Usage:
 *   bun run scripts/generate-docs.ts > docs/CLI.md
 *   bun run scripts/generate-docs.ts --output docs/CLI.md
 *   bun run scripts/generate-docs.ts --format markdown
 *   bun run scripts/generate-docs.ts --format mdx
 *   bun run scripts/generate-docs.ts --format json
 */

import type { Command } from 'commander'
import { createProgram } from '../src/cli.js'
import { inputNeed } from '../src/lib/endpoint.js'
import { escapeForMarkdown, escapeForMdx } from '../src/lib/mdx-escape.js'

interface CommandInfo {
  name: string
  description: string
  aliases: string[]
  options: OptionInfo[]
  subcommands: CommandInfo[]
  arguments: string
  usage?: string
}

interface OptionInfo {
  flags: string
  description: string
  defaultValue?: string
  /** The flag itself must be passed. */
  required: boolean
  /** The command needs this value, and takes it from this flag or another input. */
  valueNeeded: boolean
}

interface DocsFormat {
  format: 'markdown' | 'mdx' | 'json'
  output?: string
}

function parseArgs(): DocsFormat {
  const args = process.argv.slice(2)
  const result: DocsFormat = { format: 'markdown' }

  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--format' && args[i + 1]) {
      result.format = args[i + 1] as 'markdown' | 'mdx' | 'json'
      i++
    } else if (args[i] === '--output' && args[i + 1]) {
      result.output = args[i + 1]
      i++
    }
  }

  return result
}

// Hidden commands (not implemented yet, or removed) stay out of the reference
// for the same reason they stay out of `--help`.
function isDocumented(cmd: Command): boolean {
  return !(cmd as Command & { _hidden?: boolean })._hidden
}

export function extractCommandInfo(cmd: Command, parentName = ''): CommandInfo {
  const name = parentName ? `${parentName} ${cmd.name()}` : cmd.name()
  const aliases = cmd.aliases()

  const options: OptionInfo[] = cmd.options.map((opt) => ({
    flags: opt.flags,
    description: opt.description || '',
    defaultValue:
      opt.defaultValue !== undefined ? String(opt.defaultValue) : undefined,
    // A required argument applies only when its option is supplied. Commander
    // records whether the flag itself must be present separately.
    // An endpoint command checks its own flags, to name every missing one at
    // once, so it says itself which of them it needs.
    required: opt.mandatory === true || inputNeed(opt) === 'flag',
    valueNeeded: opt.mandatory !== true && inputNeed(opt) === 'value',
  }))

  const subcommands: CommandInfo[] = cmd.commands
    .filter(isDocumented)
    .map((sub: Command) => extractCommandInfo(sub, name))

  return {
    name,
    description: cmd.description() || '',
    aliases,
    options,
    subcommands,
    arguments: cmd.registeredArguments.map((arg) => {
      const name = `${arg.name()}${arg.variadic ? '...' : ''}`
      return arg.required ? `<${name}>` : `[${name}]`
    }).join(' '),
    usage: cmd.usage(),
  }
}

export { escapeForMdx }

export function generateMarkdown(
  commands: CommandInfo[],
  level = 2,
  format: 'markdown' | 'mdx' = 'markdown'
): string {
  let md = ''
  const prose = (text: string) => (format === 'mdx' ? escapeForMdx(text) : escapeForMarkdown(text))

  for (const cmd of commands) {
    const heading = '#'.repeat(level)
    const aliasText =
      cmd.aliases.length > 0 ? ` (alias: \`${cmd.aliases.join('`, `')}\`)` : ''

    md += `${heading} \`${cmd.name}${cmd.arguments ? ` ${cmd.arguments}` : ''}\`${aliasText}\n\n`

    if (cmd.description) {
      md += `${prose(cmd.description)}\n\n`
    }

    if (cmd.options.length > 0) {
      md += '**Options:**\n\n'
      md += '| Flag | Description | Default | Required |\n'
      md += '|------|-------------|---------|----------|\n'

      for (const opt of cmd.options) {
        const defaultVal =
          opt.defaultValue !== undefined ? `\`${opt.defaultValue}\`` : '-'
        const required = opt.required ? 'Yes' : opt.valueNeeded ? 'Value needed' : 'No'
        const escapedDesc = prose(opt.description.replace(/\|/g, '\\|'))
        md += `| \`${opt.flags.replace(/\|/g, '\\|')}\` | ${escapedDesc} | ${defaultVal} | ${required} |\n`
      }
      md += '\n'
    }

    if (cmd.subcommands.length > 0) {
      md += '**Subcommands:**\n\n'
      for (const sub of cmd.subcommands) {
        const subAliases =
          sub.aliases.length > 0 ? ` (\`${sub.aliases.join('`, `')}\`)` : ''
      md += `- \`${sub.name.split(' ').pop()}\`${subAliases}${sub.description ? ` - ${prose(sub.description)}` : ''}\n`
      }
      md += '\n'

      // Generate detailed docs for subcommands
      md += generateMarkdown(cmd.subcommands, level + 1, format)
    }
  }

  return md
}

function generateHeader(format: 'markdown' | 'mdx' = 'markdown'): string {
  const date = new Date().toISOString().split('T')[0]

  const mdxMetadata = `export const metadata = {
  title: 'CLI Reference',
  description: 'Complete reference for the Temps CLI - all commands, options, and usage examples.',
}

`

  return `${format === 'mdx' ? mdxMetadata : ''}# Temps CLI Reference

> Auto-generated documentation for the Temps CLI.
>
> Generated on: ${date}

## Installation

\`\`\`bash
bunx @temps-sdk/cli [command]
\`\`\`

## Authentication

Before using most commands, you need to authenticate:

\`\`\`bash
# Login with API key
bunx @temps-sdk/cli login

# Or configure with wizard
bunx @temps-sdk/cli configure
\`\`\`

## Global Options

| Flag | Description |
|------|-------------|
| \`-v, --version\` | Display version number |
| \`--no-color\` | Disable colored output |
| \`--debug\` | Enable debug output |
| \`-h, --help\` | Display help for command |

## Commands

In the option tables, the **Required** column says:

- **Yes**: the flag must be passed.
- **Value needed**: the command needs this value, from this flag or from another input the command accepts for it. A secret has one flag that reads stdin and one that reads a file: pass only one. Where the command has \`--from-file\` or \`--set\`, they can give a request field too.
- **No**: the flag is optional.

`
}

function generateFooter(): string {
  return `
---

## Examples

### Basic Workflow

\`\`\`bash
# Login to Temps
bunx @temps-sdk/cli login

# Create a new project
bunx @temps-sdk/cli projects create --name my-app

# Deploy to production
bunx @temps-sdk/cli deploy --project my-app --environment production

# View deployment logs
bunx @temps-sdk/cli logs --project my-app --follow

# Stream runtime container logs
bunx @temps-sdk/cli runtime-logs --project my-app

# List containers
bunx @temps-sdk/cli containers list --project-id 1 --environment-id 1
\`\`\`

### Managing Environments

\`\`\`bash
# List environments
bunx @temps-sdk/cli environments list --project my-app

# Set environment variables
bunx @temps-sdk/cli environments vars set --project my-app --key DATABASE_URL --value "postgres://..."

# View environment variables
bunx @temps-sdk/cli environments vars list --project my-app
\`\`\`

### Managing Domains

\`\`\`bash
# Add a custom domain
bunx @temps-sdk/cli domains add --project my-app --domain app.example.com

# List domains
bunx @temps-sdk/cli domains list --project my-app

# Remove a domain
bunx @temps-sdk/cli domains remove --project my-app --domain app.example.com
\`\`\`

## Environment Variables

The CLI respects the following environment variables:

| Variable | Description |
|----------|-------------|
| \`TEMPS_API_URL\` | API endpoint URL |
| \`TEMPS_API_TOKEN\` | API authentication token |
| \`TEMPS_API_KEY\` | API key (alternative to token) |
| \`NO_COLOR\` | Disable colored output |

## Configuration

Configuration is stored in:
- **Config file**: \`~/.temps/config.json\`
- **Credentials**: Stored securely in \`~/.temps/\` with restricted file permissions

Use \`bunx @temps-sdk/cli configure show\` to view current configuration.

## Support

- Documentation: https://temps.dev/docs
- Issues: https://github.com/kfs/temps/issues
`
}

async function main() {
  const args = parseArgs()

  // The same program the CLI runs, so every registered command is documented
  const program = await createProgram()

  // Extract command information
  const commands: CommandInfo[] = program.commands
    .filter(isDocumented)
    .map((cmd: Command) => extractCommandInfo(cmd))

  let output: string

  if (args.format === 'json') {
    output = JSON.stringify(commands, null, 2)
  } else {
    const format = args.format === 'mdx' ? 'mdx' : 'markdown'
    output = generateHeader(format)
    output += generateMarkdown(commands, 2, format)
    output += generateFooter()
  }

  if (args.output) {
    await Bun.write(args.output, output)
    console.error(`Documentation written to ${args.output}`)
  } else {
    // Awaited: the whole reference is far larger than a pipe's buffer, and
    // console.log leaves what does not fit unwritten when the script ends.
    await Bun.write(Bun.stdout, `${output}\n`)
  }
}

if (import.meta.main) {
  main().catch((error) => {
    console.error(error)
    process.exitCode = 1
  })
}
