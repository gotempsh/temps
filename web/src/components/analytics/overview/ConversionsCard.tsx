// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Conversions on the analytics overview (ADR 109 D2).
 *
 * Lists every conversion goal with its conversions, conversion rate and
 * revenue in the selected period. Selecting one shows which sources, pages,
 * countries or devices its converting visitors came from. With no goals the
 * card stays, explains what a conversion is and offers to define one.
 */

import {
  deleteAnalyticsGoalMutation,
  getAnalyticsGoalBreakdownOptions,
  getAnalyticsGoalStatsOptions,
  listAnalyticsGoalsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  AnalyticsGoal,
  AnalyticsGoalBreakdownDimension,
  AnalyticsGoalStats,
  ProjectResponse,
} from '@/api/client/types.gen'
import { RankedList } from '@/components/data-display/RankedList'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { problemDetail } from '@/lib/api-problem'
import {
  BREAKDOWN_DIMENSIONS,
  describeGoal,
  formatRate,
  formatRevenue,
} from '@/lib/conversions'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { MoreHorizontal, Plus, Target } from 'lucide-react'
import { useState } from 'react'
import { Link, useNavigate } from 'react-router'
import { conversionsHref } from '@/lib/analytics-links'
import { analyticsAlertHref } from '@/lib/alert-analytics'
import { toast } from 'sonner'

const DOCS_URL = 'https://temps.sh/docs/analytics#conversions'

interface ConversionsCardProps {
  project: ProjectResponse
  startDate: Date | undefined
  endDate: Date | undefined
  environment: number | undefined
}

function useInvalidateConversions() {
  const queryClient = useQueryClient()
  return () =>
    Promise.all(
      [
        'listAnalyticsGoals',
        'getAnalyticsGoalStats',
        'getAnalyticsGoalBreakdown',
      ].map((id) => queryClient.invalidateQueries({ queryKey: [{ _id: id }] }))
    )
}

export function ConversionsCard({
  project,
  startDate,
  endDate,
  environment,
}: ConversionsCardProps) {
  const [selectedId, setSelectedId] = useState<number | null>(null)
  const [deleting, setDeleting] = useState<AnalyticsGoal | null>(null)
  const [dimension, setDimension] =
    useState<AnalyticsGoalBreakdownDimension>('channel')
  const invalidate = useInvalidateConversions()

  const goals = useQuery({
    ...listAnalyticsGoalsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    }),
  })
  const stats = useQuery({
    ...getAnalyticsGoalStatsOptions({
      path: { project_id: project.id },
      query: {
        start_date: startDate?.toISOString() ?? '',
        end_date: endDate?.toISOString() ?? '',
        environment_id: environment,
      },
    }),
    enabled: !!startDate && !!endDate,
  })

  const deleteGoal = useMutation({
    ...deleteAnalyticsGoalMutation(),
    onSuccess: async () => {
      toast.success(`Conversion "${deleting?.name}" deleted`)
      if (deleting?.id === selectedId) setSelectedId(null)
      setDeleting(null)
      await invalidate()
    },
    onError: (error) =>
      toast.error(problemDetail(error, 'Could not delete the conversion')),
  })

  const definitions = new Map(
    (goals.data?.items ?? []).map((goal) => [goal.id, goal])
  )
  const rows = stats.data?.goals ?? []
  const hasRevenue = rows.some((row) => row.revenue)
  const selected = rows.find((row) => row.goal_id === selectedId) ?? null

  const navigate = useNavigate()
  const openCreate = () => void navigate(`${conversionsHref(project.slug)}/new`)

  return (
    <Card>
      <CardHeader className="flex flex-row items-start justify-between gap-4 space-y-0">
        <div className="min-w-0">
          <CardTitle className="flex items-center gap-2">
            <Target className="h-4 w-4" aria-hidden="true" />
            Conversions
          </CardTitle>
          <CardDescription>
            Visitors who reached a goal, out of{' '}
            {(stats.data?.visitors ?? 0).toLocaleString('en-US')} visitors in
            this period
          </CardDescription>
        </div>
        <Button size="sm" variant="outline" onClick={openCreate}>
          <Plus className="h-4 w-4" aria-hidden="true" />
          <span className="max-sm:sr-only">Add conversion</span>
        </Button>
      </CardHeader>
      <CardContent className="space-y-4">
        <ConversionsBody
          isLoading={stats.isLoading || goals.isLoading}
          // Without the definitions, Edit and Delete would have nothing to act on.
          isError={stats.isError || goals.isError}
          rows={rows}
          hasRevenue={hasRevenue}
          selectedId={selectedId}
          onSelect={(id) => setSelectedId(id === selectedId ? null : id)}
          alertHref={(id) => analyticsAlertHref(project.slug, id)}
          onCreate={openCreate}
          onEdit={(id) => {
            const goal = definitionOrExplain(definitions, id)
            if (goal)
              void navigate(`${conversionsHref(project.slug)}/${goal.id}/edit`)
          }}
          onDelete={(id) => {
            const goal = definitionOrExplain(definitions, id)
            if (goal) setDeleting(goal)
          }}
          describe={(id) => {
            const goal = definitions.get(id)
            return goal ? describeGoal(goal) : ''
          }}
        />
        {selected && startDate && endDate && (
          <ConversionBreakdown
            projectId={project.id}
            goal={selected}
            dimension={dimension}
            onDimensionChange={setDimension}
            startDate={startDate}
            endDate={endDate}
            environment={environment}
          />
        )}
      </CardContent>

      <ConfirmDeleteDialog
        open={deleting !== null}
        onOpenChange={(open) => !open && setDeleting(null)}
        resourceType="conversion"
        resourceName={deleting?.name ?? ''}
        consequences="The conversion stops appearing in reports. Recorded events are kept, so defining it again brings its history back."
        isPending={deleteGoal.isPending}
        onConfirm={() =>
          deleting &&
          deleteGoal.mutate({
            path: { project_id: project.id, goal_id: deleting.id },
          })
        }
      />
    </Card>
  )
}

/**
 * The definition of a reported goal, or `undefined` after telling the user
 * why: a goal deleted elsewhere since the list loaded has stats but no
 * definition.
 */
function definitionOrExplain(
  definitions: Map<number, AnalyticsGoal>,
  id: number
): AnalyticsGoal | undefined {
  const goal = definitions.get(id)
  if (!goal) {
    toast.error(
      `Conversion ${id} is no longer defined. Refresh the page to see the current conversions.`
    )
  }
  return goal
}

interface ConversionsBodyProps {
  isLoading: boolean
  isError: boolean
  rows: AnalyticsGoalStats[]
  hasRevenue: boolean
  selectedId: number | null
  onSelect: (id: number) => void
  /** Opens a new alert rule on this goal's conversions. */
  alertHref: (id: number) => string
  onCreate: () => void
  onEdit: (id: number) => void
  onDelete: (id: number) => void
  describe: (id: number) => string
}

function ConversionsBody(props: ConversionsBodyProps) {
  if (props.isLoading) {
    return (
      <div className="space-y-3 py-2">
        {['a', 'b', 'c'].map((key) => (
          <Skeleton key={key} className="h-8 w-full" />
        ))}
      </div>
    )
  }
  if (props.isError) {
    return (
      <p className="py-4 text-sm text-muted-foreground">
        Conversions could not be loaded. Try refreshing the page.
      </p>
    )
  }
  if (props.rows.length === 0) {
    return (
      <div className="space-y-2 py-2 text-sm text-muted-foreground">
        <p>
          No conversions defined yet. A conversion is an event or a page that
          counts as success, for example the <code>signup</code> event or a
          visit to <code>/thank-you</code>. Temps then shows how many visitors
          reach it, the conversion rate, revenue, and where those visitors came
          from. It applies to events already recorded.
        </p>
        <div className="flex flex-wrap gap-x-4 gap-y-1">
          <Button
            variant="link"
            className="h-auto p-0"
            onClick={props.onCreate}
          >
            Define your first conversion
          </Button>
          <a
            className="text-primary hover:underline"
            href={DOCS_URL}
            target="_blank"
            rel="noreferrer"
          >
            How conversions work
          </a>
        </div>
      </div>
    )
  }
  return (
    <Table aria-label="Conversions">
      <TableHeader>
        <TableRow>
          <TableHead>Conversion</TableHead>
          <TableHead className="text-right">Visitors</TableHead>
          <TableHead className="text-right max-sm:hidden">Total</TableHead>
          <TableHead className="text-right">Rate</TableHead>
          {props.hasRevenue && (
            <TableHead className="text-right max-sm:hidden">Revenue</TableHead>
          )}
          <TableHead className="w-10">
            <span className="sr-only">Actions</span>
          </TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {props.rows.map((row) => (
          <TableRow
            key={row.goal_id}
            data-state={
              row.goal_id === props.selectedId ? 'selected' : undefined
            }
          >
            <TableCell className="min-w-0">
              <button
                type="button"
                className="text-left hover:underline"
                aria-expanded={row.goal_id === props.selectedId}
                onClick={() => props.onSelect(row.goal_id)}
              >
                <span className="font-medium">{row.name}</span>
                <span className="block text-xs text-muted-foreground">
                  {props.describe(row.goal_id)}
                </span>
              </button>
            </TableCell>
            <TableCell className="text-right tabular-nums">
              {row.unique_conversions.toLocaleString('en-US')}
            </TableCell>
            <TableCell className="text-right tabular-nums max-sm:hidden">
              {row.total_conversions.toLocaleString('en-US')}
            </TableCell>
            <TableCell className="text-right tabular-nums">
              {formatRate(row.conversion_rate)}
            </TableCell>
            {props.hasRevenue && (
              <TableCell className="text-right tabular-nums max-sm:hidden">
                {row.revenue
                  ? formatRevenue(row.revenue.total, row.revenue.currency)
                  : '—'}
              </TableCell>
            )}
            <TableCell>
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <Button
                    variant="ghost"
                    size="icon"
                    aria-label={`Actions for ${row.name}`}
                  >
                    <MoreHorizontal className="h-4 w-4" aria-hidden="true" />
                  </Button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="end">
                  <DropdownMenuItem onSelect={() => props.onEdit(row.goal_id)}>
                    Edit
                  </DropdownMenuItem>
                  <DropdownMenuItem asChild>
                    <Link to={props.alertHref(row.goal_id)}>Alert on goal</Link>
                  </DropdownMenuItem>
                  <DropdownMenuItem
                    className="text-destructive"
                    onSelect={() => props.onDelete(row.goal_id)}
                  >
                    Delete
                  </DropdownMenuItem>
                </DropdownMenuContent>
              </DropdownMenu>
            </TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  )
}

function ConversionBreakdown({
  projectId,
  goal,
  dimension,
  onDimensionChange,
  startDate,
  endDate,
  environment,
}: {
  projectId: number
  goal: AnalyticsGoalStats
  dimension: AnalyticsGoalBreakdownDimension
  onDimensionChange: (dimension: AnalyticsGoalBreakdownDimension) => void
  startDate: Date
  endDate: Date
  environment: number | undefined
}) {
  const breakdown = useQuery({
    ...getAnalyticsGoalBreakdownOptions({
      path: { project_id: projectId, goal_id: goal.goal_id },
      query: {
        dimension,
        start_date: startDate.toISOString(),
        end_date: endDate.toISOString(),
        environment_id: environment,
        limit: 10,
      },
    }),
  })
  const label =
    BREAKDOWN_DIMENSIONS.find((d) => d.value === dimension)?.label ?? dimension

  return (
    <section className="space-y-3" aria-label={`${goal.name} by ${label}`}>
      <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <h3 className="text-sm font-medium">
          Visitors who converted on {goal.name}, by {label.toLowerCase()}
        </h3>
        <Select
          value={dimension}
          onValueChange={(value) =>
            onDimensionChange(value as AnalyticsGoalBreakdownDimension)
          }
        >
          <SelectTrigger className="w-full sm:w-[200px]" aria-label="Group by">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {BREAKDOWN_DIMENSIONS.map((d) => (
              <SelectItem key={d.value} value={d.value}>
                {d.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      {breakdown.isLoading ? (
        <Skeleton className="h-24 w-full" />
      ) : breakdown.isError ? (
        <p className="text-sm text-muted-foreground">
          The breakdown could not be loaded.
        </p>
      ) : (breakdown.data?.items.length ?? 0) === 0 ? (
        <p className="text-sm text-muted-foreground">
          No visitor converted on {goal.name} in this period.
        </p>
      ) : (
        <RankedList
          label={`${goal.name} by ${label}`}
          items={(breakdown.data?.items ?? []).map((row) => ({
            id: row.value ?? '(not set)',
            title: row.value ?? '(not set)',
            facts: [
              {
                label: 'Converted',
                value: row.unique_conversions.toLocaleString('en-US'),
              },
              {
                label: 'Total',
                value: row.total_conversions.toLocaleString('en-US'),
              },
              {
                label: 'Visitors',
                value: row.visitors.toLocaleString('en-US'),
              },
              { label: 'Rate', value: formatRate(row.conversion_rate) },
              ...(row.revenue
                ? [
                    {
                      label: 'Revenue',
                      value: formatRevenue(
                        row.revenue.total,
                        row.revenue.currency
                      ),
                    },
                  ]
                : []),
            ],
          }))}
        />
      )}
    </section>
  )
}
