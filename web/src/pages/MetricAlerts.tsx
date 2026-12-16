// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageHeader } from '@/components/layout/PageContainer'
import { ProjectResponse } from '@/api/client'
import {
  listAlertsOptions,
  listAnalyticsGoalsOptions,
  deleteAlertMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { analyticsSourceLabel } from '@/lib/alert-analytics'
import type { OtelMetricAlertRuleResponse } from '@/api/client'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { CreateActionButton } from '@/components/ui/create-action-button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { EmptyState } from '@/components/ui/empty-state'
import { Skeleton } from '@/components/ui/skeleton'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  Bell,
  ChevronRight,
  MoreVertical,
  Pencil,
  Plus,
  RefreshCw,
  Trash2,
} from 'lucide-react'
import { useState } from 'react'
import { useNavigate } from 'react-router'
import { toast } from 'sonner'
import { getErrorMessage } from '@/utils/errorHandling'
import {
  AlertStateBadge,
  alertSummary,
  StatusDot,
} from '@/components/metrics/alert-format'
import { ruleStatus, statusRank } from '@/components/metrics/alert-status'
import { SuggestAlertsButton } from '@/components/metrics/SuggestAlertsButton'

interface MetricAlertsProps {
  project: ProjectResponse
}

export default function MetricAlerts({ project }: MetricAlertsProps) {
  usePageTitle(`Alerts · ${project.name}`)
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const [pendingDelete, setPendingDelete] =
    useState<OtelMetricAlertRuleResponse | null>(null)

  const alertsQuery = useQuery({
    ...listAlertsOptions({ query: { project_id: project.id } }),
    enabled: !!project.id,
  })

  const deleteMutation = useMutation({
    ...deleteAlertMutation(),
    meta: { errorTitle: 'Failed to delete alert rule' },
    onSuccess: () => {
      toast.success('Alert rule deleted')
      queryClient.invalidateQueries({
        predicate: (query) =>
          (query.queryKey[0] as Record<string, unknown>)?._id === 'listAlerts',
      })
      setPendingDelete(null)
    },
  })

  // Worst-first: firing-critical → firing-warning → unknown → ok, then by name.
  const alerts = [...(alertsQuery.data?.data ?? [])].sort(
    (a, b) =>
      statusRank(ruleStatus(a)) - statusRank(ruleStatus(b)) ||
      a.name.localeCompare(b.name)
  )
  // Goal names for rules that alert on a goal's conversions.
  const watchesGoals = alerts.some(
    (rule) =>
      rule.source.kind === 'analytics' && rule.source.series === 'conversions'
  )
  const goalsQuery = useQuery({
    ...listAnalyticsGoalsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    }),
    enabled: watchesGoals,
  })
  const goalName = (id: number) =>
    goalsQuery.data?.items.find((goal) => goal.id === id)?.name

  const goToNew = () => navigate('new')

  return (
    <div className="flex w-full flex-col gap-4">
      <PageHeader
        title="Metric alerts"
        description={`Threshold alerts on metrics, log searches, website visitors and conversions for ${project.name}.`}
        actions={
          <>
            <SuggestAlertsButton
              projectId={project.id}
              projectSlug={project.slug}
              projectName={project.name}
            />
            <CreateActionButton
              size="sm"
              onClick={goToNew}
              label="New alert"
              icon={<Plus className="size-4" />}
              className="gap-1.5"
            />
          </>
        }
      />

      {alertsQuery.isPending ? (
        <div className="flex flex-col gap-1">
          {[0, 1, 2].map((i) => (
            <Skeleton key={i} className="h-14 w-full rounded-lg" />
          ))}
        </div>
      ) : alertsQuery.isError ? (
        <div className="rounded-lg border border-border bg-card p-4">
          <EmptyState
            icon={Bell}
            title="Failed to load alerts"
            description={`Could not fetch alert rules for ${project.name}: ${getErrorMessage(
              alertsQuery.error,
              'the request failed'
            )}`}
            action={
              <Button
                size="sm"
                variant="outline"
                onClick={() => alertsQuery.refetch()}
                disabled={alertsQuery.isFetching}
                className="gap-1.5"
              >
                <RefreshCw
                  className={
                    alertsQuery.isFetching ? 'size-4 animate-spin' : 'size-4'
                  }
                />
                Retry
              </Button>
            }
          />
        </div>
      ) : alerts.length === 0 ? (
        <div className="rounded-lg border border-border bg-card p-4">
          <EmptyState
            icon={Bell}
            title="No alert rules yet"
            description="Create an alert to get notified when a metric, a log search, website visitors or conversions cross a threshold. Alerts evaluate on a schedule and fire through your configured notification channels."
            action={
              <Button size="sm" onClick={goToNew} className="gap-1.5">
                <Plus className="size-4" />
                New alert
              </Button>
            }
          />
        </div>
      ) : (
        <div className="flex flex-col">
          {alerts.map((rule) => (
            <AlertRow
              key={rule.id}
              rule={rule}
              subject={analyticsSourceLabel(rule.source, goalName)}
              onEdit={() => navigate(`${rule.id}/edit`)}
              onDelete={() => setPendingDelete(rule)}
            />
          ))}
        </div>
      )}

      <ConfirmDeleteDialog
        open={pendingDelete !== null}
        onOpenChange={(open) => {
          if (!open) setPendingDelete(null)
        }}
        resourceType="alert rule"
        resourceName={pendingDelete?.name ?? ''}
        consequences={`${project.name} stops being monitored for this rule and no longer receives its alerts.`}
        isPending={deleteMutation.isPending}
        onConfirm={() => {
          if (pendingDelete) {
            deleteMutation.mutate({
              path: { id: pendingDelete.id },
              query: { project_id: project.id },
            })
          }
        }}
      />
    </div>
  )
}

function AlertRow({
  rule,
  subject,
  onEdit,
  onDelete,
}: {
  rule: OtelMetricAlertRuleResponse
  subject: string | null
  onEdit: () => void
  onDelete: () => void
}) {
  return (
    <div className="group flex items-center gap-3 rounded-lg px-2 py-2.5 transition hover:bg-muted/50">
      <StatusDot
        level={ruleStatus(rule)}
        pulse
        className="ml-1"
        title={`Status: ${rule.last_state}`}
      />
      <button
        type="button"
        onClick={onEdit}
        className="flex min-w-0 flex-1 items-center gap-3 text-left"
      >
        <div className="flex size-8 shrink-0 items-center justify-center rounded-md bg-muted text-muted-foreground">
          <Bell className="size-4" />
        </div>
        <div className="flex min-w-0 flex-col">
          <div className="flex items-center gap-2">
            <span className="truncate text-sm font-medium">{rule.name}</span>
            {!rule.enabled && (
              <span className="shrink-0 text-[10px] uppercase tracking-wide text-muted-foreground">
                disabled
              </span>
            )}
          </div>
          <span className="truncate font-mono text-xs text-muted-foreground">
            {alertSummary(rule, subject)}
          </span>
        </div>
      </button>

      <AlertStateBadge
        state={rule.last_state}
        firingSeriesCount={
          rule.dynamic_alerts ? (rule.firing_series ?? []).length : undefined
        }
      />

      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button
            variant="ghost"
            size="icon"
            className="size-8 shrink-0"
            aria-label="Alert actions"
          >
            <MoreVertical className="size-4" />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuItem onClick={onEdit}>
            <Pencil className="size-4" />
            Edit
          </DropdownMenuItem>
          <DropdownMenuItem
            onClick={onDelete}
            className="text-rose-700 dark:text-rose-500 focus:text-rose-500"
          >
            <Trash2 className="size-4" />
            Delete
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>

      <ChevronRight className="size-4 shrink-0 text-muted-foreground" />
    </div>
  )
}
