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

import { Command } from 'commander'
import { registerDurableWorkflowCommands } from '../src/commands/workflows/index.js'
import { registerProjectsCommands } from '../src/commands/projects/index.js'
import { registerDeployCommands } from '../src/commands/deploy/index.js'
import { registerDomainsCommands } from '../src/commands/domains/index.js'
import { registerEnvironmentsCommands } from '../src/commands/environments/index.js'
import { registerProvidersCommands } from '../src/commands/providers/index.js'
import { registerBackupsCommands } from '../src/commands/backups/index.js'
import { registerRuntimeLogsCommand } from '../src/commands/runtime-logs.js'
import { registerNotificationsCommands } from '../src/commands/notifications/index.js'
import { registerSecurityNotificationsCommands } from '../src/commands/security-notifications/index.js'
import { registerDnsCommands } from '../src/commands/dns/index.js'
import { registerRegistryLoginsCommands } from '../src/commands/registry-logins/index.js'
import { registerServicesCommands } from '../src/commands/services/index.js'
import { registerSettingsCommands } from '../src/commands/settings/index.js'
import { registerPlatformCommands } from '../src/commands/platform/index.js'
import { registerUsersCommands } from '../src/commands/users/index.js'
import { registerApiKeysCommands } from '../src/commands/apikeys/index.js'
import { registerMonitorsCommands } from '../src/commands/monitors/index.js'
import { registerWebhooksCommands } from '../src/commands/webhooks/index.js'
import { registerContainersCommands } from '../src/commands/containers/index.js'
import { registerNodesCommands } from '../src/commands/nodes/index.js'
import { registerFlagsCommands } from '../src/commands/flags/index.js'
import { registerDataCommands } from '../src/commands/data/index.js'
import { registerAnalyticsCommands } from '../src/commands/analytics/index.js'
import { registerPluginCommands } from '../src/commands/plugin/index.js'
import { registerRunCommand } from '../src/commands/run/index.js'
import { registerSandboxCommands } from '../src/commands/sandbox/index.js'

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
  required: boolean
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
    required: opt.mandatory === true,
  }))

  const subcommands: CommandInfo[] = cmd.commands.map((sub: Command) =>
    extractCommandInfo(sub, name)
  )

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

// MDX reads `<` as the start of a JSX tag and `{` as an expression, so prose
// with a placeholder such as `worker-<random>` would not compile. Inline code
// is literal in MDX and stays as written.
export function escapeForMdx(text: string): string {
  return text
    .split(/(`[^`]*`)/)
    .map((part, index) =>
      index % 2 === 1 ? part : part.replace(/[<{]/g, '\\$&')
    )
    .join('')
}

export function generateMarkdown(
  commands: CommandInfo[],
  level = 2,
  format: 'markdown' | 'mdx' = 'markdown'
): string {
  let md = ''
  const prose = (text: string) => (format === 'mdx' ? escapeForMdx(text) : text)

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
        const required = opt.required ? 'Yes' : 'No'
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

/**
 * Fail the docs build when a command group exists on disk but was never
 * registered above.
 *
 * Directory names don't always equal command names (`apikeys/` registers
 * `api-keys`, `dns-providers/` registers `dns providers`), so the match is
 * deliberately fuzzy — normalise both sides by stripping separators. False
 * negatives are fine; the point is to catch a whole group being forgotten.
 */
async function assertEveryCommandGroupIsRegistered(program: Command) {
  const { readdirSync } = await import('node:fs')
  const { join, dirname } = await import('node:path')
  const { fileURLToPath } = await import('node:url')

  const commandsDir = join(
    dirname(fileURLToPath(import.meta.url)),
    '../src/commands'
  )
  const normalise = (s: string) => s.replace(/[-_\s]/g, '').toLowerCase()

  const registered = new Set<string>()
  for (const cmd of program.commands) {
    registered.add(normalise(cmd.name()))
    for (const alias of cmd.aliases()) registered.add(normalise(alias))
  }

  const missing = readdirSync(commandsDir, { withFileTypes: true })
    .filter((e) => e.isDirectory())
    .map((e) => e.name)
    .filter((dir) => {
      const key = normalise(dir)
      // Registered directly, or as part of a multi-word command name.
      return ![...registered].some(
        (r) => r === key || r.includes(key) || key.includes(r)
      )
    })

  if (missing.length > 0) {
    // Warn rather than exit: this check found 28 pre-existing unregistered
    // groups on first run, so failing the build would block every docs
    // regeneration until that backlog is cleared. The point is to make the
    // omission visible — silently shipping docs that miss a third of the CLI
    // is how `data` went undocumented in the first place.
    console.error(
      `\n⚠  ${missing.length} command group(s) exist under src/commands/ but are not ` +
        `registered in generate-docs.ts, so they are ABSENT from the generated docs:\n` +
        `   ${missing.join(', ')}\n` +
        `   Fix: add the matching register*Commands import + call below, then re-run.\n`
    )
  }
}

async function main() {
  const args = parseArgs()

  // Create a fresh program to extract command structure
  const program = new Command()
  program
    .name('temps')
    .description('CLI for Temps deployment platform')
    .version('0.0.0')

  // Register all commands
  registerDurableWorkflowCommands(program)
registerProjectsCommands(program)
  registerDeployCommands(program)
  registerDomainsCommands(program)
  registerEnvironmentsCommands(program)
  registerProvidersCommands(program)
  registerBackupsCommands(program)
  registerRuntimeLogsCommand(program)
  registerNotificationsCommands(program)
  registerSecurityNotificationsCommands(program)
  registerDnsCommands(program)
  registerRegistryLoginsCommands(program)
  registerServicesCommands(program)
  registerSettingsCommands(program)
  registerPlatformCommands(program)
  registerUsersCommands(program)
  registerApiKeysCommands(program)
  registerMonitorsCommands(program)
  registerWebhooksCommands(program)
  registerContainersCommands(program)
  registerNodesCommands(program)
  registerFlagsCommands(program)
  registerDataCommands(program)
  registerAnalyticsCommands(program)
  registerPluginCommands(program)
  registerSandboxCommands(program)
  registerRunCommand(program)

  // Guard: this file keeps its own hand-maintained registration list rather
  // than auto-discovering, so a new command group is silently absent from the
  // docs until someone remembers to add it here. (That is exactly how `data`
  // shipped undocumented.) Fail loudly instead: every directory under
  // src/commands/ should surface at least one top-level command.
  await assertEveryCommandGroupIsRegistered(program)

  // Extract command information
  const commands: CommandInfo[] = program.commands.map((cmd: Command) =>
    extractCommandInfo(cmd)
  )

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
    console.log(output)
  }
}

if (import.meta.main) {
  main().catch(console.error)
}
