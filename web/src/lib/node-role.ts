// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Scheduling role of a worker node, read from its `temps.sh/role` label.
 *
 * Mirrors `NODE_ROLE_LABEL` and `NODE_ROLES` in
 * `crates/temps-core/src/node_labels.rs`. The nodes API
 * already returns every label, so the console derives the role instead of
 * the server shipping a second copy of the same fact.
 */
export const NODE_ROLE_LABEL = 'temps.sh/role'

export type NodeSchedulingRole = 'builder' | 'dedicated' | 'edge'

/** The node's scheduling role, or `null` for an ordinary worker. */
export function nodeSchedulingRole(labels: unknown): NodeSchedulingRole | null {
  if (!labels || typeof labels !== 'object' || Array.isArray(labels)) {
    return null
  }
  const role = (labels as Record<string, unknown>)[NODE_ROLE_LABEL]
  return role === 'builder' || role === 'dedicated' || role === 'edge'
    ? role
    : null
}

export const NODE_ROLE_BADGE: Record<
  NodeSchedulingRole,
  { label: string; description: string }
> = {
  builder: {
    label: 'Builder',
    description:
      'Build-only node (temps.sh/role=builder): builds images and never hosts application replicas.',
  },
  dedicated: {
    label: 'Dedicated',
    description:
      'Dedicated node (temps.sh/role=dedicated): only runs environments that pin it in Target nodes. Unpinned deployments, label selectors and automatic sandbox placement skip it.',
  },
  edge: {
    label: 'Edge',
    description:
      "Edge node (temps.sh/role=edge): takes visitors' traffic near them, caches what apps mark cacheable and forwards the rest to the worker running the app. Never hosts applications, builds or sandboxes.",
  },
}

/**
 * Help text for the environment's Target nodes picker. Says what an empty
 * selection means given the nodes that are actually there, so an operator
 * with a dedicated node learns it will not be used unless it is ticked.
 */
export function targetNodesHint(
  nodes: ReadonlyArray<{ labels: unknown }>
): string {
  const hasDedicated = nodes.some(
    (node) => nodeSchedulingRole(node.labels) === 'dedicated'
  )
  if (!hasDedicated) {
    return 'Restrict deployments to specific nodes. Leave empty to use all active nodes.'
  }
  return 'Restrict deployments to specific nodes. Leave empty to use all active nodes except dedicated ones: a dedicated node only runs environments that select it here, and label selectors never match it.'
}

/**
 * The command, run on the worker, that changes its role (ADR-091); the
 * console approves the change once the worker asks for it (ADR-124). A dedicated
 * or builder node is shown how to go back to an ordinary worker; any other
 * node how to become dedicated.
 */
export function nodeRoleChangeCommand(labels: unknown): string {
  return nodeSchedulingRole(labels)
    ? `temps agent labels unset ${NODE_ROLE_LABEL}`
    : `temps agent labels set ${NODE_ROLE_LABEL}=dedicated`
}

/** The facts about a node that decide where roles run. */
export type TopologyRoleFacts = {
  id: number
  role: string
  status: string
  labels: unknown
  public_ingress_enabled: boolean
  /** Set while the scheduler passes the node over, such as on a full disk. */
  placement_block?: { code: string } | null
  /** Builds wait for a worker until it has reported this. */
  architecture?: string | null
}

/**
 * The facts the topology status counts for every node, as one string, so
 * the status is re-read only when one of them changes.
 */
export function topologyRoleSignature(
  nodes: ReadonlyArray<TopologyRoleFacts>
): string {
  return nodes
    .map(
      (node) =>
        `${node.id}:${node.role}:${node.status}:${nodeSchedulingRole(node.labels) ?? ''}:${node.public_ingress_enabled}:${node.placement_block?.code ?? ''}:${node.architecture ?? ''}`
    )
    .sort()
    .join('|')
}
