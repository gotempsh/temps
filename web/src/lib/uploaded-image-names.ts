// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  KeptImageName,
  ServerImageNamesResponse,
} from '@/api/client/types.gen'

/** Where the names are listed, on the Server page. */
export const UPLOADED_IMAGE_NAMES_ANCHOR = 'uploaded-image-names'

/** The servers where there is something to tell: names, or a failed look. */
export function serversToShow(
  servers: ServerImageNamesResponse[] | undefined
): ServerImageNamesResponse[] {
  return (servers ?? []).filter(
    (server) =>
      server.removed_count > 0 || server.kept_count > 0 || server.last_error
  )
}

export function nameTotals(servers: ServerImageNamesResponse[] | undefined) {
  const list = servers ?? []
  return {
    removed: list.reduce((sum, server) => sum + server.removed_count, 0),
    kept: list.reduce((sum, server) => sum + server.kept_count, 0),
  }
}

export function serverLabel(server: ServerImageNamesResponse): string {
  return server.node_name ?? 'Control plane'
}

export function countNames(count: number): string {
  return `${count} ${count === 1 ? 'name' : 'names'}`
}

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
