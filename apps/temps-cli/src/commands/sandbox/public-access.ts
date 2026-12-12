// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// `temps sandbox public-access <id>`: show or change which ports and paths of
// a sandbox's previews skip the preview wall, for callers that carry no
// cookie and cannot sign in. Every path no rule names follows preview access.
import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { client, getErrorMessage, setupClient } from '../../lib/api-client.js'
import {
  sandboxGetPublicAccess,
  sandboxRemovePublicPortRule,
  sandboxReplacePublicAccess,
  sandboxSetPublicPortRule,
} from '../../api/sdk.gen.js'
import type { PublicAccessResponse } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { colors, header, icons, info, json, keyValue, newline, success } from '../../ui/output.js'
import { describePreviewAccess } from './access.js'

/** Who can open every path no rule names, as a clause for a status line. */
export function fallbackClause(res: Pick<PublicAccessResponse, 'preview_access' | 'preview_allowed_cidrs'>): string {
  return `every path follows preview access (${describePreviewAccess(res.preview_access, res.preview_allowed_cidrs)})`
}

export interface PublicAccessFlags {
  port?: string
  path?: string[]
  remove?: string
  clear?: boolean
}

interface PublicAccessOptions extends PublicAccessFlags {
  json?: boolean
}

/** What the flags ask for: exactly one request. */
export type PublicAccessIntent =
  | { kind: 'show' }
  | { kind: 'set'; port: number; paths: string[] | null }
  | { kind: 'remove'; port: number }
  | { kind: 'clear' }

function parsePort(flag: string, value: string): number {
  const port = Number(value.trim())
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`Invalid ${flag} '${value}': expected a port 1-65535`)
  }
  return port
}

/**
 * Turn the flags into one request. `--port` alone opens the whole port;
 * `--port` with `--path` opens only those paths. `--remove` and `--clear`
 * are exclusive with it and with each other. Path syntax is validated by
 * the server, which owns the rules and names the offending value.
 */
export function parsePublicAccessFlags(flags: PublicAccessFlags): PublicAccessIntent {
  const paths = (flags.path ?? []).map((value) => value.trim())
  const intents = [flags.port !== undefined, flags.remove !== undefined, flags.clear === true].filter(Boolean).length
  if (intents > 1) {
    throw new Error('--port, --remove and --clear are mutually exclusive')
  }
  if (paths.length > 0 && flags.port === undefined) {
    throw new Error('--path needs --port: name the port whose paths become public')
  }
  if (paths.some((value) => value.length === 0)) {
    throw new Error('--path cannot be empty; leave --path out to make the whole port public')
  }
  if (flags.port !== undefined) {
    return { kind: 'set', port: parsePort('--port', flags.port), paths: paths.length > 0 ? paths : null }
  }
  if (flags.remove !== undefined) {
    return { kind: 'remove', port: parsePort('--remove', flags.remove) }
  }
  if (flags.clear) return { kind: 'clear' }
  return { kind: 'show' }
}

export function registerSandboxPublicAccessCommand(sandbox: Command): void {
  sandbox
    .command('public-access <id>')
    .description(
      'Show or set which ports and paths of the previews anyone may open without signing in. Every other path follows preview access, and the IP allow-list still applies',
    )
    .option('--port <n>', 'Make this port public: the whole port, or only the --path entries')
    .option(
      '--path <path>',
      "Only this path on --port is public: exact ('/api/hook') or a prefix ('/api/events/*'). Repeatable; replaces the port's paths",
      (val: string, prev: string[]) => (prev ? [...prev, val] : [val]),
    )
    .option('--remove <n>', "Remove this port's rule; its paths follow preview access again")
    .option('--clear', 'Remove every rule; every path follows preview access again')
    .option('--json', 'Output as JSON')
    .action(publicAccessAction)
}

async function publicAccessAction(id: string, options: PublicAccessOptions): Promise<void> {
  const intent = parsePublicAccessFlags(options)
  await requireAuth()
  await setupClient()

  const result = await withSpinner(intent.kind === 'show' ? 'Fetching public access...' : 'Updating public access...', async () => {
    const { data, error } = await sendIntent(id, intent)
    if (error || !data) {
      throw new Error(`Sandbox ${id}: ${getErrorMessage(error)}`)
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }
  if (intent.kind === 'set') success(`Port ${intent.port} of ${colors.primary(result.id)} is now public`)
  if (intent.kind === 'remove') {
    success(`Removed the rule for port ${intent.port} of ${colors.primary(result.id)}; its paths follow preview access again`)
  }
  if (intent.kind === 'clear') success(`Removed every public-access rule of ${colors.primary(result.id)}`)
  printPublicAccess(result)
}

function sendIntent(id: string, intent: PublicAccessIntent) {
  switch (intent.kind) {
    case 'show':
      return sandboxGetPublicAccess({ client, path: { id } })
    case 'set':
      return sandboxSetPublicPortRule({ client, path: { id }, body: { port: intent.port, paths: intent.paths } })
    case 'remove':
      return sandboxRemovePublicPortRule({ client, path: { id, port: intent.port } })
    case 'clear':
      return sandboxReplacePublicAccess({ client, path: { id }, body: { rules: [] } })
  }
}

function printPublicAccess(res: PublicAccessResponse): void {
  newline()
  header(`${icons.info} ${res.id}`)
  keyValue('Every other path', describePreviewAccess(res.preview_access, res.preview_allowed_cidrs))
  if (res.declared_ports.length > 0) keyValue('Declared ports', res.declared_ports.join(', '))
  if (res.rules.length === 0) {
    info(`No public-access rules: ${fallbackClause(res)}. Add one with --port <n>, or only some paths with --port <n> --path <path>`)
    newline()
    return
  }
  for (const rule of res.rules) {
    newline()
    keyValue(`Port ${rule.port}`, rule.whole_port ? 'whole port' : `${rule.paths?.length ?? 0} path(s)`)
    for (const url of rule.public_urls) console.log(`  ${url}`)
  }
  if (res.preview_allowed_cidrs.length > 0) {
    newline()
    info(`Only clients in ${res.preview_allowed_cidrs.join(', ')} can reach these addresses`)
  }
  newline()
}
