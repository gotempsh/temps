// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** How a change made on the server host is named in the Actor column. */
export const HOST_ACTOR_LABEL = 'Server host'

/**
 * The command that made a change, for a record written on the server host
 * (`temps setup`, `temps reset-admin-password`). Such a record has no user:
 * whoever ran the command proved access to the machine, not an account.
 *
 * The payload is `HostCommandActor` in `crates/temps-core/src/host_actor.rs`.
 */
export function hostAuditActor(
  data?: Record<string, unknown>
): { command: string } | null {
  const actor = data?.actor
  if (!actor || typeof actor !== 'object' || Array.isArray(actor)) return null
  const value = actor as Record<string, unknown>
  if (value.kind !== 'host_command' || typeof value.command !== 'string')
    return null
  return { command: value.command }
}

function text(
  data: Record<string, unknown> | undefined,
  key: string
): string | undefined {
  const value = data?.[key]
  return typeof value === 'string' && value !== '' ? value : undefined
}

function quoted(value: string | undefined): string {
  return value ? ` "${value}"` : ''
}

/**
 * Operations the server host's commands record. Most are also recorded for a
 * signed-in user, with the same field names, so nothing here says who did it.
 */
export function describeHostOperation(
  operation: string,
  data?: Record<string, unknown>
): string | undefined {
  const domain = quoted(text(data, 'domain'))
  switch (operation) {
    case 'ADMIN_MFA_RESET': {
      const username = text(data, 'username') ?? 'a user'
      return data?.had_mfa === false
        ? `Reset multi-factor authentication of ${username} (none was set up)`
        : `Removed multi-factor authentication from ${username}`
    }
    case 'API_KEY_CREATED':
      return `Created API key${quoted(text(data, 'api_key_name'))}`
    case 'DNS_PROVIDER_CREATED':
      return `Added DNS provider${quoted(text(data, 'provider_name'))}`
    case 'GIT_PROVIDER_CREATED':
      return `Added Git provider${quoted(text(data, 'provider_name'))}`
    case 'GIT_CONNECTION_CREATED':
      return `Connected Git account${quoted(text(data, 'account_name'))}`
    case 'GIT_CONNECTION_OWNER_CHANGED':
      return `Changed the owner of Git account${quoted(text(data, 'account_name'))}`
    case 'DOMAIN_CERTIFICATE_IMPORTED':
      return data?.replaced === true
        ? `Replaced the certificate of${domain || ' a domain'}`
        : `Imported a certificate for${domain || ' a domain'}`
    case 'CLUSTER_COMPUTE_POOL_CHANGED': {
      const from = text(data, 'from')
      const to = text(data, 'to')
      return `Changed the cluster compute pool${from && to ? ` from ${from} to ${to}` : ''}`
    }
    case 'WIREGUARD_MESH_ENABLED':
      return 'Enabled the WireGuard mesh'
    case 'CONTROL_PLANE_NETWORK_CONFIGURED':
      return data?.overlay_ready === false
        ? 'Saved the control plane network addresses, but setup did not finish'
        : 'Configured the control plane for multi-node networking'
    case 'CONTROL_PLANE_RESTORE_RUN':
      return `${data?.status === 'failed' ? 'Failed to restore' : 'Restored'} the control plane from backup${quoted(text(data, 'backup_id'))}`
    case 'STATELESS_CONTROL_PLANE_BOUND':
      return 'Bound the database to a stateless control plane'
    default:
      return undefined
  }
}
