// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { incidentImpactHref } from '@/components/insights/reports/incident-impact-params'
import {
  acknowledgeAlarmMutation,
  getProjectAlarmsSummaryOptions,
  getProjectAlarmsSummaryQueryKey,
  getProjectsOptions,
  listProjectAlarmsOptions,
  listProjectAlarmsQueryKey,
  resolveAlarmMutation,
  silenceAlarmMutation,
  unsilenceAlarmMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { RefreshButton } from '@/components/ui/refresh-button'
import { queryKeyPrefix } from '@/lib/refresh'
import { bulkUpdateProjectAlarms } from '@/api/client'
import type {
  AlarmResponse,
  BulkAlarmActionRequest,
  BulkAlarmRequest,
} from '@/api/client/types.gen'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { PageHeader } from '@/components/layout/PageContainer'
import { AlarmNotificationNote } from '@/components/alarms/AlarmNotificationNote'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import { Card, CardContent } from '@/components/ui/card'
import { Checkbox } from '@/components/ui/checkbox'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { EmptyState } from '@/components/ui/empty-state'
import { RecoveryActionDialog } from '@/components/monitoring/RecoveryActionDialog'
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
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import {
  alarmQuickAction,
  alarmScopeLinks,
  type AlarmQuickAction,
} from '@/lib/alarm-actions'
import type { RecoveryAction } from '@/lib/recovery-actions'
import { cn } from '@/lib/utils'
import { getErrorMessage } from '@/utils/errorHandling'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { format, formatDistanceToNow } from 'date-fns'
import {
  AlarmClock,
  BellOff,
  Check,
  CheckCircle2,
  RotateCw,
  Sparkles,
  X,
} from 'lucide-react'
import { useEffect, useMemo, useState } from 'react'
import { Link, useSearchParams } from 'react-router'
import { toast } from 'sonner'
import {
  actionAppliesTo,
  type AlarmSelection,
  bulkRequestFor,
  canSelectAllMatching,
  EMPTY_SELECTION,
  isRowSelected,
  isSelectable,
  pageCheckState,
  pruneSelection,
  selectableIds,
  selectionCount,
  toggleRow,
  togglePage,
} from './alarmBulkSelection'
import { scrollElementIntoView } from '@/lib/scroll-to-element'

const SILENCE_OPTIONS = [
  { label: '1 hour', hours: 1 },
  { label: '4 hours', hours: 4 },
  { label: '24 hours', hours: 24 },
  { label: '7 days', hours: 24 * 7 },
] as const

const PAGE_SIZE = 20
const ALL = '__all__'

/**
 * Follow-up requests allowed for one "all matching" action. The server
 * changes at most 1000 alarms per request and reports how many remain, so
 * this clears up to 20k before asking the user to run it again instead of
 * looping forever against a source that keeps firing.
 */
const MAX_BULK_ROUNDS = 20

interface BulkTotals {
  updated: number
  skipped: number
  remaining: number
}

function bulkSuccessMessage(
  action: BulkAlarmActionRequest,
  totals: BulkTotals
): string {
  const verb = action === 'acknowledge' ? 'Acknowledged' : 'Resolved'
  if (totals.updated === 0) {
    return action === 'acknowledge'
      ? 'No firing alarms to acknowledge'
      : 'No active alarms to resolve'
  }
  return `${verb} ${totals.updated} alarm${totals.updated === 1 ? '' : 's'}`
}

function selectionLabel(selection: AlarmSelection): string {
  const count = selectionCount(selection)
  if (count == null) return 'All active alarms matching the current filters'
  return `${count} selected`
}

// ── Display helpers (no IFEs in JSX) ──────────────────────────────────────

function humanizeType(alarmType: string): string {
  return alarmType
    .split('_')
    .map((w) => w.charAt(0).toUpperCase() + w.slice(1))
    .join(' ')
}

function severityBadge(severity: string) {
  switch (severity) {
    case 'critical':
      return <Badge variant="destructive">Critical</Badge>
    case 'warning':
      return (
        <Badge className="border-transparent bg-amber-500/15 text-amber-800 hover:bg-amber-500/25 dark:text-amber-400">
          Warning
        </Badge>
      )
    default:
      return <Badge variant="outline">Info</Badge>
  }
}

function statusBadge(status: string) {
  switch (status) {
    case 'firing':
      return (
        <Badge className="border-transparent bg-destructive/10 text-destructive hover:bg-destructive/20">
          <span className="mr-1 inline-block size-1.5 rounded-full bg-destructive" />
          Firing
        </Badge>
      )
    case 'acknowledged':
      return <Badge variant="secondary">Acknowledged</Badge>
    default:
      return (
        <Badge variant="outline" className="text-muted-foreground">
          Resolved
        </Badge>
      )
  }
}

// A silence only mutes an alarm that is still open: once it is resolved the
// backend lets the next breach alarm again, so don't advertise a mute that no
// longer applies.
function isSilenced(alarm: AlarmResponse): boolean {
  return (
    alarm.status !== 'resolved' &&
    !!alarm.silenced_until &&
    new Date(alarm.silenced_until).getTime() > Date.now()
  )
}

/** The alarm's scope, each part linked to the resource that fired. */
function AlarmScope({
  alarm,
  projectSlug,
}: {
  alarm: AlarmResponse
  projectSlug: string | undefined
}) {
  const links = alarmScopeLinks(alarm, projectSlug)
  return (
    <span className="flex flex-wrap gap-x-1.5 gap-y-0.5">
      {links.map((link, index) => (
        <span key={link.label} className="inline-flex items-center gap-1.5">
          {index > 0 && <span aria-hidden="true">·</span>}
          {link.href ? (
            <Link
              to={link.href}
              className="underline-offset-2 hover:text-foreground hover:underline"
            >
              {link.label}
            </Link>
          ) : (
            link.label
          )}
        </span>
      ))}
    </span>
  )
}

function AlarmRowQuickAction({
  alarm,
  projectSlug,
  disabled,
  onRun,
}: {
  alarm: AlarmResponse
  projectSlug: string | undefined
  disabled: boolean
  onRun: (action: Exclude<AlarmQuickAction, { kind: 'autofix' }>) => void
}) {
  const action = alarmQuickAction(alarm, projectSlug)
  if (!action) return null
  return <QuickActionButton action={action} disabled={disabled} onRun={onRun} />
}

/** The type-specific fix for an alarm row (restart, redeploy, autofix). */
function QuickActionButton({
  action,
  disabled,
  onRun,
}: {
  action: AlarmQuickAction
  disabled: boolean
  onRun: (action: Exclude<AlarmQuickAction, { kind: 'autofix' }>) => void
}) {
  if (action.kind === 'autofix') {
    return (
      <Button variant="outline" size="sm" asChild>
        <Link to={action.href}>
          <Sparkles className="mr-1 h-3.5 w-3.5" />
          Autofix
        </Link>
      </Button>
    )
  }
  return (
    <Button
      variant="outline"
      size="sm"
      disabled={disabled}
      onClick={() => onRun(action)}
    >
      <RotateCw className="mr-1 h-3.5 w-3.5" />
      {action.kind === 'restart_container' ? 'Restart' : 'Redeploy'}
    </Button>
  )
}

// ── Page ────────────────────────────────────────────────────────────────────

export function Alarms({ embedded = false }: { embedded?: boolean } = {}) {
  const { setBreadcrumbs } = useBreadcrumbs()
  const queryClient = useQueryClient()
  usePageTitle('Alarms')

  useEffect(() => {
    setBreadcrumbs([{ label: 'Monitoring & alerts' }, { label: 'Alarms' }])
  }, [setBreadcrumbs])

  // Deep-link support (e.g. from an alert rule's per-series "View" link):
  // `?project_id=` seeds the project selector so the target alarm is in scope,
  // and `?alarm_id=` scrolls the matching row into view and highlights it.
  const [searchParams] = useSearchParams()
  const deepLinkAlarmId = useMemo(() => {
    const raw = searchParams.get('alarm_id')
    const n = raw ? Number(raw) : NaN
    return Number.isFinite(n) ? n : null
  }, [searchParams])

  const [selectedProjectId, setSelectedProjectId] = useState<number | null>(
    () => {
      const raw = searchParams.get('project_id')
      const n = raw ? Number(raw) : NaN
      return Number.isFinite(n) ? n : null
    }
  )
  const [status, setStatus] = useState<string>(ALL)
  const [severity, setSeverity] = useState<string>(ALL)
  const [alarmType, setAlarmType] = useState<string>(ALL)
  const [page, setPage] = useState(1)
  const [rawSelection, setSelection] = useState<AlarmSelection>(EMPTY_SELECTION)
  // Filter-wide actions can touch alarms on other pages, so they are
  // confirmed first; explicit row selections run immediately.
  const [confirmAction, setConfirmAction] =
    useState<BulkAlarmActionRequest | null>(null)

  const {
    data: projectsData,
    isLoading: projectsLoading,
    error: projectsError,
    refetch: refetchProjects,
    isFetching: projectsFetching,
  } = useQuery(getProjectsOptions({ query: { per_page: 100 } }))
  const projects = useMemo(() => projectsData?.projects ?? [], [projectsData])
  const effectiveProjectId = selectedProjectId ?? projects[0]?.id ?? null
  const effectiveProject = projects.find(
    (project) => project.id === effectiveProjectId
  )
  // The confirmation for a row's restart/redeploy action, if one is open.
  const [recoveryAction, setRecoveryAction] = useState<RecoveryAction | null>(
    null
  )
  const runQuickAction = (
    action: Exclude<AlarmQuickAction, { kind: 'autofix' }>
  ) => {
    if (!effectiveProject) return
    setRecoveryAction(
      action.kind === 'restart_container'
        ? {
            kind: 'restart_container',
            projectId: effectiveProject.id,
            environmentId: action.environmentId,
            containerId: action.containerId,
            containerName: action.containerName,
          }
        : {
            kind: 'redeploy',
            projectId: effectiveProject.id,
            sourceType: effectiveProject.source_type,
            deploymentId: action.deploymentId,
          }
    )
  }
  const hasProject = effectiveProjectId != null
  const projectPath = { project_id: effectiveProjectId ?? 0 }

  const selectProject = (projectId: number) => {
    setSelectedProjectId(projectId)
    setPage(1)
  }

  const selectStatus = (value: string) => {
    setStatus(value)
    setPage(1)
  }

  const selectSeverity = (value: string) => {
    setSeverity(value)
    setPage(1)
  }

  const selectAlarmType = (value: string) => {
    setAlarmType(value)
    setPage(1)
  }

  const { data: summary } = useQuery({
    ...getProjectAlarmsSummaryOptions({ path: projectPath }),
    enabled: hasProject,
    refetchInterval: 30_000,
  })

  const { data, isLoading: alarmsLoading } = useQuery({
    ...listProjectAlarmsOptions({
      path: projectPath,
      query: {
        page,
        page_size: PAGE_SIZE,
        status: status === ALL ? undefined : status,
        severity: severity === ALL ? undefined : severity,
        alarm_type: alarmType === ALL ? undefined : alarmType,
      },
    }),
    enabled: hasProject,
    refetchInterval: 30_000,
  })

  // Available type filters derived from what actually fired (summary.by_type).
  const typeOptions = useMemo(() => {
    return Object.keys(summary?.by_type ?? {}).sort()
  }, [summary])

  const invalidate = (path: { project_id: number } = projectPath) => {
    // Built from `path` only (no `query`) so partial matching invalidates
    // every page/filter variant for this project, not just the current one.
    queryClient.invalidateQueries({
      queryKey: listProjectAlarmsQueryKey({ path }),
    })
    queryClient.invalidateQueries({
      queryKey: getProjectAlarmsSummaryQueryKey({ path }),
    })
  }

  const acknowledge = useMutation({
    ...acknowledgeAlarmMutation(),
    onSuccess: () => {
      toast.success('Alarm acknowledged')
      invalidate()
    },
    onError: (err) =>
      toast.error(`Failed to acknowledge: ${getErrorMessage(err)}`),
  })

  const resolve = useMutation({
    ...resolveAlarmMutation(),
    onSuccess: () => {
      toast.success('Alarm resolved')
      invalidate()
    },
    onError: (err) => toast.error(`Failed to resolve: ${getErrorMessage(err)}`),
  })

  const silence = useMutation({
    ...silenceAlarmMutation(),
    onSuccess: (_data, variables) => {
      const hours = variables.body?.duration_hours ?? 0
      const label =
        SILENCE_OPTIONS.find((o) => o.hours === hours)?.label ?? `${hours}h`
      toast.success(`Alarm silenced for ${label}`)
      invalidate()
    },
    onError: (err) => toast.error(`Failed to silence: ${getErrorMessage(err)}`),
  })

  const unsilence = useMutation({
    ...unsilenceAlarmMutation(),
    onSuccess: () => {
      toast.success('Alarm silence lifted')
      invalidate()
    },
    onError: (err) =>
      toast.error(`Failed to unsilence: ${getErrorMessage(err)}`),
  })

  const bulk = useMutation({
    // The project is part of the variables so a project switch mid-request
    // can't redirect later rounds or the cache invalidation elsewhere.
    mutationFn: async ({
      path,
      body,
    }: {
      path: { project_id: number }
      body: BulkAlarmRequest
    }): Promise<BulkTotals> => {
      const totals: BulkTotals = { updated: 0, skipped: 0, remaining: 0 }
      for (let round = 0; round < MAX_BULK_ROUNDS; round++) {
        try {
          const { data: result } = await bulkUpdateProjectAlarms({
            path,
            body,
            throwOnError: true,
          })
          totals.updated += result.updated
          totals.skipped += result.skipped
          totals.remaining = result.remaining
          if (result.remaining === 0 || result.updated === 0) break
        } catch (error) {
          // Earlier rounds already committed; say how far it got.
          if (totals.updated === 0) throw error
          throw new Error(
            `${bulkSuccessMessage(body.action, totals)}, then failed: ${getErrorMessage(error)}`,
            { cause: error }
          )
        }
      }
      return totals
    },
    onSuccess: (totals, { body }) => {
      toast.success(bulkSuccessMessage(body.action, totals), {
        description:
          totals.remaining > 0
            ? `${totals.remaining} more matching alarm(s) remain — run it again to continue.`
            : undefined,
      })
      // Keep a filter-wide selection while work remains, so "run it again"
      // is one click instead of re-selecting everything.
      setSelection(
        totals.remaining > 0 && body.filter != null
          ? { kind: 'all-matching' }
          : EMPTY_SELECTION
      )
    },
    onError: (error: unknown, { body }) =>
      toast.error(getErrorMessage(error, `Failed to ${body.action} alarms`)),
    onSettled: (_data, _error, { path }) => invalidate(path),
  })

  const items = useMemo(() => data?.items ?? [], [data])
  // Rows resolved in the meantime (their own row action, or a refetch that
  // picked up someone else's change) drop out of the selection.
  const selection = useMemo(
    () => pruneSelection(rawSelection, items),
    [rawSelection, items]
  )

  const runBulk = (action: BulkAlarmActionRequest) => {
    if (selection.kind === 'all-matching') {
      setConfirmAction(action)
      return
    }
    bulk.mutate({
      path: projectPath,
      body: bulkRequestFor(action, selection, {}),
    })
  }

  const confirmBulk = () => {
    if (confirmAction == null) return
    bulk.mutate({
      path: projectPath,
      body: bulkRequestFor(confirmAction, selection, {
        status: status === ALL ? undefined : status,
        severity: severity === ALL ? undefined : severity,
        alarmType: alarmType === ALL ? undefined : alarmType,
      }),
    })
    setConfirmAction(null)
  }

  // A selection only makes sense for the list it was made on. Cleared during
  // render when the list changes, so bulk actions never see (or briefly show)
  // a selection from the previous page or filter.
  const listKey = JSON.stringify([
    effectiveProjectId,
    status,
    severity,
    alarmType,
    page,
  ])
  const [selectionListKey, setSelectionListKey] = useState(listKey)
  if (listKey !== selectionListKey) {
    setSelectionListKey(listKey)
    setSelection(EMPTY_SELECTION)
  }

  const total = data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / PAGE_SIZE))
  const hasFilters = status !== ALL || severity !== ALL || alarmType !== ALL
  const isMutating =
    acknowledge.isPending ||
    resolve.isPending ||
    silence.isPending ||
    unsilence.isPending ||
    bulk.isPending
  const hasSelection = selectionCount(selection) !== 0
  const pageSelectable = selectableIds(items).length > 0

  // Once the deep-linked alarm's row is on the page, scroll it into view. The
  // row itself keeps a persistent highlight (below) while the param is present.
  useEffect(() => {
    if (deepLinkAlarmId == null || items.length === 0) return
    const el = document.querySelector(`[data-alarm-id="${deepLinkAlarmId}"]`)
    if (el) scrollElementIntoView(el, { behavior: 'smooth', block: 'center' })
  }, [deepLinkAlarmId, items])

  const resetFilters = () => {
    setStatus(ALL)
    setSeverity(ALL)
    setAlarmType(ALL)
  }

  const summaryCards = [
    { label: 'Active', value: summary?.total_active ?? 0, tone: '' },
    { label: 'Firing', value: summary?.firing ?? 0, tone: 'text-destructive' },
    {
      label: 'Acknowledged',
      value: summary?.acknowledged ?? 0,
      tone: 'text-muted-foreground',
    },
    {
      label: 'Critical',
      value: summary?.critical ?? 0,
      tone: 'text-destructive',
    },
    {
      label: 'Warning',
      value: summary?.warning ?? 0,
      tone: 'text-amber-700 dark:text-amber-400',
    },
  ]

  const projectPicker = (
    <Select
      value={
        effectiveProjectId != null ? String(effectiveProjectId) : undefined
      }
      onValueChange={(v) => selectProject(Number(v))}
      disabled={projectsLoading || projects.length === 0 || bulk.isPending}
    >
      <SelectTrigger className="w-full sm:w-[240px]">
        <SelectValue placeholder="Select a service…" />
      </SelectTrigger>
      <SelectContent>
        {projects.map((p) => (
          <SelectItem key={p.id} value={String(p.id)}>
            {p.name}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  )

  const refresh = hasProject ? (
    <RefreshButton
      queryKeys={[
        getProjectAlarmsSummaryQueryKey({ path: projectPath }),
        queryKeyPrefix(listProjectAlarmsQueryKey, { path: projectPath }),
      ]}
    />
  ) : null

  return (
    <div className="space-y-4">
      {/* Header */}
      {embedded ? (
        <div className="flex flex-col gap-2 sm:flex-row sm:justify-end">
          {refresh}
          {projectPicker}
        </div>
      ) : (
        <PageHeader
          title="Alarms"
          description="Firing history across metrics, containers, uptime, and databases — acknowledge or resolve from one place, one at a time or in bulk by selecting rows."
          actions={
            <>
              {refresh}
              {projectPicker}
            </>
          }
        />
      )}

      {/* Summary cards */}
      <div className="grid grid-cols-2 gap-3 sm:grid-cols-5">
        {summaryCards.map((c) => (
          <Card key={c.label}>
            <CardContent className="p-3">
              <p className="text-xs font-medium uppercase tracking-wide text-muted-foreground">
                {c.label}
              </p>
              <p
                className={`mt-1 text-2xl font-semibold tabular-nums ${c.tone}`}
              >
                {c.value}
              </p>
            </CardContent>
          </Card>
        ))}
      </div>

      {/* Filters become useful once there are alarms, or while narrowing results. */}
      {(alarmsLoading || items.length > 0 || hasFilters) && (
        <Card>
          <CardContent className="p-3">
            <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
              {/* Locked while a bulk action runs: a filter-wide action keeps
                  working through the filters it started with. */}
              <Select
                value={status}
                onValueChange={selectStatus}
                disabled={bulk.isPending}
              >
                <SelectTrigger className="w-full sm:w-[180px]">
                  <SelectValue placeholder="Status" />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value={ALL}>All statuses</SelectItem>
                  <SelectItem value="firing">Firing</SelectItem>
                  <SelectItem value="acknowledged">Acknowledged</SelectItem>
                  <SelectItem value="resolved">Resolved</SelectItem>
                </SelectContent>
              </Select>

              <Select
                value={severity}
                onValueChange={selectSeverity}
                disabled={bulk.isPending}
              >
                <SelectTrigger className="w-full sm:w-[180px]">
                  <SelectValue placeholder="Severity" />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value={ALL}>All severities</SelectItem>
                  <SelectItem value="critical">Critical</SelectItem>
                  <SelectItem value="warning">Warning</SelectItem>
                  <SelectItem value="info">Info</SelectItem>
                </SelectContent>
              </Select>

              <Select
                value={alarmType}
                onValueChange={selectAlarmType}
                disabled={typeOptions.length === 0 || bulk.isPending}
              >
                <SelectTrigger className="w-full sm:w-[200px]">
                  <SelectValue placeholder="Type" />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value={ALL}>All types</SelectItem>
                  {typeOptions.map((t) => (
                    <SelectItem key={t} value={t}>
                      {humanizeType(t)}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>

              {hasFilters && (
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={resetFilters}
                  disabled={bulk.isPending}
                  className="ml-auto"
                >
                  <X className="mr-1 h-4 w-4" />
                  Clear
                </Button>
              )}
            </div>
          </CardContent>
        </Card>
      )}

      {/* Table */}
      <Card>
        {hasSelection && (
          <div className="flex flex-col gap-2 border-b bg-muted/40 px-3 py-2 sm:flex-row sm:items-center">
            <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-sm">
              <span className="font-medium">{selectionLabel(selection)}</span>
              {canSelectAllMatching(selection, items, total) && (
                <Button
                  variant="link"
                  size="sm"
                  className="h-auto p-0"
                  onClick={() => setSelection({ kind: 'all-matching' })}
                >
                  Select all alarms matching these filters
                </Button>
              )}
            </div>
            <div className="flex gap-1 sm:ml-auto">
              <Button
                variant="outline"
                size="sm"
                disabled={
                  isMutating ||
                  !actionAppliesTo(
                    'acknowledge',
                    selection,
                    items,
                    status === ALL ? undefined : status
                  )
                }
                onClick={() => runBulk('acknowledge')}
              >
                <Check className="mr-1 h-3.5 w-3.5" />
                Acknowledge
              </Button>
              <Button
                variant="outline"
                size="sm"
                disabled={
                  isMutating ||
                  !actionAppliesTo(
                    'resolve',
                    selection,
                    items,
                    status === ALL ? undefined : status
                  )
                }
                onClick={() => runBulk('resolve')}
              >
                <CheckCircle2 className="mr-1 h-3.5 w-3.5" />
                Resolve
              </Button>
              <Button
                variant="ghost"
                size="sm"
                disabled={bulk.isPending}
                onClick={() => setSelection(EMPTY_SELECTION)}
              >
                <X className="mr-1 h-3.5 w-3.5" />
                Clear
              </Button>
            </div>
          </div>
        )}
        <div className="overflow-x-auto">
          <Table className="min-w-[760px]">
            <TableHeader>
              <TableRow>
                <TableHead className="w-[40px]">
                  <Checkbox
                    aria-label="Select all active alarms on this page"
                    checked={pageCheckState(selection, items)}
                    disabled={!pageSelectable || isMutating}
                    onCheckedChange={() =>
                      setSelection(togglePage(selection, items))
                    }
                  />
                </TableHead>
                <TableHead className="w-[110px]">Severity</TableHead>
                <TableHead>Alarm</TableHead>
                <TableHead className="hidden lg:table-cell">Scope</TableHead>
                <TableHead className="w-[130px]">Status</TableHead>
                <TableHead className="hidden text-right md:table-cell">
                  Fired
                </TableHead>
                <TableHead className="w-[150px] text-right">Actions</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {!hasProject && !projectsLoading ? (
                <TableRow className="hover:bg-transparent">
                  <TableCell colSpan={7} className="p-0">
                    {projectsError ? (
                      <div className="p-4">
                        <ReadFailure
                          resource="Services"
                          error={projectsError}
                          onRetry={() => void refetchProjects()}
                          retrying={projectsFetching}
                        />
                      </div>
                    ) : (
                      <EmptyState
                        size="compact"
                        icon={AlarmClock}
                        title="No services yet"
                        description="Alarms are raised per service. Deploy a service and its alarm history appears here."
                        action={
                          <Button asChild>
                            <Link to="/projects/new">Deploy a service</Link>
                          </Button>
                        }
                      />
                    )}
                  </TableCell>
                </TableRow>
              ) : alarmsLoading || (projectsLoading && !hasProject) ? (
                Array.from({ length: 6 }).map((_, i) => (
                  <TableRow key={i}>
                    <TableCell>
                      <Skeleton className="h-4 w-4" />
                    </TableCell>
                    <TableCell>
                      <Skeleton className="h-5 w-16" />
                    </TableCell>
                    <TableCell>
                      <Skeleton className="h-4 w-56" />
                    </TableCell>
                    <TableCell className="hidden lg:table-cell">
                      <Skeleton className="h-4 w-28" />
                    </TableCell>
                    <TableCell>
                      <Skeleton className="h-5 w-20" />
                    </TableCell>
                    <TableCell className="hidden md:table-cell">
                      <Skeleton className="ml-auto h-4 w-20" />
                    </TableCell>
                    <TableCell>
                      <Skeleton className="ml-auto h-8 w-24" />
                    </TableCell>
                  </TableRow>
                ))
              ) : items.length === 0 ? (
                <TableRow className="hover:bg-transparent">
                  <TableCell colSpan={7} className="p-0">
                    <EmptyState
                      size="compact"
                      icon={AlarmClock}
                      title="No alarms found"
                      description={
                        hasFilters
                          ? 'Try adjusting your filters to see more results.'
                          : 'Nothing has fired for this service yet.'
                      }
                    />
                  </TableCell>
                </TableRow>
              ) : (
                items.map((alarm) => (
                  <TableRow
                    key={alarm.id}
                    data-alarm-id={alarm.id}
                    data-state={
                      isRowSelected(selection, alarm) ? 'selected' : undefined
                    }
                    className={cn(
                      deepLinkAlarmId === alarm.id &&
                        'bg-primary/5 ring-1 ring-inset ring-primary/40'
                    )}
                  >
                    <TableCell>
                      <Checkbox
                        aria-label={`Select alarm ${alarm.title}`}
                        checked={isRowSelected(selection, alarm)}
                        disabled={!isSelectable(alarm) || isMutating}
                        onCheckedChange={() =>
                          setSelection(toggleRow(selection, alarm.id, items))
                        }
                      />
                    </TableCell>
                    <TableCell>{severityBadge(alarm.severity)}</TableCell>
                    <TableCell>
                      <div className="font-medium">{alarm.title}</div>
                      {alarm.message && (
                        <div className="text-xs text-muted-foreground line-clamp-1">
                          {alarm.message}
                        </div>
                      )}
                      <div className="mt-0.5 font-mono text-[11px] text-muted-foreground">
                        {humanizeType(alarm.alarm_type)}
                      </div>
                      {effectiveProject ? (
                        <Link
                          to={incidentImpactHref(
                            effectiveProject.slug,
                            'alarm',
                            alarm.id
                          )}
                          className="text-xs text-primary hover:text-primary/80"
                        >
                          Impact
                        </Link>
                      ) : null}
                    </TableCell>
                    <TableCell className="hidden text-xs text-muted-foreground lg:table-cell">
                      <AlarmScope
                        alarm={alarm}
                        projectSlug={effectiveProject?.slug}
                      />
                    </TableCell>
                    <TableCell>
                      <div className="flex flex-col gap-1">
                        {statusBadge(alarm.status)}
                        <AlarmNotificationNote
                          notification={alarm.notification}
                        />
                        {isSilenced(alarm) && (
                          <span
                            className="flex items-center gap-1 text-[11px] text-muted-foreground"
                            title={format(
                              new Date(alarm.silenced_until as string),
                              'PPpp'
                            )}
                          >
                            <BellOff className="h-3 w-3" />
                            Silenced{' '}
                            {formatDistanceToNow(
                              new Date(alarm.silenced_until as string),
                              { addSuffix: true }
                            )}
                          </span>
                        )}
                      </div>
                    </TableCell>
                    <TableCell
                      className="hidden text-right text-xs text-muted-foreground md:table-cell"
                      title={format(new Date(alarm.fired_at), 'PPpp')}
                    >
                      {formatDistanceToNow(new Date(alarm.fired_at), {
                        addSuffix: true,
                      })}
                    </TableCell>
                    <TableCell className="text-right">
                      <div className="flex justify-end gap-1">
                        <AlarmRowQuickAction
                          alarm={alarm}
                          projectSlug={effectiveProject?.slug}
                          disabled={isMutating || !effectiveProject}
                          onRun={runQuickAction}
                        />
                        {alarm.status === 'firing' && (
                          <Button
                            variant="outline"
                            size="sm"
                            disabled={isMutating}
                            onClick={() =>
                              acknowledge.mutate({
                                path: {
                                  project_id: effectiveProjectId ?? 0,
                                  alarm_id: alarm.id,
                                },
                              })
                            }
                          >
                            <Check className="mr-1 h-3.5 w-3.5" />
                            Ack
                          </Button>
                        )}
                        {alarm.status !== 'resolved' && (
                          <Button
                            variant="outline"
                            size="sm"
                            disabled={isMutating}
                            onClick={() =>
                              resolve.mutate({
                                path: {
                                  project_id: effectiveProjectId ?? 0,
                                  alarm_id: alarm.id,
                                },
                              })
                            }
                          >
                            <CheckCircle2 className="mr-1 h-3.5 w-3.5" />
                            Resolve
                          </Button>
                        )}
                        {alarm.status !== 'resolved' && (
                          <DropdownMenu>
                            <DropdownMenuTrigger asChild>
                              <Button
                                variant="outline"
                                size="sm"
                                disabled={isMutating}
                              >
                                <BellOff className="mr-1 h-3.5 w-3.5" />
                                Silence
                              </Button>
                            </DropdownMenuTrigger>
                            <DropdownMenuContent align="end">
                              {SILENCE_OPTIONS.map((opt) => (
                                <DropdownMenuItem
                                  key={opt.hours}
                                  onClick={() =>
                                    silence.mutate({
                                      path: {
                                        project_id: effectiveProjectId ?? 0,
                                        alarm_id: alarm.id,
                                      },
                                      body: { duration_hours: opt.hours },
                                    })
                                  }
                                >
                                  {opt.label}
                                </DropdownMenuItem>
                              ))}
                              {isSilenced(alarm) && (
                                <>
                                  <DropdownMenuSeparator />
                                  <DropdownMenuItem
                                    onClick={() =>
                                      unsilence.mutate({
                                        path: {
                                          project_id: effectiveProjectId ?? 0,
                                          alarm_id: alarm.id,
                                        },
                                      })
                                    }
                                  >
                                    Unsilence now
                                  </DropdownMenuItem>
                                </>
                              )}
                            </DropdownMenuContent>
                          </DropdownMenu>
                        )}
                      </div>
                    </TableCell>
                  </TableRow>
                ))
              )}
            </TableBody>
          </Table>
        </div>
      </Card>

      {/* Pagination */}
      {hasProject && items.length > 0 && (
        <div className="flex items-center justify-between">
          <p className="text-sm text-muted-foreground">
            <span className="hidden sm:inline">
              {total} alarm{total === 1 ? '' : 's'} ·{' '}
            </span>
            Page {page} / {totalPages}
          </p>
          <div className="flex gap-2">
            <Button
              variant="outline"
              size="sm"
              onClick={() => setPage((p) => Math.max(1, p - 1))}
              disabled={page === 1 || alarmsLoading || bulk.isPending}
            >
              Previous
            </Button>
            <Button
              variant="outline"
              size="sm"
              onClick={() => setPage((p) => p + 1)}
              disabled={page >= totalPages || alarmsLoading || bulk.isPending}
            >
              Next
            </Button>
          </div>
        </div>
      )}

      <RecoveryActionDialog
        action={recoveryAction}
        onClose={() => setRecoveryAction(null)}
      />

      <AlertDialog
        open={confirmAction != null}
        onOpenChange={(open) => {
          if (!open) setConfirmAction(null)
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>
              {confirmAction === 'acknowledge'
                ? 'Acknowledge all matching alarms?'
                : 'Resolve all matching alarms?'}
            </AlertDialogTitle>
            <AlertDialogDescription>
              {confirmAction === 'acknowledge'
                ? 'Every firing alarm in this service that matches the current filters — including ones on other pages — will be marked acknowledged.'
                : 'Every firing or acknowledged alarm in this service that matches the current filters — including ones on other pages — will be marked resolved. An alarm fires again if its condition recurs.'}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction onClick={confirmBulk}>
              {confirmAction === 'acknowledge'
                ? 'Acknowledge all'
                : 'Resolve all'}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  )
}
