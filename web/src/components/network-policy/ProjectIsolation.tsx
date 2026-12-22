// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertTriangle, Loader2 } from 'lucide-react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { Badge } from '@temps-sdk/ui'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { ConfirmDialog } from '@/components/ui/confirm-dialog'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { problemDetail } from '@/lib/api-problem'
import {
  enforceConsequence,
  getProjectIsolation,
  networkPolicyKeys,
  projectIsolationRefreshInterval,
  setProjectIsolation,
  type ProjectIsolation as Isolation,
  type ProjectIsolationMode,
  type ProjectIsolationNode,
} from '@/lib/network-policy'
import { isForbiddenRead } from '@/lib/read-failure'
import { cn } from '@/lib/utils'

const OPTIONS: {
  value: ProjectIsolationMode
  title: string
  summary: string
}[] = [
  {
    value: 'off',
    title: 'Off',
    summary: 'Workloads of different projects can reach each other.',
  },
  {
    value: 'observe',
    title: 'Observe',
    summary: 'Lists the traffic between projects and blocks nothing.',
  },
  {
    value: 'enforce',
    title: 'Enforce',
    summary: 'Blocks traffic between projects unless a rule allows it.',
  },
]

function stateVariant(state: string) {
  if (state === 'enforcing') return 'success-subtle' as const
  if (state === 'off') return 'neutral-subtle' as const
  return 'warning-subtle' as const
}

/**
 * Whether workloads of different projects can reach each other on the nodes'
 * networks: the setting, what each node confirmed, and the traffic between
 * projects to review before enforcing.
 */
export function ProjectIsolation({ canEdit }: { canEdit: boolean }) {
  const queryClient = useQueryClient()
  const [asked, setAsked] = useState<ProjectIsolationMode | null>(null)
  const query = useQuery({
    queryKey: networkPolicyKeys.projectIsolation,
    queryFn: getProjectIsolation,
    refetchInterval: ({ state }) => projectIsolationRefreshInterval(state.data),
    meta: { errorTitle: 'Could not load project isolation' },
  })
  const update = useMutation({
    mutationFn: setProjectIsolation,
    meta: { errorTitle: 'Could not change project isolation' },
    onSuccess: (saved) => {
      queryClient.setQueryData(networkPolicyKeys.projectIsolation, saved)
      toast.success(`Project isolation set to ${saved.mode}`, {
        description:
          saved.mode === 'off'
            ? undefined
            : 'Each node is listed as it confirms the change.',
      })
    },
    onError: (error) => {
      toast.error('Could not change project isolation', {
        description: problemDetail(error, 'The server refused the change.'),
      })
    },
    // A failed request can still have been applied; read what is stored.
    onSettled: () =>
      queryClient.invalidateQueries({
        queryKey: networkPolicyKeys.projectIsolation,
      }),
  })

  const readFailure = (
    <ReadFailure
      resource="Project isolation"
      error={query.error}
      embedded
      onRetry={
        isForbiddenRead(query.error) ? undefined : () => void query.refetch()
      }
      retrying={query.isFetching}
    />
  )
  // Only leaving or entering enforcement changes what workloads can reach.
  const select = (mode: ProjectIsolationMode) => {
    if (mode === 'enforce' || query.data?.mode === 'enforce') setAsked(mode)
    else update.mutate(mode)
  }

  return (
    <section
      aria-labelledby="np-project-isolation"
      className="space-y-3 rounded-lg border bg-card p-4 text-card-foreground"
    >
      <h2 id="np-project-isolation" className="text-base font-semibold">
        Project isolation
      </h2>
      {query.isPending ? (
        <div className="grid grid-cols-1 gap-3 md:grid-cols-3" aria-busy="true">
          <Skeleton className="h-20 w-full" />
          <Skeleton className="h-20 w-full" />
          <Skeleton className="h-20 w-full" />
        </div>
      ) : query.data ? (
        <>
          {/* A failed re-read keeps the last answer on screen. */}
          {query.isError ? readFailure : null}
          <ModeOptions
            current={query.data.mode}
            canEdit={canEdit}
            pending={update.isPending ? update.variables : undefined}
            onSelect={select}
          />
          <Standing isolation={query.data} />
          {query.data.mode === 'off' ? null : (
            <>
              <Nodes nodes={query.data.nodes} />
              <Flows isolation={query.data} />
            </>
          )}
          {canEdit ? null : (
            <p className="text-sm text-muted-foreground">
              Read-only: only instance admins can change project isolation.
            </p>
          )}
        </>
      ) : (
        readFailure
      )}
      <ConfirmDialog
        open={asked !== null}
        onOpenChange={(open) => {
          if (!open) setAsked(null)
        }}
        title={
          asked === 'enforce'
            ? 'Block traffic between projects?'
            : 'Stop blocking traffic between projects?'
        }
        description={
          asked === 'enforce'
            ? enforceConsequence(query.data)
            : 'Workloads of different projects on the same node or overlay network will be able to reach each other again.'
        }
        confirmLabel={asked === 'enforce' ? 'Enforce' : 'Stop blocking'}
        onConfirm={() => {
          if (asked) update.mutate(asked)
          setAsked(null)
        }}
      />
    </section>
  )
}

function ModeOptions({
  current,
  canEdit,
  pending,
  onSelect,
}: {
  current: string
  canEdit: boolean
  pending: ProjectIsolationMode | undefined
  onSelect: (mode: ProjectIsolationMode) => void
}) {
  return (
    <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
      {OPTIONS.map((option) => (
        <button
          key={option.value}
          type="button"
          disabled={!canEdit || pending !== undefined}
          aria-pressed={current === option.value}
          onClick={() => {
            if (current !== option.value) onSelect(option.value)
          }}
          className={cn(
            'rounded-lg border p-4 text-left transition-colors enabled:hover:bg-muted/50 disabled:cursor-not-allowed',
            current === option.value
              ? 'border-primary bg-primary/5'
              : 'disabled:opacity-60'
          )}
        >
          <div className="flex items-center gap-2 font-medium">
            {option.title}
            {pending === option.value ? (
              <Loader2 className="h-4 w-4 animate-spin text-muted-foreground" />
            ) : null}
          </div>
          <p className="mt-1 text-sm text-muted-foreground">{option.summary}</p>
        </button>
      ))}
    </div>
  )
}

/** Whether projects are isolated now, in the server's words. */
function Standing({ isolation }: { isolation: Isolation }) {
  if (isolation.configured) {
    return (
      <p className="text-sm text-muted-foreground" role="status">
        Every node confirmed that it blocks traffic between projects.
      </p>
    )
  }
  if (!isolation.reason) return null
  if (isolation.mode !== 'enforce') {
    return (
      <p className="text-sm text-muted-foreground" role="status">
        {isolation.reason}
      </p>
    )
  }
  return (
    <Alert variant="warning">
      <AlertTriangle className="h-4 w-4" />
      <AlertTitle>Not isolated on every node</AlertTitle>
      <AlertDescription>{isolation.reason}</AlertDescription>
    </Alert>
  )
}

function Nodes({ nodes }: { nodes: ProjectIsolationNode[] }) {
  if (nodes.length === 0) return null
  return (
    <ul className="divide-y rounded-md border" aria-label="Isolation per node">
      {nodes.map((node) => (
        <li key={node.node_id} className="space-y-1 px-3 py-2 text-sm">
          <div className="flex flex-wrap items-center gap-2">
            <Link
              to={`/settings/nodes/${node.node_id}`}
              className="font-medium [overflow-wrap:anywhere] hover:underline"
            >
              {node.name}
            </Link>
            <Badge variant={stateVariant(node.state)}>{node.state}</Badge>
          </div>
          {node.reason ? (
            <p className="text-muted-foreground [overflow-wrap:anywhere]">
              {node.reason}
            </p>
          ) : null}
          {node.unattributed_containers > 0 ? (
            <p className="text-muted-foreground">
              {node.unattributed_containers === 1
                ? '1 container here belongs to no project and is not isolated.'
                : `${node.unattributed_containers} containers here belong to no project and are not isolated.`}
            </p>
          ) : null}
        </li>
      ))}
    </ul>
  )
}

function Flows({ isolation }: { isolation: Isolation }) {
  const looking = isolation.nodes.some(
    (node) => node.state === 'observing' || node.state === 'enforcing'
  )
  if (isolation.flows.length === 0) {
    return (
      <p className="text-sm text-muted-foreground">
        {looking
          ? 'No traffic between projects in the last hour.'
          : 'Traffic between projects is listed here once a node observes it.'}
      </p>
    )
  }
  return (
    <div className="space-y-2">
      <h3 className="text-sm font-medium">
        Traffic between projects, last hour
      </h3>
      <ul
        className="divide-y rounded-md border"
        aria-label="Traffic between projects"
      >
        {isolation.flows.map((flow) => (
          <li
            key={`${flow.from.kind}-${flow.from.id}-${flow.to.kind}-${flow.to.id}-${flow.protocol}-${flow.port}`}
            className="flex flex-col gap-1 px-3 py-2 text-sm sm:flex-row sm:items-center sm:justify-between"
          >
            <span className="[overflow-wrap:anywhere]">
              {flow.from.name} → {flow.to.name}
            </span>
            <span className="font-mono text-xs text-muted-foreground">
              {flow.protocol}/{flow.port}
            </span>
          </li>
        ))}
      </ul>
      <p className="text-sm text-muted-foreground">
        To keep one working under Enforce, add an allow rule from the first
        workload to the second.
      </p>
    </div>
  )
}
