// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  confirmSsoRoleElevationMutation,
  dismissSsoRoleElevationMutation,
  listSsoRoleElevationsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { useClampedPage } from '@/hooks/useClampedPage'
import { problemDetail } from '@/lib/api-problem'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2, ShieldAlert } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import { elevationSummary } from './pending-role-elevations'

const PAGE_SIZE = 20

/**
 * Role changes single sign-on asked for and Temps held back, because the
 * provider confirms privileged roles. Shown while there are some, and when
 * they cannot be read, so a failed read never looks like an empty list.
 */
export function PendingRoleElevationsCard({ enabled }: { enabled: boolean }) {
  const queryClient = useQueryClient()
  const [page, setPage] = useState(1)
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()

  const query = useQuery({
    ...listSsoRoleElevationsOptions({
      query: { page, page_size: PAGE_SIZE },
    }),
    // Only an instance admin may read the requests.
    enabled,
  })
  useClampedPage(page, setPage, query.data?.total, PAGE_SIZE)

  const refresh = () => {
    void queryClient.invalidateQueries({
      predicate: (q) => {
        const key = q.queryKey[0] as { _id?: string } | undefined
        return key?._id === 'listSsoRoleElevations' || key?._id === 'listUsers'
      },
    })
  }

  // Both decisions name the request on screen, so the retry after identity
  // verification does too: if a later sign-in replaced it, the server refuses
  // and the refreshed list shows the new one.
  const confirm = useMutation({
    ...confirmSsoRoleElevationMutation(),
    onSuccess: (data) => {
      toast.success(
        data.granted
          ? `Role ${data.requested_role.toUpperCase()} granted`
          : 'Request confirmed'
      )
      refresh()
    },
    onError: (error, variables) => {
      if (handleSensitiveActionError(error, () => confirm.mutate(variables)))
        return
      toast.error('Could not confirm the role', {
        description: problemDetail(error, 'Try again in a moment.'),
      })
      refresh()
    },
  })
  const dismiss = useMutation({
    ...dismissSsoRoleElevationMutation(),
    onSuccess: () => {
      toast.success('Request dismissed')
      refresh()
    },
    onError: (error) => {
      toast.error('Could not dismiss the request', {
        description: problemDetail(error, 'Try again in a moment.'),
      })
      refresh()
    },
  })

  const loadError = query.isError ? (
    <LoadError
      summary={
        query.data
          ? 'Could not refresh the role requests.'
          : 'Could not load the role requests waiting for confirmation.'
      }
      detail={problemDetail(query.error, '')}
      retrying={query.isFetching}
      onRetry={() => void query.refetch()}
    />
  ) : null
  // Only a failed read with nothing to show replaces the card: after a
  // failed refresh the loaded requests, the page and any open verification
  // stay in place, and a refresh of an empty list still says it failed.
  if (enabled && query.isError && (!query.data || query.data.total === 0)) {
    return (
      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2 text-base">
            <ShieldAlert className="h-4 w-4" />
            Role requests from single sign-on
          </CardTitle>
        </CardHeader>
        <CardContent>{loadError}</CardContent>
      </Card>
    )
  }
  const data = query.data
  if (!enabled || !data || data.total === 0) return null
  const totalPages = Math.max(1, Math.ceil(data.total / PAGE_SIZE))
  const busyUser = confirm.isPending
    ? confirm.variables?.path.user_id
    : dismiss.isPending
      ? dismiss.variables?.path.user_id
      : undefined

  return (
    <Card>
      {verificationDialog}
      <CardHeader>
        <CardTitle className="flex items-center gap-2 text-base">
          <ShieldAlert className="h-4 w-4" />
          Role requests from single sign-on
          <Badge variant="secondary">{data.total}</Badge>
        </CardTitle>
        <CardDescription>
          Confirm only roles you expect these people to hold.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-3">
        {loadError}
        <ul className="divide-y rounded-md border">
          {data.items.map((request) => (
            <li
              key={request.user_id}
              className="flex flex-col gap-2 p-3 sm:flex-row sm:items-center sm:justify-between"
            >
              <div className="min-w-0">
                <p className="font-medium [overflow-wrap:anywhere]">
                  {request.user_name || request.user_email}
                </p>
                <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
                  {request.user_email}
                </p>
                <p className="text-sm text-muted-foreground">
                  {elevationSummary(request)}
                </p>
              </div>
              <div className="flex shrink-0 gap-2">
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busyUser !== undefined}
                  onClick={() =>
                    dismiss.mutate({
                      path: {
                        user_id: request.user_id,
                        request_id: request.request_id,
                      },
                    })
                  }
                >
                  Dismiss
                </Button>
                <Button
                  size="sm"
                  disabled={busyUser !== undefined}
                  onClick={() =>
                    confirm.mutate({
                      path: {
                        user_id: request.user_id,
                        request_id: request.request_id,
                      },
                    })
                  }
                >
                  {busyUser === request.user_id && confirm.isPending && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Confirm
                </Button>
              </div>
            </li>
          ))}
        </ul>
        {totalPages > 1 && (
          <ResponsivePagination
            page={page}
            pageSize={PAGE_SIZE}
            total={data.total}
            totalPages={totalPages}
            onPageChange={setPage}
          />
        )}
      </CardContent>
    </Card>
  )
}

function LoadError({
  summary,
  detail,
  retrying,
  onRetry,
}: {
  summary: string
  detail: string
  retrying: boolean
  onRetry: () => void
}) {
  return (
    <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
      <div className="space-y-1 text-sm text-destructive">
        <p>{summary}</p>
        {detail && detail !== summary ? <p>{detail}</p> : null}
      </div>
      <Button size="sm" variant="outline" disabled={retrying} onClick={onRetry}>
        {retrying && <Loader2 className="mr-2 h-4 w-4 animate-spin" />}
        Retry
      </Button>
    </div>
  )
}
