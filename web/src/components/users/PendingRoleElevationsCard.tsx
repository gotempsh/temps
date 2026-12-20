// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  confirmSsoRoleElevationMutation,
  dismissSsoRoleElevationMutation,
  listSsoRoleElevationsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type { SsoRoleElevationResponse } from '@/api/client/types.gen'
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
import { problemDetail } from '@/lib/api-problem'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2, ShieldAlert } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'

const PAGE_SIZE = 20

/** "Asked for ADMIN through Example SSO", the line under a request's name. */
export function elevationSummary(request: SsoRoleElevationResponse): string {
  return `Asked for ${request.requested_role.toUpperCase()} through ${request.provider_name}; holds ${request.granted_role.toUpperCase()} until confirmed`
}

/**
 * Role changes single sign-on asked for and Temps held back, because the
 * provider confirms privileged roles. Shown only while there are some.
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

  const refresh = () => {
    void queryClient.invalidateQueries({
      predicate: (q) => {
        const key = q.queryKey[0] as { _id?: string } | undefined
        return (
          key?._id === 'listSsoRoleElevations' || key?._id === 'listUsers'
        )
      },
    })
  }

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
                    dismiss.mutate({ path: { user_id: request.user_id } })
                  }
                >
                  Dismiss
                </Button>
                <Button
                  size="sm"
                  disabled={busyUser !== undefined}
                  onClick={() =>
                    confirm.mutate({ path: { user_id: request.user_id } })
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
