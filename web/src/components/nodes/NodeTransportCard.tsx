// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2, Lock } from 'lucide-react'
import { toast } from 'sonner'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { problemDetail } from '@/lib/api-problem'
import {
  getNodeTransport,
  hardenNodeTransport,
  nodeTransportQueryKey,
  nodesWithoutMtls,
  settingClosesCheck,
  type NodeTransportCheck,
  type NodeTransportCheckName,
  type NodeTransportStatus,
} from '@/lib/node-transport'
import { isForbiddenRead } from '@/lib/read-failure'

const CHECKS: {
  name: NodeTransportCheckName
  title: string
  hardened: string
  open: string
  action: string
  done: string
}[] = [
  {
    name: 'mtls',
    title: 'Mutual TLS',
    hardened: 'Every node',
    open: 'Not every node',
    action: 'Require mTLS',
    done: 'Nodes must now register with a certificate',
  },
  {
    name: 'shared_join_token',
    title: 'Shared join token',
    hardened: 'Not accepted',
    open: 'Still accepted',
    action: 'Stop accepting',
    done: 'The shared join token is no longer accepted',
  },
]

/**
 * The badge of a check that is still open. Mutual TLS is open either
 * because some node registered without a certificate or, with every node on
 * mTLS, because the setting does not require it yet; the label tells the
 * two apart.
 */
function openCheckLabel(
  name: NodeTransportCheckName,
  open: string,
  status: NodeTransportStatus
): string {
  if (name === 'mtls' && nodesWithoutMtls(status).length === 0) {
    return 'Not required'
  }
  return open
}

function CheckRow({
  title,
  hardened,
  open,
  action,
  check,
  canHarden,
  pending,
  disabled,
  onHarden,
}: {
  title: string
  hardened: string
  open: string
  action: string
  check: NodeTransportCheck
  canHarden: boolean
  pending: boolean
  disabled: boolean
  onHarden: () => void
}) {
  return (
    <li className="flex flex-col gap-3 p-4 sm:flex-row sm:items-start sm:justify-between">
      <div className="min-w-0 space-y-1">
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-medium">{title}</span>
          <Badge
            variant={check.configured ? 'success-subtle' : 'warning-subtle'}
          >
            {check.configured ? hardened : open}
          </Badge>
        </div>
        {check.reason ? (
          <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
            {check.reason}
          </p>
        ) : null}
        <p className="text-xs text-muted-foreground">
          Setting:{' '}
          <code className="font-mono [overflow-wrap:anywhere]">
            {check.setting}
          </code>{' '}
          = {String(check.value)}
        </p>
      </div>
      {canHarden ? (
        <Button
          variant="outline"
          size="sm"
          className="shrink-0"
          disabled={disabled}
          onClick={onHarden}
        >
          {pending ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : null}
          {action}
        </Button>
      ) : null}
    </li>
  )
}

/**
 * How the control plane and its nodes authenticate each other (ADR-020):
 * which nodes are not on mutual TLS, whether the shared join token is still
 * accepted, and the setting that closes each.
 */
export function NodeTransportCard() {
  const queryClient = useQueryClient()
  const query = useQuery({
    queryKey: nodeTransportQueryKey,
    queryFn: getNodeTransport,
    meta: { errorTitle: 'Could not load node transport' },
  })
  const harden = useMutation({
    mutationFn: (name: NodeTransportCheckName) => {
      const check = query.data?.[name]
      if (!check) {
        return Promise.reject(new Error('Node transport has not loaded yet.'))
      }
      return hardenNodeTransport(name, check)
    },
    meta: { errorTitle: 'Could not change the setting' },
    onSuccess: (_result, name) => {
      void queryClient.invalidateQueries({ queryKey: nodeTransportQueryKey })
      toast.success(CHECKS.find((check) => check.name === name)?.done)
    },
    onError: (error) => {
      toast.error('Could not change the setting', {
        description: problemDetail(error, 'The server refused the change.'),
      })
    },
  })

  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <Lock className="h-5 w-5" />
          Node transport
        </CardTitle>
        <CardDescription>
          How nodes and the control plane authenticate each other.
        </CardDescription>
      </CardHeader>
      <CardContent>
        {query.isPending ? (
          <div className="space-y-3" aria-busy="true">
            <Skeleton className="h-16 w-full" />
            <Skeleton className="h-16 w-full" />
          </div>
        ) : query.isError ? (
          <ReadFailure
            resource="Node transport"
            error={query.error}
            embedded
            onRetry={
              isForbiddenRead(query.error)
                ? undefined
                : () => void query.refetch()
            }
            retrying={query.isFetching}
          />
        ) : (
          <ul className="divide-y rounded-lg border">
            {CHECKS.map((check) => (
              <CheckRow
                key={check.name}
                title={check.title}
                hardened={check.hardened}
                open={openCheckLabel(check.name, check.open, query.data)}
                action={check.action}
                check={query.data[check.name]}
                canHarden={settingClosesCheck(check.name, query.data)}
                pending={harden.isPending && harden.variables === check.name}
                disabled={harden.isPending}
                onHarden={() => harden.mutate(check.name)}
              />
            ))}
          </ul>
        )}
      </CardContent>
    </Card>
  )
}
