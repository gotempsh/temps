// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'
import type { PlacementNode, SandboxPlacementResponse } from '@/api/client'

/** Node id the placement API uses for the control plane. */
export const CONTROL_PLANE_NODE_ID = 0

export const sandboxPlacementFormSchema = z.object({
  /** `true` = every node, including nodes added later (`allowed_node_ids: null`). */
  allowAll: z.boolean(),
  /** Explicit allow-list; ignored while `allowAll` is set. */
  selected: z.array(z.number().int().nonnegative()),
})

export type SandboxPlacementFormValues = z.infer<
  typeof sandboxPlacementFormSchema
>

/**
 * Form values for the saved placement. Only ids that still have a checkbox
 * are kept: a removed node must not linger invisibly in the selection and
 * fail the next save.
 */
export function placementFormValues(
  data: SandboxPlacementResponse | undefined
): SandboxPlacementFormValues {
  if (!data) return { allowAll: true, selected: [] }
  const allowed = data.allowed_node_ids ?? null
  const known = data.nodes.map((n) => n.id)
  return {
    allowAll: allowed === null,
    selected: sortedIds((allowed ?? known).filter((id) => known.includes(id))),
  }
}

/** The `allowed_node_ids` member to send: always explicit, `null` = every node. */
export function allowedNodeIdsFromForm(
  values: SandboxPlacementFormValues
): number[] | null {
  return values.allowAll ? null : sortedIds(values.selected)
}

/** Whether saving `values` would change the saved allow-list. */
export function placementFormDirty(
  data: SandboxPlacementResponse | undefined,
  values: SandboxPlacementFormValues
): boolean {
  if (!data) return false
  const saved = data.allowed_node_ids ?? null
  const next = allowedNodeIdsFromForm(values)
  if (saved === null || next === null) return saved !== next
  return sortedIds(saved).join(',') !== next.join(',')
}

/**
 * The control plane would not take new sandboxes, while some other node
 * would. (With nothing selected, nobody can create sandboxes, which has its
 * own message.)
 */
export function placementExcludesControlPlane(
  values: SandboxPlacementFormValues
): boolean {
  return (
    !values.allowAll &&
    values.selected.length > 0 &&
    !values.selected.includes(CONTROL_PLANE_NODE_ID)
  )
}

export function sortedIds(ids: readonly number[]): number[] {
  return [...new Set(ids)].sort((a, b) => a - b)
}

/**
 * What a node holds, by state: "2 running · 13 stopped". Stopped sandboxes
 * keep their files on the node but use no CPU or memory, so they are never
 * counted as running. A server older than this console sends only the
 * total (`live_sandboxes`), which includes stopped sandboxes: it is shown as
 * a total, never as running.
 */
export function sandboxCountLabel(
  node: Pick<
    PlacementNode,
    'running_sandboxes' | 'stopped_sandboxes' | 'hosted_sandboxes'
  > &
    Partial<Pick<PlacementNode, 'live_sandboxes'>>
): string {
  const running = node.running_sandboxes as number | undefined
  const stopped = node.stopped_sandboxes as number | undefined
  if (typeof running !== 'number' || typeof stopped !== 'number')
    return sandboxTotalLabel(node)
  const starting = Math.max(0, node.hosted_sandboxes - running - stopped)
  if (running + stopped + starting === 0) return 'No sandboxes'
  const parts = [`${running} running`]
  if (stopped > 0) parts.push(`${stopped} stopped`)
  if (starting > 0) parts.push(`${starting} starting`)
  return parts.join(' · ')
}

/**
 * How many sandboxes are running on a node, for a node picker: "2 running",
 * or the total ("3 sandboxes") from a server that does not split them.
 */
export function sandboxRunningLabel(
  node: Pick<PlacementNode, 'running_sandboxes' | 'hosted_sandboxes'> &
    Partial<Pick<PlacementNode, 'live_sandboxes'>>
): string {
  const running = node.running_sandboxes as number | undefined
  return typeof running === 'number'
    ? `${running} running`
    : sandboxTotalLabel(node)
}

function sandboxTotalLabel(
  node: Pick<PlacementNode, 'hosted_sandboxes'> &
    Partial<Pick<PlacementNode, 'live_sandboxes'>>
): string {
  const total =
    (node.hosted_sandboxes as number | undefined) ?? node.live_sandboxes
  if (typeof total !== 'number') return 'Sandboxes unknown'
  if (total === 0) return 'No sandboxes'
  return total === 1 ? '1 sandbox' : `${total} sandboxes`
}

/**
 * Why no allowed node would take a sandbox created without a node:
 * - `dedicated`: every allowed node is a dedicated worker, which only takes
 *   sandboxes that name it;
 * - `mixed`: some allowed nodes are dedicated and the others cannot take
 *   sandboxes right now (offline, build-only, a control plane that runs no
 *   workloads), so naming one of those would fail too;
 * - `unavailable`: no allowed node is dedicated and none can take sandboxes
 *   right now.
 */
export type AutomaticPlacementFailure = 'dedicated' | 'mixed' | 'unavailable'

/** Where a sandbox created without a node would go under a draft allow-list. */
export type AutomaticPlacementPreview =
  { available: true } | { available: false; cause: AutomaticPlacementFailure }

/**
 * Whether sandboxes created without a node could still be placed if
 * `values` were saved. An empty selection has its own message and is
 * reported as available here.
 */
export function automaticPlacementPreview(
  nodes: readonly Pick<
    PlacementNode,
    'id' | 'dedicated' | 'takes_unrequested_sandboxes'
  >[],
  values: SandboxPlacementFormValues
): AutomaticPlacementPreview {
  if (!values.allowAll && values.selected.length === 0)
    return { available: true }
  const allowed = values.allowAll
    ? nodes
    : nodes.filter((node) => values.selected.includes(node.id))
  // A server older than this console does not send the field: not knowing
  // is not a failure, so such a node is not warned about.
  if (allowed.some((node) => node.takes_unrequested_sandboxes ?? true)) {
    return { available: true }
  }
  const dedicated = allowed.filter((node) => node.dedicated === true).length
  const cause: AutomaticPlacementFailure =
    dedicated === 0
      ? 'unavailable'
      : dedicated === allowed.length
        ? 'dedicated'
        : 'mixed'
  return { available: false, cause }
}
