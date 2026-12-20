// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import {
  listOwnSessionsOptions,
  listOwnSessionsQueryKey,
  revokeOtherOwnSessionsMutation,
  revokeOwnSessionMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { UserSessionResponse } from '@/api/client'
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
import { Skeleton } from '@/components/ui/skeleton'
import { problemDetail } from '@/lib/api-problem'

const PAGE_SIZE = 20

/** How a session was opened, in words. */
export function sessionOrigin(session: UserSessionResponse): string {
  if (session.sso_provider_id == null) return 'Password sign-in'
  return session.sso_provider_name
    ? `Single sign-on (${session.sso_provider_name})`
    : 'Single sign-on'
}

/** When a session was issued, or that it is not known. */
export function sessionIssued(session: UserSessionResponse): string {
  return session.created_at
    ? `Signed in ${new Date(session.created_at).toLocaleString()}`
    : 'Signed in before sign-in times were recorded'
}

/** The caller's console sessions, with sign-out for each and for the rest. */
export function SessionsCard() {
  const queryClient = useQueryClient()
  const [page, setPage] = useState(1)
  const query = { page, page_size: PAGE_SIZE }
  const sessions = useQuery(listOwnSessionsOptions({ query }))
  const refresh = () =>
    queryClient.invalidateQueries({ queryKey: listOwnSessionsQueryKey() })

  const revokeOne = useMutation({
    ...revokeOwnSessionMutation(),
    onSuccess: () => {
      toast.success('Session signed out')
      void refresh()
    },
    onError: (error) =>
      toast.error('Could not sign out the session', {
        description: problemDetail(error, 'Try again in a moment.'),
      }),
  })
  const revokeOthers = useMutation({
    ...revokeOtherOwnSessionsMutation(),
    onSuccess: (data) => {
      toast.success(
        data.sessions_revoked === 1
          ? 'Signed out 1 other session'
          : `Signed out ${data.sessions_revoked} other sessions`
      )
      void refresh()
    },
    onError: (error) =>
      toast.error('Could not sign out other sessions', {
        description: problemDetail(error, 'Try again in a moment.'),
      }),
  })

  const total = sessions.data?.total ?? 0
  return (
    <Card>
      <CardHeader>
        <CardTitle>Sessions</CardTitle>
        <CardDescription>
          Browsers signed in to this console as you.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {sessions.isPending ? (
          <div className="space-y-2">
            <Skeleton className="h-12 w-full" />
            <Skeleton className="h-12 w-full" />
          </div>
        ) : sessions.isError ? (
          <p className="text-sm text-destructive">
            {problemDetail(sessions.error, 'Could not load your sessions.')}
          </p>
        ) : (
          <ul className="divide-y rounded-md border">
            {sessions.data.items.map((session) => (
              <li
                key={session.id}
                className="flex flex-col gap-2 p-3 sm:flex-row sm:items-center sm:justify-between"
              >
                <div className="min-w-0 space-y-1 text-sm">
                  <div className="flex flex-wrap items-center gap-2 font-medium">
                    {sessionOrigin(session)}
                    {session.current ? (
                      <Badge variant="secondary">This browser</Badge>
                    ) : null}
                  </div>
                  <div className="text-muted-foreground">
                    {sessionIssued(session)} · expires{' '}
                    {new Date(session.expires_at).toLocaleString()}
                  </div>
                </div>
                {session.current ? null : (
                  <Button
                    variant="outline"
                    size="sm"
                    disabled={revokeOne.isPending}
                    onClick={() =>
                      revokeOne.mutate({ path: { session_id: session.id } })
                    }
                  >
                    Sign out
                  </Button>
                )}
              </li>
            ))}
          </ul>
        )}
        {total > PAGE_SIZE ? (
          <ResponsivePagination
            page={page}
            pageSize={PAGE_SIZE}
            total={total}
            totalPages={Math.ceil(total / PAGE_SIZE)}
            onPageChange={setPage}
          />
        ) : null}
        <Button
          variant="outline"
          onClick={() => revokeOthers.mutate({})}
          disabled={revokeOthers.isPending || total <= 1}
        >
          {revokeOthers.isPending && (
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          )}
          Sign out others
        </Button>
      </CardContent>
    </Card>
  )
}
