// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Loader2, Tag } from 'lucide-react'
import { toast } from 'sonner'

import {
  adminApproveNodeLabelsMutation,
  adminGetNodeQueryKey,
  adminListNodesQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { problemDetail } from '@/lib/api-problem'
import {
  hasLabelRequest,
  type LabelChange,
  labelChanges,
} from '@/lib/node-label-request'

function changeText({ key, from, to }: LabelChange): string {
  if (from === null) return `+ ${key}=${to}`
  if (to === null) return `- ${key}=${from}`
  return `${key}: ${from} → ${to}`
}

/** The labels a worker asks for, and the one click that gives them to it. */
export function NodeLabelRequest({
  nodeId,
  labels,
  requested,
}: {
  nodeId: number
  labels: unknown
  requested: unknown
}) {
  const queryClient = useQueryClient()
  const approve = useMutation({
    ...adminApproveNodeLabelsMutation(),
    onSuccess: () => toast.success('Labels approved'),
    onError: (error) =>
      toast.error(problemDetail(error, 'The labels could not be approved')),
    // Also after a refusal: the node asks for something else by now.
    onSettled: () => {
      queryClient.invalidateQueries({
        queryKey: adminGetNodeQueryKey({ path: { node_id: nodeId } }),
      })
      queryClient.invalidateQueries({ queryKey: adminListNodesQueryKey() })
    },
  })
  if (!hasLabelRequest({ reported_labels: requested })) return null

  return (
    <Alert>
      <Tag className="h-4 w-4" />
      <AlertTitle>The worker asks for other labels</AlertTitle>
      <AlertDescription className="space-y-2">
        <p>
          Approve them only if you changed them on the worker. They decide what
          is placed on it next.
        </p>
        <ul className="space-y-1">
          {labelChanges(labels, requested).map((change) => (
            <li
              key={change.key}
              className="font-mono text-xs [overflow-wrap:anywhere]"
            >
              {changeText(change)}
            </li>
          ))}
        </ul>
        <Button
          size="sm"
          disabled={approve.isPending}
          onClick={() =>
            approve.mutate({
              path: { node_id: nodeId },
              body: { labels: requested },
            })
          }
        >
          {approve.isPending && (
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          )}
          Approve labels
        </Button>
      </AlertDescription>
    </Alert>
  )
}

/** Marks a node in a list whose labels wait for approval. */
export function LabelRequestBadge({
  node,
}: {
  node: { reported_labels?: unknown }
}) {
  if (!hasLabelRequest(node)) return null
  return (
    <Badge
      variant="outline"
      className="text-[10px]"
      title="The worker asks for other labels. Approve them in its Scheduling tab."
    >
      Labels to approve
    </Badge>
  )
}
