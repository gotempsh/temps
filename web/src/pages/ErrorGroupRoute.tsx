// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { PageState } from '@temps-sdk/ds'
import { SearchX } from 'lucide-react'
import { Link, Navigate, useLocation, useParams } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import {
  getErrorEventBySdkIdOptions,
  listErrorGroupsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import {
  matchShortId,
  parseSearchShortcut,
} from '@/components/error-tracking/search-shortcut'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { isVerifiedNotFound } from '@/lib/read-failure'
import { ErrorGroupDetail } from './ErrorGroupDetail'

/**
 * `errors/:errorGroupId` takes a group's number, its short ID or the event
 * ID an SDK returned: `errors/SHOP-12` and `errors/<32 hex>` are looked up
 * and the address is replaced with the issue's (or the event's), so an ID
 * pasted from a commit, a chat or an app's log opens it.
 */
export function ErrorGroupRoute({ project }: { project: ProjectResponse }) {
  const { errorGroupId = '' } = useParams<{ errorGroupId: string }>()
  // An SDK event ID first: 32 hex digits can all be decimal digits, and no
  // group number is that long.
  const shortcut = parseSearchShortcut(decodeURIComponent(errorGroupId))
  if (shortcut?.kind === 'event') {
    return <EventIdRedirect project={project} eventId={shortcut.eventId} />
  }
  if (/^\d+$/.test(errorGroupId)) {
    return <ErrorGroupDetail project={project} />
  }
  return <ShortIdRedirect project={project} param={errorGroupId} />
}

function AllIssues({ project }: { project: ProjectResponse }) {
  return (
    <Button asChild variant="outline">
      <Link to={`/projects/${project.slug}/errors`}>All issues</Link>
    </Button>
  )
}

/** Opens the event an SDK event ID names, in its issue. */
function EventIdRedirect({
  project,
  eventId,
}: {
  project: ProjectResponse
  eventId: string
}) {
  const location = useLocation()
  const lookup = useQuery({
    ...getErrorEventBySdkIdOptions({
      path: { project_id: project.id, event_id: eventId },
    }),
    retry: false,
  })
  if (lookup.isPending) {
    return (
      <div
        className="space-y-3"
        role="status"
        aria-label={`Looking up event ${eventId}`}
      >
        <Skeleton className="h-6 w-40" />
        <Skeleton className="h-8 w-2/3" />
      </div>
    )
  }
  if (lookup.isError) {
    if (isVerifiedNotFound(lookup.error)) {
      return (
        <PageState
          variant="empty"
          icon={SearchX}
          title={`No event ${eventId} in this project`}
          description="Events are found by SDK ID for 7 days after they arrive."
          action={<AllIssues project={project} />}
        />
      )
    }
    return (
      <ReadFailure
        resource={`Event ${eventId}`}
        error={lookup.error}
        onRetry={() => void lookup.refetch()}
        retrying={lookup.isFetching}
      />
    )
  }
  return (
    <Navigate
      replace
      to={`/projects/${project.slug}/errors/${lookup.data.group.id}/event/${lookup.data.event.id}${location.search}${location.hash}`}
    />
  )
}

function ShortIdRedirect({
  project,
  param,
}: {
  project: ProjectResponse
  param: string
}) {
  const location = useLocation()
  const shortcut = parseSearchShortcut(decodeURIComponent(param))
  const shortId = shortcut?.kind === 'short_id' ? shortcut.value : null
  const lookup = useQuery({
    ...listErrorGroupsOptions({
      path: { project_id: project.id },
      query: { search: shortId ?? '', page_size: 5 },
    }),
    enabled: shortId !== null,
    select: (data) => (shortId ? matchShortId(data.data, shortId) : null),
  })
  const allIssues = <AllIssues project={project} />
  if (shortId === null) {
    return (
      <PageState
        variant="empty"
        icon={SearchX}
        title={`No issue ${param} in this service`}
        action={allIssues}
      />
    )
  }
  if (lookup.isPending) {
    return (
      <div
        className="space-y-3"
        role="status"
        aria-label={`Looking up ${shortId}`}
      >
        <Skeleton className="h-6 w-40" />
        <Skeleton className="h-8 w-2/3" />
      </div>
    )
  }
  if (lookup.isError) {
    return (
      <ReadFailure
        resource={`Issue ${shortId}`}
        error={lookup.error}
        onRetry={() => void lookup.refetch()}
        retrying={lookup.isFetching}
      />
    )
  }
  if (!lookup.data) {
    return (
      <PageState
        variant="empty"
        icon={SearchX}
        title={`No issue ${shortId} in this service`}
        action={allIssues}
      />
    )
  }
  return (
    <Navigate
      replace
      to={`/projects/${project.slug}/errors/${lookup.data.id}${location.search}${location.hash}`}
    />
  )
}
