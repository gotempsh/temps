// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { getEnvironmentReachabilityOptions } from '@/api/client/@tanstack/react-query.gen'
import { Badge } from '@/components/ui/badge'
import { Skeleton } from '@/components/ui/skeleton'
import { displayUrl } from '@/lib/deployment-url'
import { extentLabel, isOnServerComputer } from '@/lib/reach-summary'
import { reachabilityHeadline } from '@/lib/reachability'

/**
 * How far an environment reaches right now, in one line: the same words as
 * its addresses on the Domains page. Says nothing while it is not known.
 */
export function ReachNow({
  projectId,
  environmentId,
}: {
  projectId: number
  environmentId: number
}) {
  const reachability = useQuery({
    ...getEnvironmentReachabilityOptions({
      path: { project_id: projectId, environment_id: environmentId },
    }),
    staleTime: 30_000,
    retry: false,
  })
  if (reachability.isPending)
    return <Skeleton className="h-5 w-64 max-w-full" />
  if (!reachability.data?.deployed) return null
  const headline = reachabilityHeadline(reachability.data)
  switch (headline.kind) {
    case 'public':
      return (
        <Line
          label="Reachable"
          variant="success-subtle"
          url={headline.url}
          note="Open from the internet"
        />
      )
    case 'private':
      return (
        <Line
          label={extentLabel('network') ?? ''}
          variant="success-subtle"
          url={headline.url}
          note={headline.network ? `${headline.network} only` : undefined}
        />
      )
    case 'inside': {
      const usable = headline.extent === 'network' || isOnServerComputer()
      return (
        <Line
          label={extentLabel(headline.extent) ?? ''}
          variant={usable ? 'success-subtle' : 'neutral-subtle'}
          url={headline.url}
          linked={usable}
          note="Not open from the internet"
        />
      )
    }
    case 'lost_internet':
      return (
        <Line
          label="Not reachable from the internet"
          variant="destructive-subtle"
          note={extentLabel(headline.opens)}
        />
      )
    case 'not_reachable':
      return <Line label="Not reachable" variant="destructive-subtle" />
    case 'checking':
    case 'unknown':
      return null
  }
}

function Line({
  label,
  variant,
  url,
  linked = true,
  note,
}: {
  label: string
  variant: 'success-subtle' | 'neutral-subtle' | 'destructive-subtle'
  url?: string
  /** Whether the address opens from where the reader sits. */
  linked?: boolean
  note?: string
}) {
  return (
    <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-sm">
      <Badge variant={variant}>{label}</Badge>
      {url &&
        (linked ? (
          <a
            href={url}
            target="_blank"
            rel="noreferrer"
            className="font-medium [overflow-wrap:anywhere] underline-offset-4 hover:underline"
          >
            {displayUrl(url)}
          </a>
        ) : (
          <span className="[overflow-wrap:anywhere]">{displayUrl(url)}</span>
        ))}
      {note && <span className="text-xs text-muted-foreground">{note}</span>}
    </div>
  )
}
