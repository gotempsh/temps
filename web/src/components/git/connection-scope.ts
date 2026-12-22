// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ConnectionResponse } from '@/api/client/types.gen'

/** The fields of a connection the scope helpers read. */
export type ScopedConnection = Pick<
  ConnectionResponse,
  'scope' | 'access' | 'owner_name' | 'installation_id' | 'user_id'
>

/** Who may use a connection, as the console names it. */
export function scopeLabel(scope: ConnectionResponse['scope']): string {
  return scope === 'team' ? 'Everyone' : 'Only its owner'
}

/** A GitHub App installation, as opposed to a token or an OAuth grant. */
export function isAppInstallation(
  connection: Pick<ConnectionResponse, 'installation_id'>
): boolean {
  return !!connection.installation_id?.trim()
}

/**
 * What sharing `connection` means, when it hands teammates someone's own
 * credential. `null` for a GitHub App installation: it is the organisation's,
 * and teammates get a token for one repository at a time.
 */
export function sharingWarning(connection: ScopedConnection): string | null {
  if (isAppInstallation(connection)) return null
  const owner = connection.owner_name?.trim()
  const whose = owner ? `${owner}'s` : 'this'
  return `Everyone on this Temps will create projects, copy repositories and push commits with ${whose} token, with everything that token can reach. Take it back to personal at any time.`
}

/**
 * The warning to show on a project that deploys through someone else's
 * personal connection, which the viewer could not attach themselves. `null`
 * when the viewer may use the connection, or it is not personal.
 */
export function projectConnectionFlag(
  connection: ScopedConnection | undefined,
  viewerId?: number
): string | null {
  if (!connection || connection.access.read) return null
  if (connection.scope !== 'personal') return null
  // The viewer's own connection, refused only for a missing permission.
  if (viewerId !== undefined && connection.user_id === viewerId) return null
  const owner = connection.owner_name?.trim()
  const credential = isAppInstallation(connection) ? 'connection' : 'token'
  const switchHint = 'or switch the project to a connection of yours.'
  return owner
    ? `Deploys with ${owner}'s ${credential}. Ask ${owner} to share it, ${switchHint}`
    : `Deploys with another person's ${credential}. Ask its owner to share it, ${switchHint}`
}

/** Which scope changes the viewer may make, mirroring the server's rule. */
export function scopeChanges(
  connection: ScopedConnection,
  viewer: { userId: number | undefined; isAdmin: boolean; canWrite: boolean }
): { canShare: boolean; canMakePersonal: boolean } {
  const isOwner =
    viewer.userId !== undefined && connection.user_id === viewer.userId
  return {
    canShare: viewer.canWrite && isOwner && connection.scope === 'personal',
    // Nobody owns an app installed from its provider (it is stored under the
    // internal user 0): personal would lock everyone out.
    canMakePersonal:
      viewer.canWrite &&
      connection.scope === 'team' &&
      !!connection.user_id &&
      (isOwner || viewer.isAdmin),
  }
}
