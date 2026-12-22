// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { previewProjectPostgresLoginOptions } from '@/api/client/@tanstack/react-query.gen'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { problemDetail } from '@/lib/api-problem'
import {
  previewDetails,
  previewLabel,
  previewNeedsAttention,
} from '@/lib/postgres-login-preview'
import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'

/** What the next deployment would do to each linked database. */
export function PostgresLoginPreview({ projectId }: { projectId: number }) {
  const [requested, setRequested] = useState(false)
  const preview = useQuery({
    ...previewProjectPostgresLoginOptions({ path: { project_id: projectId } }),
    enabled: requested,
    // Reads the database servers, so only when asked.
    staleTime: Infinity,
    refetchOnWindowFocus: false,
    retry: false,
  })

  return (
    <div className="space-y-3">
      <Button
        type="button"
        size="sm"
        variant="outline"
        disabled={preview.isFetching}
        onClick={() => {
          if (requested) void preview.refetch()
          else setRequested(true)
        }}
      >
        Check databases
      </Button>
      {requested && preview.isPending && <Skeleton className="h-12 w-full" />}
      {preview.isError && (
        <p role="alert" className="text-sm text-destructive">
          {problemDetail(preview.error, 'Could not check the databases.')}
        </p>
      )}
      {preview.data?.databases.length === 0 && (
        <p className="text-sm text-muted-foreground">
          No PostgreSQL service is linked to this project.
        </p>
      )}
      {preview.data && preview.data.databases.length > 0 && (
        <ul className="divide-y rounded-md border">
          {preview.data.databases.map((database) => (
            <li
              key={`${database.service_id}:${database.database}`}
              className="space-y-1 p-3 text-sm"
            >
              <div className="flex flex-wrap items-center gap-2">
                <span className="min-w-0 break-all font-mono">
                  {database.database}
                </span>
                <span className="text-muted-foreground">
                  {database.environment ?? 'All environments'} on{' '}
                  {database.service_name}
                </span>
                <Badge
                  className="ml-auto"
                  variant={
                    previewNeedsAttention(database.outcome)
                      ? 'destructive'
                      : 'secondary'
                  }
                >
                  {previewLabel(database.outcome)}
                </Badge>
              </div>
              {previewDetails(database).map((detail) => (
                <p key={detail} className="break-words text-muted-foreground">
                  {detail}
                </p>
              ))}
            </li>
          ))}
        </ul>
      )}
      {preview.data?.truncated && (
        <p className="text-sm text-muted-foreground">
          Some databases are not shown.
        </p>
      )}
    </div>
  )
}
