// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { nodeTransportStatusGet, updateSettings } from '@/api/client'
import type {
  NodeTransportCheck,
  NodeTransportStatus,
} from '@/api/client/types.gen'

export type { NodeTransportCheck, NodeTransportStatus }

export const nodeTransportQueryKey = ['nodes', 'transport'] as const

/** Which of the two node transport checks a change is for. */
export type NodeTransportCheckName = 'mtls' | 'shared_join_token'

export async function getNodeTransport(): Promise<NodeTransportStatus> {
  const { data } = await nodeTransportStatusGet({ throwOnError: true })
  return data
}

/**
 * The settings change that puts a check in its hardened state. Only the one
 * field is sent: the settings endpoint keeps every field it is not given.
 */
export function hardeningChange(
  name: NodeTransportCheckName,
  check: Pick<NodeTransportCheck, 'hardened_value'>
): { multi_node: Record<string, boolean> } {
  return {
    multi_node:
      name === 'mtls'
        ? { require_mtls: check.hardened_value }
        : { legacy_shared_token_enabled: check.hardened_value },
  }
}

/** Sets the check's setting to its hardened value. */
export async function hardenNodeTransport(
  name: NodeTransportCheckName,
  check: Pick<NodeTransportCheck, 'hardened_value'>
): Promise<void> {
  await updateSettings({
    body: hardeningChange(name, check),
    throwOnError: true,
  })
}

/**
 * Whether changing the setting is what closes the check, and is safe to do
 * now. Mutual TLS can be required and still not be in place: a node that
 * joined before it has to join again, and no setting does that for it. And
 * requiring it while a node is still reached without a certificate is what
 * the setting warns against, so it is offered only once every node is on
 * mutual TLS.
 */
export function settingClosesCheck(
  name: NodeTransportCheckName,
  status: NodeTransportStatus
): boolean {
  const check = status[name]
  if (check.configured || check.value === check.hardened_value) return false
  return name !== 'mtls' || nodesWithoutMtls(status).length === 0
}

/** Nodes the control plane still reaches without mutual TLS. */
export function nodesWithoutMtls(status: NodeTransportStatus): string[] {
  return status.nodes.filter((node) => !node.mtls).map((node) => node.name)
}

/**
 * Whether registration still accepts the shared join token. `true` while the
 * status is unknown (not loaded, or not readable): the join steps are then
 * shown as before rather than hidden on a guess.
 */
export function sharedJoinTokenAccepted(
  status: NodeTransportStatus | undefined
): boolean {
  return status?.shared_join_token.value !== false
}
