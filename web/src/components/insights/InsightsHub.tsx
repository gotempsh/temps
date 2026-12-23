// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from 'react-router'
import { Bookmark, MoreHorizontal } from 'lucide-react'
import {
  DataTable,
  type DataTableColumn,
  PageHeader,
  PageState,
  RecordLink,
  Status,
  fmtDateTime,
  useUrlState,
} from '@temps-sdk/ds'
import { toast } from 'sonner'
import {
  deleteSavedInsightMutation,
  listSavedInsightsOptions,
  listSavedInsightsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ProjectResponse,
  SavedInsightResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { ReadFailure } from '@/components/ui/read-failure'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { HUB_QUESTIONS } from './hub-questions'
import { SaveInsightDialog } from './SaveInsightButton'
import {
  SAVED_INSIGHT_KINDS,
  savedInsightHref,
  savedInsightKindLabel,
} from './saved-insight-href'
import { useInsightsCapabilities } from './useInsightsCapabilities'

const ALL_KINDS = '__all__'
const PAGE_SIZE = 20

function Questions({ project }: { project: ProjectResponse }) {
  const { capability, query } = useInsightsCapabilities(project.id)
  return (
    <section className="space-y-3" aria-label="Questions">
      <h3 className="text-sm font-semibold">Questions</h3>
      <div className="grid grid-cols-1 gap-3 md:grid-cols-2 lg:grid-cols-3">
        {HUB_QUESTIONS.map((q) => {
          const cap = capability(q.feature)
          return (
            <Link
              key={q.feature}
              to={`/projects/${project.slug}/${q.path}`}
              className="rounded-lg focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <Card className="h-full transition-colors hover:bg-muted/40">
                <CardContent className="flex h-full flex-col justify-between gap-3 p-4">
                  <p className="text-sm font-medium">{q.question}</p>
                  {query.isPending ? (
                    <Skeleton className="h-4 w-20" />
                  ) : cap?.ready === false ? (
                    <span title={cap.reason ?? undefined}>
                      <Status tone="idle" label="Needs setup" variant="dot" />
                    </span>
                  ) : (
                    <Status tone="ok" label="Ready" variant="dot" />
                  )}
                </CardContent>
              </Card>
            </Link>
          )
        })}
      </div>
    </section>
  )
}

function SavedInsights({
  project,
  now,
}: {
  project: ProjectResponse
  now: number
}) {
  const queryClient = useQueryClient()
  const { state, patch } = useUrlState<'kind' | 'page'>()
  const page = Math.max(1, Number(state.page) || 1)
  const kind = SAVED_INSIGHT_KINDS.find((k) => k.value === state.kind)?.value
  const [renaming, setRenaming] = useState<SavedInsightResponse | null>(null)
  const [deleting, setDeleting] = useState<SavedInsightResponse | null>(null)
  const list = useQuery(
    listSavedInsightsOptions({
      path: { project_id: project.id },
      query: { kind, page, page_size: PAGE_SIZE },
    })
  )
  const remove = useMutation({
    ...deleteSavedInsightMutation(),
    meta: { errorTitle: 'Could not delete the insight' },
    onSuccess: () => {
      toast.success(`Deleted “${deleting?.name ?? 'insight'}”`)
      setDeleting(null)
      void queryClient.invalidateQueries({
        queryKey: listSavedInsightsQueryKey({
          path: { project_id: project.id },
        }).slice(0, 1),
      })
    },
  })

  const columns: DataTableColumn<SavedInsightResponse>[] = [
    {
      key: 'name',
      header: 'Name',
      render: (insight) => {
        const href = savedInsightHref(insight.definition, project.slug, now)
        return (
          <div className="min-w-0">
            {href ? (
              <RecordLink to={href}>
                <span className="[overflow-wrap:anywhere] [word-break:normal]">
                  {insight.name}
                </span>
              </RecordLink>
            ) : (
              <span
                className="[overflow-wrap:anywhere]"
                title="No console page shows this report; it runs through the API."
              >
                {insight.name}
              </span>
            )}
            <p className="text-xs text-muted-foreground @md:hidden">
              {savedInsightKindLabel(insight.definition.kind)}
            </p>
          </div>
        )
      },
    },
    {
      key: 'kind',
      header: 'Kind',
      className: 'hidden @md:table-cell',
      render: (insight) => savedInsightKindLabel(insight.definition.kind),
    },
    {
      key: 'description',
      header: 'Description',
      className: 'hidden @xl:table-cell',
      render: (insight) => (
        <span className="line-clamp-2 text-muted-foreground">
          {insight.description ?? '—'}
        </span>
      ),
    },
    {
      key: 'created',
      header: 'Created',
      className: 'hidden @lg:table-cell',
      render: (insight) => fmtDateTime(insight.created_at),
    },
    {
      key: 'actions',
      header: <span className="sr-only">Actions</span>,
      render: (insight) => (
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button
              variant="ghost"
              size="icon"
              aria-label={`Actions for ${insight.name}`}
            >
              <MoreHorizontal className="size-4" aria-hidden />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            <DropdownMenuItem onSelect={() => setRenaming(insight)}>
              Rename
            </DropdownMenuItem>
            <DropdownMenuItem
              className="text-destructive"
              onSelect={() => setDeleting(insight)}
            >
              Delete
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      ),
    },
  ]

  let body
  if (list.error) {
    body = (
      <ReadFailure
        resource="Saved insights"
        error={list.error}
        onRetry={() => void list.refetch()}
        retrying={list.isFetching}
      />
    )
  } else if (list.data && list.data.total === 0 && !kind) {
    body = (
      <PageState
        variant="empty"
        icon={Bookmark}
        title="No saved insight yet"
        description="Save a report from its page to keep it here, like a funnel step's drop-off or what changed for a metric."
      />
    )
  } else {
    body = (
      <div className="@container space-y-3">
        <DataTable
          aria-label="Saved insights"
          columns={columns}
          rows={list.data?.items ?? []}
          rowKey={(insight) => String(insight.id)}
          isLoading={list.isLoading}
        />
        {list.data && list.data.total > PAGE_SIZE ? (
          <ResponsivePagination
            page={page}
            pageSize={PAGE_SIZE}
            total={list.data.total}
            totalPages={Math.max(1, list.data.total_pages)}
            onPageChange={(value) =>
              patch({ page: value > 1 ? String(value) : undefined })
            }
          />
        ) : null}
      </div>
    )
  }

  return (
    <section className="space-y-3" aria-label="Saved">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <h3 className="text-sm font-semibold">Saved</h3>
        <Select
          value={kind ?? ALL_KINDS}
          onValueChange={(value) =>
            patch({
              kind: value === ALL_KINDS ? undefined : value,
              page: undefined,
            })
          }
        >
          <SelectTrigger className="w-full sm:w-[180px]" aria-label="Kind">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={ALL_KINDS}>All kinds</SelectItem>
            {SAVED_INSIGHT_KINDS.map((k) => (
              <SelectItem key={k.value} value={k.value}>
                {k.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      {body}
      <SaveInsightDialog
        open={renaming !== null}
        onOpenChange={(open) => {
          if (!open) setRenaming(null)
        }}
        projectId={project.id}
        defaultName={renaming?.name ?? ''}
        existing={renaming ?? undefined}
      />
      <ConfirmDeleteDialog
        open={deleting !== null}
        onOpenChange={(open) => {
          if (!open) setDeleting(null)
        }}
        resourceType="saved insight"
        resourceName={deleting?.name ?? ''}
        consequences="The report it opens is not affected; only this saved shortcut goes."
        isPending={remove.isPending}
        onConfirm={() => {
          if (deleting)
            remove.mutate({
              path: { project_id: project.id, saved_insight_id: deleting.id },
            })
        }}
      />
    </section>
  )
}

/** `analytics/insights`: the questions analytics answers, and saved reports. */
export function InsightsHub({
  project,
  now,
}: {
  project: ProjectResponse
  now?: number
}) {
  const [clock] = useState(() => now ?? Date.now())
  return (
    <div className="w-full min-w-0 space-y-8">
      <PageHeader headingLevel="h2" title="Insights" />
      <Questions project={project} />
      <SavedInsights project={project} now={clock} />
    </div>
  )
}
