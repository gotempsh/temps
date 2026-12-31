// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { type ReactNode, useState } from 'react'
import { toast } from 'sonner'
import {
  listOwnSessionsOptions,
  revokeOtherOwnSessionsMutation,
  revokeOwnSessionMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { UserSessionResponse } from '@/api/client'
import { refreshOwnSessions } from '@/components/account/own-sessions'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { Skeleton } from '@/components/ui/skeleton'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { useClampedPage } from '@/hooks/useClampedPage'
import { problemDetail } from '@/lib/api-problem'
import { sessionIssued, sessionOrigin } from './session-text'

const PAGE_SIZE = 20

/** The sign-out waiting for confirmation: one other session, or all of them. */
type PendingSignOut =
  { kind: 'one'; session: UserSessionResponse } | { kind: 'others' }

const DAY_MS = 24 * 60 * 60 * 1000

/** Relative within a day, then the date; the exact time is in the tooltip. */
function LastUsed({ at, now }: { at: string; now: number }) {
  const date = new Date(at)
  if (now - date.getTime() < DAY_MS) return <TimeAgo date={date} />
  return <span title={date.toLocaleString()}>{date.toLocaleDateString()}</span>
}

/** The caller's console sessions, with sign-out for each and for the rest. */
export function SessionsCard() {
  const queryClient = useQueryClient()
  const [page, setPage] = useState(1)
  const [pendingSignOut, setPendingSignOut] = useState<PendingSignOut | null>(
    null
  )
  const query = { page, page_size: PAGE_SIZE }
  const sessions = useQuery(listOwnSessionsOptions({ query }))
  useClampedPage(page, setPage, sessions.data?.total, PAGE_SIZE)
  const refresh = () => refreshOwnSessions(queryClient)

  const revokeOne = useMutation({
    ...revokeOwnSessionMutation(),
    onSuccess: () => {
      toast.success('Session signed out')
      setPendingSignOut(null)
      void refresh()
    },
    onError: (error) => {
      setPendingSignOut(null)
      toast.error('Could not sign out the session', {
        description: problemDetail(error, 'Try again in a moment.'),
      })
      // It may have ended elsewhere: then it leaves the list.
      void refresh()
    },
  })
  const revokeOthers = useMutation({
    ...revokeOtherOwnSessionsMutation(),
    onSuccess: (data) => {
      toast.success(
        data.sessions_revoked === 1
          ? 'Signed out 1 other session'
          : `Signed out ${data.sessions_revoked} other sessions`
      )
      setPendingSignOut(null)
      void refresh()
    },
    onError: (error) => {
      setPendingSignOut(null)
      toast.error('Could not sign out other sessions', {
        description: problemDetail(error, 'Try again in a moment.'),
      })
    },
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
        ) : sessions.isError && !sessions.data ? (
          <p className="text-sm text-destructive">
            {problemDetail(sessions.error, 'Could not load your sessions.')}
          </p>
        ) : (
          <SessionList refreshError={sessions.isError ? sessions.error : null}>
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
                  <div className="text-muted-foreground">
                    Last used{' '}
                    <LastUsed
                      at={session.last_seen_at}
                      now={sessions.dataUpdatedAt}
                    />
                  </div>
                </div>
                {session.current ? null : (
                  <Button
                    variant="outline"
                    size="sm"
                    disabled={revokeOne.isPending}
                    onClick={() => setPendingSignOut({ kind: 'one', session })}
                  >
                    Sign out
                  </Button>
                )}
              </li>
            ))}
          </SessionList>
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
          onClick={() => setPendingSignOut({ kind: 'others' })}
          disabled={revokeOthers.isPending || total <= 1}
        >
          {revokeOthers.isPending && (
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          )}
          Sign out others
        </Button>
      </CardContent>
      <ConfirmDeleteDialog
        open={pendingSignOut !== null}
        onOpenChange={(open) => !open && setPendingSignOut(null)}
        verb="Sign out"
        resourceType={pendingSignOut?.kind === 'one' ? 'the' : 'every session'}
        resourceName={
          pendingSignOut?.kind === 'one'
            ? `${sessionOrigin(pendingSignOut.session)} session`
            : 'but this browser'
        }
        consequences={
          pendingSignOut?.kind === 'one'
            ? sessionIssued(pendingSignOut.session)
            : 'Every other browser signed in as you has to sign in again.'
        }
        irreversible={false}
        isPending={revokeOne.isPending || revokeOthers.isPending}
        onConfirm={() => {
          if (pendingSignOut?.kind === 'one') {
            revokeOne.mutate({
              path: { session_id: pendingSignOut.session.id },
            })
          } else {
            revokeOthers.mutate({})
          }
        }}
      />
    </Card>
  )
}

/**
 * The session rows, kept on screen when a later refresh fails: the rows still
 * show what was last loaded, and the notice says it may be out of date.
 */
function SessionList({
  refreshError,
  children,
}: {
  refreshError: unknown
  children: ReactNode
}) {
  const detail = refreshError ? problemDetail(refreshError, '') : ''
  return (
    <div className="space-y-2">
      {refreshError ? (
        <div className="space-y-1 text-sm text-destructive">
          <p>Could not refresh your sessions.</p>
          {detail ? <p>{detail}</p> : null}
        </div>
      ) : null}
      <ul className="divide-y rounded-md border">{children}</ul>
    </div>
  )
}
