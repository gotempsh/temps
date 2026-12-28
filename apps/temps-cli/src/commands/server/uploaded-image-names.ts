// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { listUploadedImageNames } from '../../api/sdk.gen.js'
import type { KeptImageName, ServerImageNamesResponse } from '../../api/types.gen.js'
import { client } from '../../lib/api-client.js'
import { call, connect, output, parseIntegerFlag, type JsonOption } from '../../lib/command-kit.js'
import { info } from '../../ui/output.js'

/** Why a name stayed, to read after the name. */
export function whyKept({ reason, container }: KeptImageName): string {
  switch (reason) {
    case 'container':
      return container
        ? `the container ${container} was created from it`
        : 'a container was created from it'
    case 'deployment':
      return 'a deployment uses it'
    case 'service':
      return 'a managed service is set to it'
    case 'build':
      return 'Temps built an image under it'
    case 'plugin':
      return 'a plugin provided this image'
    case 'temps':
      return 'Temps itself uses it'
  }
}

function names(count: number): string {
  return `${count} ${count === 1 ? 'name' : 'names'}`
}

/** What was done on one server, line by line. */
export function serverLines(server: ServerImageNamesResponse): string[] {
  const state = server.completed_at
    ? `done ${server.completed_at}`
    : `not finished, tried again later: ${server.last_error ?? 'not looked at yet'}`
  const lines = [`${server.node_name ?? 'Control plane'} (${state})`]
  const list = (verb: string, count: number, entries: string[]) => {
    if (count === 0) return
    lines.push(`  ${verb} ${names(count)}`, ...entries.map((entry) => `    ${entry}`))
    if (count > entries.length) {
      lines.push(`    ${names(count - entries.length)} more in the server log`)
    }
  }
  list(
    'Removed',
    server.removed_count,
    server.removed.map(({ name, image_id }) => `${name}  ${image_id}`),
  )
  list(
    'Kept',
    server.kept_count,
    server.kept.map((kept) => `${kept.name}: ${whyKept(kept)}`),
  )
  return lines
}

export function registerUploadedImageNamesCommand(server: Command): void {
  server
    .command('uploaded-image-names')
    .description('Names Temps removed from uploaded images after an upgrade or kept, per server (instance administrators)')
    .option('--node <id>', 'Only this server (0 = control plane)')
    .option('--json', 'Output in JSON format')
    .action(async (options: JsonOption & { node?: string }) => {
      const query = options.node === undefined ? {} : { node_id: parseIntegerFlag(options.node, '--node', 0) }
      await connect()
      const result = await call('Could not read the names of uploaded images', () => listUploadedImageNames({ client, query }))
      if (options.json) {
        output(result, options)
        return
      }
      if (result.servers.length === 0) {
        info(options.node === undefined
          ? 'No server was looked at yet. Temps does it about a minute after the start.'
          : `Server ${options.node} was not looked at yet, or does not exist.`)
        return
      }
      for (const line of result.servers.flatMap(serverLines)) console.log(line)
    })
}
