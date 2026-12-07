// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { FileCode2, Trash2 } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import type { ProguardMappingResponse } from '@/api/client'
import {
  deleteProguardMappingMutation,
  listProguardMappingsOptions,
  listProguardMappingsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { CopyButton } from '@/components/ui/copy-button'
import { EmptyState } from '@/components/ui/empty-state'
import { ReadFailure } from '@/components/ui/read-failure'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { queryKeyPrefix } from '@/lib/refresh'
import { formatBytesBinary } from '@/lib/server-monitoring'

const PAGE_SIZE = 20

/**
 * The mappings stored for a project, newest first, with the limits the
 * server applies. Delete is offered only to those who may change the
 * project.
 */
export function ProguardMappingList({
  projectId,
  canDelete,
  pollMs,
}: {
  projectId: number
  canDelete: boolean
  /** Poll while a crash waits for a mapping, so it shows up here too. */
  pollMs: number | false
}) {
  const queryClient = useQueryClient()
  const [page, setPage] = useState(1)
  const [toDelete, setToDelete] = useState<ProguardMappingResponse | null>(null)
  const list = useQuery({
    ...listProguardMappingsOptions({
      path: { project_id: projectId },
      query: { page, page_size: PAGE_SIZE },
    }),
    refetchInterval: pollMs,
    placeholderData: (previous) => previous,
  })
  const remove = useMutation({
    ...deleteProguardMappingMutation(),
    meta: { errorTitle: 'Failed to delete the mapping' },
    onSuccess: (_, variables) => {
      toast.success(
        `Deleted mapping ${toDelete?.uuid ?? variables.path.mapping_id}`
      )
      void queryClient.invalidateQueries({
        queryKey: queryKeyPrefix(listProguardMappingsQueryKey, {
          path: { project_id: projectId },
        }),
      })
    },
    onSettled: () => setToDelete(null),
  })

  if (list.isError && !list.data) {
    return (
      <ReadFailure
        resource="ProGuard mappings"
        error={list.error}
        onRetry={() => void list.refetch()}
        retrying={list.isFetching}
      />
    )
  }
  if (!list.data) {
    return (
      <div className="space-y-2" role="status" aria-label="Loading mappings">
        {['pm-1', 'pm-2', 'pm-3'].map((key) => (
          <Skeleton key={key} className="h-10 w-full" />
        ))}
      </div>
    )
  }
  // A failed refresh keeps the last rows on screen and says they are stale.
  const stale = list.isError && (
    <ReadFailure
      resource="ProGuard mappings"
      error={list.error}
      cached
      onRetry={() => void list.refetch()}
      retrying={list.isFetching}
    />
  )
  if (list.data.total_count === 0) {
    return (
      <div className="space-y-3">
        {stale}
        <EmptyState
          size="compact"
          icon={FileCode2}
          title="No mappings uploaded yet"
          description="Android and JVM crashes show obfuscated names until one is uploaded."
        />
      </div>
    )
  }
  const totalPages = Math.max(1, Math.ceil(list.data.total_count / PAGE_SIZE))
  return (
    <div className="space-y-3">
      {stale}
      <div className="@container">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>UUID</TableHead>
              <TableHead className="hidden @xl:table-cell">Name</TableHead>
              <TableHead className="hidden text-right @xl:table-cell">
                Size
              </TableHead>
              <TableHead className="hidden @xl:table-cell">Uploaded</TableHead>
              {canDelete && (
                <TableHead className="w-10">
                  <span className="sr-only">Actions</span>
                </TableHead>
              )}
            </TableRow>
          </TableHeader>
          <TableBody>
            {list.data.data.map((mapping) => (
              <TableRow key={mapping.id}>
                <TableCell className="min-w-0">
                  <div className="flex items-center gap-1">
                    <span className="font-mono text-xs [overflow-wrap:anywhere]">
                      {mapping.uuid}
                    </span>
                    <CopyButton
                      value={mapping.uuid}
                      minimal
                      label="Copy mapping UUID"
                      className="h-6 w-6 p-0"
                    />
                  </div>
                  <p className="mt-1 text-xs text-muted-foreground @xl:hidden">
                    {formatBytesBinary(mapping.size_bytes)} ·{' '}
                    <TimeAgo date={mapping.created_at} />
                  </p>
                </TableCell>
                <TableCell className="hidden text-sm @xl:table-cell [overflow-wrap:anywhere]">
                  {mapping.name || '—'}
                </TableCell>
                <TableCell className="hidden text-right tabular-nums @xl:table-cell">
                  {formatBytesBinary(mapping.size_bytes)}
                </TableCell>
                <TableCell className="hidden text-sm text-muted-foreground @xl:table-cell">
                  <TimeAgo date={mapping.created_at} />
                </TableCell>
                {canDelete && (
                  <TableCell>
                    <Button
                      type="button"
                      variant="ghost"
                      size="icon"
                      className="h-8 w-8 text-muted-foreground hover:text-destructive"
                      aria-label={`Delete mapping ${mapping.uuid}`}
                      onClick={() => setToDelete(mapping)}
                    >
                      <Trash2 className="h-4 w-4" />
                    </Button>
                  </TableCell>
                )}
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
      <ResponsivePagination
        page={page}
        pageSize={PAGE_SIZE}
        total={list.data.total_count}
        totalPages={totalPages}
        onPageChange={setPage}
        ariaLabel="Mapping pages"
      />
      <ConfirmDeleteDialog
        open={toDelete !== null}
        onOpenChange={(open) => {
          if (!open) setToDelete(null)
        }}
        resourceType="mapping"
        resourceName={toDelete?.uuid ?? ''}
        consequences="Crashes from this build are no longer deobfuscated until the mapping is uploaded again."
        isPending={remove.isPending}
        onConfirm={() => {
          if (!toDelete) return
          remove.mutate({
            path: { project_id: projectId, mapping_id: toDelete.id },
          })
        }}
      />
    </div>
  )
}
