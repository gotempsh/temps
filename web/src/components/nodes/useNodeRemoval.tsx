// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState, type ReactNode } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { adminListNodesOptions } from '@/api/client/@tanstack/react-query.gen'
import { client } from '@/api/client/client.gen'
import type {
  NodePlacementReference,
  RemoveNodeResponse,
} from '@/api/client/types.gen'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { NODE_HOSTS_SANDBOXES_TYPE } from '@/components/nodes/node-eviction'
import { useInvalidateNodeCapability } from '@/hooks/useNodeCapability'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { problemDetail } from '@/lib/api-problem'
import { describeUpdatedPlacements } from '@/lib/node-placements'
import {
  type GoneHostRetirement,
  hostsManagedServicesRefusal,
  servingOnUnreachableNode,
  type ServingOnUnreachableNode,
  unremovedNodeContainers,
  type UnremovedNodeContainers,
} from '@/lib/worker-nodes'

/**
 * What removing a node affects. Plain inline content only: the dialog wraps it
 * in a paragraph, so the refusal lists are joined into the sentence.
 */
export function removeNodeConsequences(
  pinnedPlacements: NodePlacementReference[] | null,
  unremovedContainers: UnremovedNodeContainers | null,
  servingOnGoneNode: ServingOnUnreachableNode | null,
  retiring: GoneHostRetirement | null = null
): ReactNode {
  if (pinnedPlacements) {
    const targets = pinnedPlacements
      .map((placement) =>
        placement.environment_name
          ? `${placement.project_name} / ${placement.environment_name}`
          : `${placement.project_name} (project default)`
      )
      .join(', ')
    return `The node was not removed: it is the only target node of ${targets}. Removing it would leave them with no target, so they could run on any node. Change their target nodes in each environment’s settings, then remove the node.`
  }
  // A forced removal of a gone host retires its cluster members whichever
  // refusal offered it, so every forceable refusal names them.
  const membersRetired = retiring && (
    <>
      {' '}
      Removing it anyway also retires its cluster members:{' '}
      <span className="break-words">
        {retiring.members.map((member) => member.description).join(', ')}
      </span>
      ; each is dropped from its cluster’s failover monitor and its container
      recorded as orphaned.
    </>
  )
  if (retiring && !servingOnGoneNode && !unremovedContainers) {
    return (
      <>
        This node stopped sending heartbeats, so its cluster members cannot be
        moved:{' '}
        <span className="break-words">
          {retiring.members.map((member) => member.description).join(', ')}
        </span>
        . If the host still exists, start its agent and move them instead. If it
        is gone for good, remove it anyway: each member is dropped from its
        cluster’s failover monitor and its container recorded as orphaned
        {retiring.servingContainers > 0 &&
          `, as are the ${retiring.servingContainers} container(s) live deployments still have on it`}
        .
      </>
    )
  }
  if (servingOnGoneNode) {
    return (
      <>
        This node stopped sending heartbeats, so a drain cannot move the{' '}
        {servingOnGoneNode.count} container(s) live deployments still have on it
        {servingOnGoneNode.environments.length > 0 && (
          <>
            {' '}
            (
            <span className="break-words">
              {servingOnGoneNode.environments.join(', ')}
            </span>
            )
          </>
        )}
        . If the host still exists, start its agent and drain it instead. If it
        is gone for good, remove it anyway: those containers are recorded as
        orphaned, and any of these environments with no replicas on another node
        stops serving until you redeploy it.
        {membersRetired}
      </>
    )
  }
  if (unremovedContainers) {
    return (
      <>
        Temps could not confirm that {unremovedContainers.count} container(s) it
        placed on this node are gone, so the node was not removed:{' '}
        <span className="font-mono text-xs break-all">
          {unremovedContainers.lines.join(', ')}
        </span>
        . Start the agent on the node and try again, or remove them on that host
        with docker rm -f. If the host is gone for good, remove the node anyway:
        these containers are then recorded as orphaned and never touched again.
        {membersRetired}
      </>
    )
  }
  return 'Temps removes the containers it left on the node and takes it out of the target nodes of every environment that lists it. The node must host no sandboxes and run no deployment containers; drain it first if it still does.'
}

/**
 * What to tell the operator after a node is removed: `description` is set
 * when something needs their attention (shown as a warning), absent for a
 * plain success.
 */
export function removedNodeNotice(removal: RemoveNodeResponse | undefined): {
  description?: string
} {
  const orphaned = removal?.orphaned_containers ?? []
  const lost = removal?.lost_environments ?? []
  const retired = removal?.retired_members ?? []
  // Environments whose target nodes listed this node no longer do; say
  // which, since a rejoined machine gets a new ID and is not targeted.
  const placements = describeUpdatedPlacements(removal?.placements_updated)
  const parts: (string | null | undefined)[] = []
  if (lost.length > 0) {
    parts.push(
      `These environments were still serving from it; redeploy any with no replicas on another node: ${lost.join(', ')}.`,
      'If the host comes back, remove its containers there with docker rm -f.'
    )
  } else if (orphaned.length > 0) {
    parts.push(
      'Some containers could not be removed and were recorded as orphaned. If the host still exists, remove them there with docker rm -f.'
    )
  }
  if (retired.length > 0) {
    // Each line comes from the server and carries the manual
    // `pg_autoctl drop node --force` command when the monitor did not
    // confirm the drop.
    parts.push(
      `Cluster members retired with it: ${retired.join('; ')}.`,
      'Add a member on another node to each of these services to restore its redundancy.'
    )
  }
  parts.push(placements)
  const description = parts.filter(Boolean).join(' ')
  return description ? { description } : {}
}

/**
 * The cluster members a refused or failed removal had already retired
 * (`retired_members` on its problem): they are gone from their clusters even
 * though the node was not removed, so the operator must hear about them. A
 * sentence to add to what the failure says, or undefined when there are none.
 */
export function retiredMembersNote(error: unknown): string | undefined {
  const retired = (error as { retired_members?: unknown } | null)
    ?.retired_members
  if (!Array.isArray(retired)) return undefined
  const members = retired.filter(
    (member): member is string => typeof member === 'string' && member !== ''
  )
  if (members.length === 0) return undefined
  return `Cluster members already retired before it stopped: ${members.join('; ')}. Add a member on another node to each of these services to restore its redundancy.`
}

export interface UseNodeRemovalOptions {
  nodeId: number
  nodeName: string
  /** Called after the node is removed (e.g. to leave its detail page). */
  onRemoved?: () => void
  /**
   * What a forced removal retires when the node is a gone host
   * ([`goneHostRetirement`]): when the server refuses the removal because of
   * those members, the dialog names them and offers to remove anyway.
   */
  goneHost?: GoneHostRetirement | null
  /**
   * Offered as the action of the "hosts sandboxes" refusal toast. Without it,
   * the toast still explains the refusal but offers no shortcut.
   */
  onShowSandboxes?: () => void
}

export interface NodeRemovalFlow {
  /** Open the confirmation dialog. */
  requestRemoval: () => void
  /** A removal request is in flight. */
  pending: boolean
  /**
   * The confirmation and step-up verification dialogs. Always render it: the
   * dialogs are controlled by `open`, never mounted conditionally.
   */
  dialog: ReactNode
}

/**
 * The whole "remove a node" flow: the confirmation dialog, the refusals the
 * API answers with (pinned placements, an unreachable node still serving,
 * containers it could not confirm are gone, sandboxes), the forced retry, the
 * step-up re-verification and the success toasts.
 */
export function useNodeRemoval({
  nodeId,
  nodeName,
  onRemoved,
  onShowSandboxes,
  goneHost,
}: UseNodeRemovalOptions): NodeRemovalFlow {
  const queryClient = useQueryClient()
  // Removing a node changes what this installation can schedule, so the
  // capability every page's banner reads is stale the moment it succeeds.
  const invalidateCapability = useInvalidateNodeCapability()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const [open, setOpen] = useState(false)
  const [pending, setPending] = useState(false)
  // Containers a removal could not confirm are gone. While set, the dialog
  // lists them and offers to remove the node anyway.
  const [unremovedContainers, setUnremovedContainers] =
    useState<UnremovedNodeContainers | null>(null)
  // Environments pinned only to this node, from a refused removal.
  const [pinnedPlacements, setPinnedPlacements] = useState<
    NodePlacementReference[] | null
  >(null)
  // Live deployments an unreachable node still serves, from a refused
  // removal. While set, the dialog names them and offers to remove anyway.
  const [servingOnGoneNode, setServingOnGoneNode] =
    useState<ServingOnUnreachableNode | null>(null)
  // Cluster members of a gone host, from a refused removal. While set, the
  // dialog names them and offers the forced removal that retires them.
  const [retiring, setRetiring] = useState<GoneHostRetirement | null>(null)

  const resetRefusals = () => {
    setUnremovedContainers(null)
    setPinnedPlacements(null)
    setServingOnGoneNode(null)
    setRetiring(null)
  }

  const handleRemove = async (force = false) => {
    setPending(true)
    let keepDialogOpen = false
    try {
      const resp = await client.delete({
        url: '/internal/nodes/{node_id}',
        path: { node_id: nodeId },
        query: force ? { force: true } : undefined,
      })
      if (resp.error) {
        if (handleSensitiveActionError(resp.error, () => handleRemove(force))) {
          return
        }
        // Members retired before the removal stopped stay retired: say so
        // whichever way the refusal is shown.
        const retiredNote = retiredMembersNote(resp.error)
        if (retiredNote) {
          toast.warning('Cluster members were retired', {
            description: retiredNote,
          })
        }
        // Containers Temps placed on the node may still exist: keep the
        // dialog open with the list so the operator decides whether the
        // host is gone for good.
        const pinned = (resp.error as { placements?: unknown }).placements
        if (Array.isArray(pinned) && pinned.length > 0) {
          setPinnedPlacements(pinned as NodePlacementReference[])
          keepDialogOpen = true
          setOpen(true)
          return
        }
        if (!force && goneHost && hostsManagedServicesRefusal(resp.error)) {
          setRetiring(goneHost)
          keepDialogOpen = true
          setOpen(true)
          return
        }
        const serving = servingOnUnreachableNode(resp.error)
        if (serving && !force) {
          setServingOnGoneNode(serving)
          // The forced removal this offers retires the members too.
          setRetiring(goneHost ?? null)
          keepDialogOpen = true
          setOpen(true)
          return
        }
        const unremoved = unremovedNodeContainers(resp.error)
        if (unremoved && !force) {
          setUnremovedContainers(unremoved)
          setRetiring(goneHost ?? null)
          keepDialogOpen = true
          setOpen(true)
          return
        }
        // Live sandboxes block removal and draining doesn't move them:
        // point straight at the place that can destroy them.
        const hostsSandboxes =
          (resp.error as { type?: unknown }).type === NODE_HOSTS_SANDBOXES_TYPE
        toast.error('Could not remove node', {
          description: problemDetail(
            resp.error,
            'Check your permissions and try again.'
          ),
          action:
            hostsSandboxes && onShowSandboxes
              ? { label: 'Show sandboxes', onClick: onShowSandboxes }
              : undefined,
        })
        return
      }
      const notice = removedNodeNotice(
        resp.data as RemoveNodeResponse | undefined
      )
      if (notice.description) {
        toast.warning('Node removed', { description: notice.description })
      } else {
        toast.success('Node removed')
      }
      queryClient.invalidateQueries({
        queryKey: adminListNodesOptions().queryKey,
      })
      invalidateCapability()
      onRemoved?.()
    } catch {
      toast.error('Failed to remove node')
    } finally {
      setPending(false)
      if (!keepDialogOpen) {
        setOpen(false)
        resetRefusals()
      }
    }
  }

  const forceable =
    unremovedContainers !== null ||
    servingOnGoneNode !== null ||
    retiring !== null

  const dialog = (
    <>
      {verificationDialog}
      <ConfirmDeleteDialog
        open={open}
        onOpenChange={(next) => {
          setOpen(next)
          if (!next) resetRefusals()
        }}
        resourceType="node"
        resourceName={nodeName}
        verb="Remove"
        confirmLabel={forceable ? 'Remove anyway' : 'Remove node'}
        consequences={removeNodeConsequences(
          pinnedPlacements,
          unremovedContainers,
          servingOnGoneNode,
          retiring
        )}
        isPending={pending}
        onConfirm={() => void handleRemove(forceable)}
      />
    </>
  )

  return { requestRemoval: () => setOpen(true), pending, dialog }
}
