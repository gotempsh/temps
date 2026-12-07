// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { PageState } from '@temps-sdk/ds'
import { SearchX } from 'lucide-react'
import { Link, Navigate, useLocation, useParams } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { listErrorGroupsOptions } from '@/api/client/@tanstack/react-query.gen'
import {
  matchShortId,
  parseSearchShortcut,
} from '@/components/error-tracking/search-shortcut'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { ErrorGroupDetail } from './ErrorGroupDetail'

/**
 * `errors/:errorGroupId` takes a group's number or its short ID: `errors/
 * SHOP-12` looks the short ID up and replaces the address with the group's,
 * so a short ID pasted from a commit or a chat opens the issue.
 */
export function ErrorGroupRoute({ project }: { project: ProjectResponse }) {
  const { errorGroupId = '' } = useParams<{ errorGroupId: string }>()
  if (/^\d+$/.test(errorGroupId)) {
    return <ErrorGroupDetail project={project} />
  }
  return <ShortIdRedirect project={project} param={errorGroupId} />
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
  const allIssues = (
    <Button asChild variant="outline">
      <Link to={`/projects/${project.slug}/errors`}>All issues</Link>
    </Button>
  )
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
      <div className="space-y-3" role="status" aria-label={`Looking up ${shortId}`}>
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
