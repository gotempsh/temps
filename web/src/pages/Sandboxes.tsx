// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useComposedSearchParams } from '@temps-sdk/ds'
import { Checkbox } from '@/components/ui/checkbox'
import { useEffect, useMemo, useState } from 'react'
import { Link, useNavigate } from 'react-router'
import {
  useMutation,
  useQueries,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import {
  Box,
  ChevronDown,
  ExternalLink,
  Play,
  RefreshCw,
  RotateCw,
  Square,
  Timer,
  Trash2,
  ArrowRight,
  FolderOpen,
  Database,
  HardDrive,
  Cpu,
  Plus,
  Settings,
} from 'lucide-react'
import { toast } from 'sonner'

import { usePageTitle } from '@/hooks/usePageTitle'
import { usePlatformFeatures } from '@/hooks/usePlatformFeatures'
import { PlatformFeatureNotice } from '@/components/platform/PlatformFeatureNotice'
import { PageContainer, PageHeader } from '@/components/layout/PageContainer'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { CopyButton } from '@/components/ui/copy-button'
import { EmptyState } from '@/components/ui/empty-state'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  extendTimeoutMutation,
  getApplicationWorkspaceOptions,
  getGlobalAiWorkspaceOptions,
  listApplicationsOptions,
  getWorkspaceActivityOptions,
  listSandboxesOptions,
  listSandboxesQueryKey,
  pauseSandboxMutation,
  restartSandboxMutation,
  resumeSandboxMutation,
  stopSandboxMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { refreshSandboxImageStatus } from '@/components/sandboxes/sandbox-creation'
import type {
  ApplicationResponse,
  ApplicationWorkspaceResponse,
  WorkspaceHarnessActivity,
  WorkspaceActivitySummary,
} from '@/api/client'
import {
  WorkspaceActivity,
  WorkspaceRunningIndicator,
} from '@/components/ai-first/WorkspaceActivity'
import {
  canManageSandboxPlacement,
  canViewNodes,
  toSandboxView,
  isSandboxExpired,
  isWorkspace,
  type SandboxView,
} from '@/components/sandboxes/helpers'
import { useAuth } from '@/contexts/AuthContext-shared'
import { CreateSandboxDocs } from '@/components/sandboxes/CreateSandboxDocs'
import { CreateSandboxSheet } from '@/components/sandboxes/CreateSandboxSheet'
import { SandboxImagePreparationCard } from '@/components/sandboxes/SandboxImagePreparationCard'
import { SandboxNodeBadge } from '@/components/sandboxes/SandboxNode'
import { sandboxRowActions } from '@/components/sandboxes/sandbox-row-actions'

function statusVariant(
  status: string
): 'default' | 'secondary' | 'success' | 'warning' | 'destructive' | 'outline' {
  switch (status) {
    case 'running':
      return 'success'
    case 'stopped':
    case 'sleeping':
      return 'warning'
    case 'recovering':
    case 'starting':
      return 'secondary'
    case 'failed':
    case 'stopping':
    case 'removal_pending':
    case 'destroyed':
      return 'destructive'
    default:
      return 'outline'
  }
}

// Dev-server defaults the Open Preview dropdown surfaces as quick picks.
// Kept in sync with SandboxDetail — if a port family is added there, add
// it here so the list row and the detail page stay consistent.
const DEFAULT_PORTS: { port: number; label: string }[] = [
  { port: 3000, label: 'Next.js · Node' },
  { port: 5173, label: 'Vite' },
  { port: 8080, label: 'Generic HTTP' },
  { port: 8000, label: 'Django · FastAPI' },
  { port: 4000, label: 'Phoenix · Keystone' },
  { port: 4200, label: 'Angular' },
  { port: 3001, label: 'Alt node' },
]

function formatCountdown(iso: string, now: number): string {
  const diffMs = new Date(iso).getTime() - now
  if (diffMs <= 0) return 'expired'
  const secs = Math.floor(diffMs / 1000)
  const d = Math.floor(secs / 86400)
  const h = Math.floor((secs % 86400) / 3600)
  const m = Math.floor((secs % 3600) / 60)
  const s = secs % 60
  if (d >= 1) return `${d}d ${h}h`
  if (h >= 1) return `${h}h ${m}m`
  if (m >= 1) return `${m}m ${s}s`
  return `${s}s`
}

function formatAge(iso: string, now: number): string {
  const diffMs = now - new Date(iso).getTime()
  if (diffMs < 0) {
    try {
      return new Date(iso).toLocaleString()
    } catch {
      return iso
    }
  }
  const secs = Math.floor(diffMs / 1000)
  if (secs < 60) return `${secs}s ago`
  const mins = Math.floor(secs / 60)
  if (mins < 60) return `${mins}m ago`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `${hours}h ago`
  const days = Math.floor(hours / 24)
  return `${days}d ago`
}

/// Tick every second so the per-row countdown feels live. A single
/// top-level tick drives every row — cheaper than each row owning its
/// own interval, and all rows stay in visual sync.
function useNow(enabled: boolean) {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    if (!enabled) return
    const id = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(id)
  }, [enabled])
  return now
}

const PAGE_SIZE = 20

type StatusFilter = 'active' | 'expired' | 'all'

export default function Sandboxes() {
  usePageTitle('Sandboxes')
  const platformFeatures = usePlatformFeatures()
  const { user } = useAuth()
  const [includeWorkspaceCompute, setIncludeWorkspaceCompute] = useState(false)
  const loadWorkspaces = includeWorkspaceCompute
  const [page, setPage] = useState(1)
  const [filter, setFilter] = useState<StatusFilter>('active')
  const [stopTarget, setStopTarget] = useState<SandboxView | null>(null)
  const [searchParams, updateSearchParams] = useComposedSearchParams()
  const createOpen = searchParams.get('new') === 'sandbox'
  const setCreateOpen = (open: boolean) => {
    updateSearchParams(
      (current) => {
        const next = new URLSearchParams(current)
        if (open) next.set('new', 'sandbox')
        else next.delete('new')
        return next
      },
      { replace: !open }
    )
  }
  const queryClient = useQueryClient()

  const listQuery = listSandboxesOptions({
    query: { page, page_size: PAGE_SIZE },
  })
  const { data, isLoading, isError, error, refetch, isFetching } = useQuery({
    ...listQuery,
    refetchInterval: 15_000,
  })

  const applicationsQuery = useQuery({
    ...listApplicationsOptions(),
    enabled: loadWorkspaces,
    refetchInterval: 15_000,
  })
  const applications = applicationsQuery.data ?? []
  const activityQuery = useQuery({
    ...getWorkspaceActivityOptions({
      query: {
        application_public_ids:
          applications
            .map((app) => app.public_id)
            .sort()
            .join(',') || undefined,
      },
    }),
    enabled: loadWorkspaces && applicationsQuery.isSuccess,
    refetchInterval: 5_000,
    refetchIntervalInBackground: false,
  })
  const applicationWorkspaceQueries = useQueries({
    queries: (loadWorkspaces ? applications : []).map((application) => ({
      ...getApplicationWorkspaceOptions({
        path: { application_public_id: application.public_id },
      }),
      refetchInterval: 15_000,
    })),
  })
  const managedWorkspaces = applications.map((application, index) => ({
    application,
    workspace: applicationWorkspaceQueries[index]?.data ?? null,
  }))
  const globalWorkspaceQuery = useQuery({
    ...getGlobalAiWorkspaceOptions(),
    enabled: loadWorkspaces,
    refetchInterval: 15_000,
  })
  const managedWorkspacesLoading =
    applicationsQuery.isLoading ||
    applicationWorkspaceQueries.some((query) => query.isLoading) ||
    globalWorkspaceQuery.isLoading
  const managedWorkspacesError =
    applicationsQuery.isError ||
    applicationWorkspaceQueries.some((query) => query.isError) ||
    globalWorkspaceQuery.isError
  const refreshing =
    isFetching ||
    applicationsQuery.isFetching ||
    applicationWorkspaceQueries.some((query) => query.isFetching) ||
    globalWorkspaceQuery.isFetching

  const refreshAll = () => {
    void refetch()
    // The sandbox image card on this page: Refresh updates its host status
    // too, not only at the card's own poll.
    void refreshSandboxImageStatus(queryClient)
    if (loadWorkspaces) {
      void applicationsQuery.refetch()
      void globalWorkspaceQuery.refetch()
      void activityQuery.refetch()
      for (const query of applicationWorkspaceQueries) void query.refetch()
    }
  }

  const items: SandboxView[] = (data?.sandboxes ?? []).map(toSandboxView)
  const hasNext = data?.pagination?.next != null
  const hasPrev = data?.pagination?.prev != null

  // Only tick when at least one row has a live countdown to render. Avoids
  // pointless re-renders on an all-destroyed page.
  const needsTick = items.some((s) => s.status !== 'destroyed')
  const now = useNow(needsTick)

  // Bucketing is derived from `now`, so it naturally refreshes as the
  // countdown ticks — a row crossing its expiry moves to the Expired tab
  // on the next second. Counts are page-local (matches the paginated
  // items we actually have); acceptable until we add server-side filtering.
  const { visible, activeCount, expiredCount } = useMemo(() => {
    let active = 0
    let expired = 0
    const visible: SandboxView[] = []
    for (const s of items) {
      const exp = isSandboxExpired(s, now)
      if (exp) expired += 1
      else active += 1
      if (
        filter === 'all' ||
        (filter === 'active' && !exp) ||
        (filter === 'expired' && exp)
      ) {
        visible.push(s)
      }
    }
    return { visible, activeCount: active, expiredCount: expired }
  }, [items, now, filter])

  const invalidate = () =>
    queryClient.invalidateQueries({ queryKey: listSandboxesQueryKey() })

  const deleteMutation = useMutation({
    ...stopSandboxMutation(),
    meta: { errorTitle: 'Failed to delete sandbox' },
    onSuccess: () => {
      invalidate()
      setStopTarget(null)
      toast.success('Sandbox deleted')
    },
  })

  return (
    <PageContainer>
      <PageHeader
        title="Sandboxes"
        description="Standalone compute environments managed through the CLI, API, or SDK."
        actions={
          <div className="flex flex-wrap items-center gap-2">
            {/* Segmented filter — defaults to Active so expired/destroyed rows
              don't clutter the everyday view, but stay one click away for
              cleanup or audit. Counts are computed from the current page. */}
            {items.length > 0 && (
              <div className="inline-flex rounded-md border bg-background p-0.5">
                {(
                  [
                    { key: 'active', label: 'Active', count: activeCount },
                    { key: 'expired', label: 'Expired', count: expiredCount },
                    { key: 'all', label: 'All', count: items.length },
                  ] as const
                ).map((tab) => {
                  const selected = filter === tab.key
                  return (
                    <button
                      key={tab.key}
                      type="button"
                      onClick={() => setFilter(tab.key)}
                      className={`rounded px-2.5 py-1 text-xs font-medium transition-colors ${
                        selected
                          ? 'bg-muted text-foreground'
                          : 'text-muted-foreground hover:text-foreground'
                      }`}
                      aria-pressed={selected}
                    >
                      {tab.label}
                      <span className="ml-1 tabular-nums text-muted-foreground">
                        {tab.count}
                      </span>
                    </button>
                  )
                })}
              </div>
            )}
            <Button size="sm" onClick={() => setCreateOpen(true)}>
              <Plus className="mr-1.5 h-4 w-4" />
              <span className="max-sm:sr-only">New sandbox</span>
            </Button>
            <Button variant="outline" size="sm" asChild>
              <Link to="/sandboxes/settings">
                <Settings className="mr-1.5 h-4 w-4" />
                <span className="max-sm:sr-only">Settings</span>
              </Link>
            </Button>
            <Button
              variant="outline"
              size="sm"
              onClick={refreshAll}
              disabled={refreshing}
            >
              <RefreshCw
                className={`mr-1.5 h-4 w-4 ${refreshing ? 'animate-spin' : ''}`}
              />
              <span className="max-sm:sr-only">Refresh</span>
            </Button>
          </div>
        }
      />

      {platformFeatures.data && (
        <PlatformFeatureNotice
          available={platformFeatures.data.sandboxes}
          label="Sandboxes"
        />
      )}

      <label className="flex items-center gap-2 text-sm">
        <Checkbox
          name="includeWorkspaceCompute"
          checked={includeWorkspaceCompute}
          onCheckedChange={(checked) =>
            setIncludeWorkspaceCompute(checked === true)
          }
        />
        Include workspace-owned sandboxes (operator view)
      </label>

      {loadWorkspaces && (
        <ManagedApplicationWorkspaces
          entries={managedWorkspaces}
          error={managedWorkspacesError}
          globalWorkspace={globalWorkspaceQuery.data ?? null}
          loading={managedWorkspacesLoading}
          computeOnly
          activity={activityQuery.data?.workspaces}
          activityLoading={activityQuery.isLoading}
          activityError={activityQuery.isError}
        />
      )}

      <>
        <div className="space-y-1 border-t pt-6">
          <h2 className="text-base font-semibold tracking-tight">
            Standalone sandboxes
          </h2>
          <p className="text-sm text-muted-foreground">
            Sandboxes you create and control directly through the CLI, API, or
            SDK.
          </p>
        </div>

        {isLoading ? (
          <div className="space-y-3">
            {Array.from({ length: 4 }).map((_, i) => (
              <Card key={i}>
                <CardContent className="py-4 space-y-3">
                  <div className="flex items-center justify-between gap-3">
                    <div className="flex-1 space-y-2">
                      <div className="h-5 w-48 rounded bg-muted animate-pulse" />
                      <div className="h-3 w-32 rounded bg-muted animate-pulse" />
                    </div>
                    <div className="flex gap-2">
                      <div className="h-8 w-20 rounded bg-muted animate-pulse" />
                      <div className="h-8 w-20 rounded bg-muted animate-pulse" />
                    </div>
                  </div>
                </CardContent>
              </Card>
            ))}
          </div>
        ) : isError ? (
          <Card>
            <CardContent className="py-12 text-center space-y-2">
              <Box className="mx-auto h-8 w-8 text-destructive" />
              <p className="text-sm font-medium">Failed to load sandboxes</p>
              <p className="text-xs text-muted-foreground">
                {(error as Error)?.message ?? 'Unknown error'}
              </p>
              <Button
                variant="outline"
                size="sm"
                onClick={() => refetch()}
                className="mt-2"
              >
                <RefreshCw className="mr-1.5 h-4 w-4" />
                Try again
              </Button>
            </CardContent>
          </Card>
        ) : items.length === 0 ? (
          // Empty state: the primary action first, then the three other ways
          // to create one (CLI / REST / SDK) so nobody has to hunt for docs.
          <div className="space-y-4">
            <Card>
              <CardContent className="space-y-3 py-10 text-center">
                <Box className="mx-auto h-8 w-8 text-muted-foreground" />
                <p className="text-sm font-medium">No sandboxes yet</p>
                <p className="mx-auto max-w-md text-xs text-muted-foreground">
                  A sandbox is an isolated environment you can run commands in,
                  open a terminal on, edit files in and share a preview of.
                  Create one here or from the CLI, API or SDK.
                </p>
                <Button size="sm" onClick={() => setCreateOpen(true)}>
                  <Plus className="mr-1.5 h-4 w-4" />
                  New sandbox
                </Button>
              </CardContent>
            </Card>
            <CreateSandboxDocs variant="full" />
          </div>
        ) : (
          <div className="space-y-3">
            {/* Collapsible docs banner: the CLI, API and SDK equivalents of
              "New sandbox", one click away even when sandboxes already exist. */}
            <CreateSandboxDocs variant="compact" />
            {visible.length === 0 ? (
              <Card>
                <CardContent className="py-10 text-center space-y-2">
                  <Box className="mx-auto h-6 w-6 text-muted-foreground" />
                  <p className="text-sm font-medium">No {filter} sandboxes</p>
                  <p className="text-xs text-muted-foreground">
                    {filter === 'active'
                      ? 'All sandboxes on this page have expired.'
                      : 'Nothing to show in this view.'}
                  </p>
                  {filter !== 'all' && (
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={() => setFilter('all')}
                      className="mt-2"
                    >
                      Show all
                    </Button>
                  )}
                </CardContent>
              </Card>
            ) : (
              visible.map((sbx) => (
                <SandboxRow
                  key={sbx.id}
                  sandbox={sbx}
                  now={now}
                  onDeleteRequest={setStopTarget}
                />
              ))
            )}
          </div>
        )}

        {(hasNext || hasPrev) && (
          <div className="flex flex-col gap-2 border-t pt-4 sm:flex-row sm:items-center sm:justify-between">
            <p className="text-xs text-muted-foreground tabular-nums">
              Page {page}
            </p>
            <div className="flex items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                disabled={!hasPrev}
                onClick={() => setPage((p) => Math.max(1, p - 1))}
              >
                Previous
              </Button>
              <Button
                variant="outline"
                size="sm"
                disabled={!hasNext}
                onClick={() => setPage((p) => p + 1)}
              >
                Next
              </Button>
            </div>
          </div>
        )}

        {/* Whether each host already has the sandbox image: the first
          sandbox on a host without it downloads several GB. */}
        <SandboxImagePreparationCard
          canManage={canManageSandboxPlacement(user?.role)}
        />

        <ConfirmDeleteDialog
          open={stopTarget !== null}
          onOpenChange={(open) => {
            if (!open) setStopTarget(null)
          }}
          resourceType="sandbox"
          resourceName={stopTarget?.name || stopTarget?.id || ''}
          consequences={`This tears down the container for ${stopTarget?.id ?? ''}. The row is kept for audit but cannot be restarted.`}
          isPending={deleteMutation.isPending}
          onConfirm={() => {
            if (stopTarget)
              deleteMutation.mutate({ path: { id: stopTarget.id } })
          }}
        />
      </>
      <CreateSandboxSheet
        open={createOpen}
        onOpenChange={setCreateOpen}
        available={platformFeatures.data?.sandboxes ?? true}
      />
    </PageContainer>
  )
}

type ManagedWorkspaceEntry = {
  application: ApplicationResponse
  workspace: ApplicationWorkspaceResponse | null
}

export function ManagedApplicationWorkspaces({
  entries,
  globalWorkspace,
  loading,
  error,
  computeOnly = false,
  activity,
  activityLoading = false,
  activityError = false,
}: {
  entries: ManagedWorkspaceEntry[]
  globalWorkspace: ApplicationWorkspaceResponse | null
  loading: boolean
  error: boolean
  computeOnly?: boolean
  activity?: WorkspaceActivitySummary[]
  activityLoading?: boolean
  activityError?: boolean
}) {
  const visibleEntries = computeOnly
    ? entries.filter(({ workspace }) => workspace?.sandbox_public_id)
    : entries
  const visibleGlobal =
    computeOnly && !globalWorkspace?.sandbox_public_id ? null : globalWorkspace

  return (
    <section
      aria-label={computeOnly ? 'Workspace-owned sandboxes' : 'Workspaces'}
      className="space-y-3"
    >
      {computeOnly && (
        <div className="flex items-end justify-between gap-3">
          <div className="space-y-1">
            <h2
              className="text-base font-semibold tracking-tight"
              id="application-workspaces-title"
            >
              Workspace-owned sandboxes
            </h2>
            <p className="text-sm text-muted-foreground">
              {computeOnly
                ? 'Compute attached to a workspace. Manage its lifecycle from the owning workspace.'
                : 'Services and persistent context, with optional compute and AI threads.'}
            </p>
          </div>
          {entries.length > 0 && (
            <Badge variant="secondary" className="shrink-0 tabular-nums">
              {visibleEntries.length + (visibleGlobal ? 1 : 0)}
            </Badge>
          )}
        </div>
      )}

      {loading && entries.length === 0 ? (
        <div
          role="status"
          className="space-y-3"
          aria-label="Loading application workspaces"
        >
          {Array.from({ length: 2 }).map((_, index) => (
            <Card key={index}>
              <CardContent className="space-y-3 py-4">
                <div className="h-5 w-52 animate-pulse rounded bg-muted" />
                <div className="h-3 w-36 animate-pulse rounded bg-muted" />
              </CardContent>
            </Card>
          ))}
        </div>
      ) : (
        <div className="grid grid-cols-1 items-start gap-3 xl:grid-cols-2 2xl:grid-cols-3">
          {visibleGlobal && (
            <ManagedGlobalWorkspaceRow
              workspace={visibleGlobal}
              harnesses={
                activity?.find((item) => item.application_public_id === null)
                  ?.harnesses
              }
              activityLoading={activityLoading}
              activityError={activityError}
            />
          )}
          {visibleEntries.map(({ application, workspace }) => (
            <ManagedApplicationWorkspaceRow
              application={application}
              key={application.public_id}
              workspace={workspace}
              harnesses={
                activity?.find(
                  (item) => item.application_public_id === application.public_id
                )?.harnesses
              }
              activityLoading={activityLoading}
              activityError={activityError}
            />
          ))}
        </div>
      )}

      {!loading && !error && visibleEntries.length === 0 && !visibleGlobal && (
        <WorkspacesEmptyState computeOnly={computeOnly} />
      )}

      {error && (
        <p className="text-sm text-destructive">
          Some managed workspaces could not be loaded with your current
          permissions.
        </p>
      )}
    </section>
  )
}

/**
 * Nothing to list. A workspace belongs to an application, so the way to get
 * one is to create a project; that action is offered to administrators only,
 * everyone else gets the same explanation and a link to the project list.
 */
function WorkspacesEmptyState({ computeOnly }: { computeOnly: boolean }) {
  const canCreateProject = useIsInstanceAdmin()
  if (computeOnly) {
    return (
      <p className="text-sm text-muted-foreground">
        No workspace-owned compute is attached.
      </p>
    )
  }
  return (
    <div className="rounded-lg border bg-card text-card-foreground">
      <EmptyState
        size="compact"
        icon={FolderOpen}
        title="No workspaces yet"
        description="Each project gets a workspace that keeps its services and working context, with compute when you need it. Create a project to start one."
        action={
          <Button asChild variant={canCreateProject ? 'default' : 'outline'}>
            <Link to={canCreateProject ? '/projects/new' : '/projects'}>
              {canCreateProject ? 'Create project' : 'Open projects'}
            </Link>
          </Button>
        }
      />
    </div>
  )
}

export function ManagedApplicationWorkspaceRow({
  application,
  workspace,
  ...activity
}: ManagedWorkspaceEntry & WorkspaceRowActivity) {
  return (
    <ManagedWorkspaceRow
      href={`/workspaces/${encodeURIComponent(application.public_id)}`}
      name={application.name}
      notStartedMessage="No compute attached. Workspace context is retained."
      workspace={workspace}
      projectCount={application.projects.length}
      {...activity}
    />
  )
}

export function ManagedGlobalWorkspaceRow({
  workspace,
  ...activity
}: {
  workspace: ApplicationWorkspaceResponse
} & WorkspaceRowActivity) {
  return (
    <ManagedWorkspaceRow
      href="/workspaces/global"
      name="Default workspace"
      notStartedMessage="No compute attached. Workspace context is retained."
      workspace={workspace}
      {...activity}
    />
  )
}

type WorkspaceRowActivity = {
  harnesses?: WorkspaceHarnessActivity[]
  activityLoading?: boolean
  activityError?: boolean
}

function ManagedWorkspaceRow({
  name,
  href,
  notStartedMessage,
  workspace,
  projectCount,
  harnesses,
  activityLoading,
  activityError,
}: {
  name: string
  href: string
  notStartedMessage: string
  workspace: ApplicationWorkspaceResponse | null
  projectCount?: number
} & WorkspaceRowActivity) {
  const state = workspace?.sandbox_public_id
    ? workspace.state
    : workspace
      ? 'not started'
      : 'loading'
  const sleeping = state === 'sleeping'

  return (
    <Card className="min-w-0 shadow-none">
      <CardContent className="space-y-2 p-3">
        <div className="flex items-start gap-2">
          <div className="min-w-0 space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <FolderOpen
                aria-hidden="true"
                className="size-5 shrink-0 text-muted-foreground"
              />
              <Link
                className="truncate font-semibold leading-none hover:underline"
                to={href}
              >
                {name}
              </Link>
              <WorkspaceRunningIndicator harnesses={harnesses} />
              <Badge
                title={
                  sleeping
                    ? 'Compute is suspended while idle and wakes automatically on the next AI turn or workspace operation'
                    : undefined
                }
                variant={statusVariant(state)}
              >
                {sleeping ? 'sleeping · wakes automatically' : state}
              </Badge>
            </div>
            {!workspace?.sandbox_public_id && (
              <p className="text-sm text-muted-foreground">
                {workspace ? notStartedMessage : 'Loading workspace…'}
              </p>
            )}
            <WorkspaceActivity
              projectCount={projectCount}
              harnesses={harnesses}
              loading={activityLoading}
              error={activityError}
              className="flex-wrap gap-x-3 gap-y-2 overflow-visible whitespace-normal text-xs sm:text-xs"
            />
            {sleeping && (
              <p className="text-xs text-muted-foreground">
                Files stay persistent. The next AI turn, terminal, file, or
                preview request resumes this workspace.
              </p>
            )}
          </div>
          <Button asChild className="shrink-0" size="icon" variant="ghost">
            <Link
              to={href}
              aria-label={`Open workspace ${name}`}
              title={`Open workspace ${name}`}
            >
              <ArrowRight className="size-4 shrink-0" aria-hidden="true" />
            </Link>
          </Button>
        </div>

        {workspace && (
          <dl className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
            <div className="min-w-0">
              <dt className="sr-only">Runtime</dt>
              <dd className="truncate font-mono text-xs">
                <Cpu className="inline size-3.5 shrink-0" aria-hidden="true" />{' '}
                {workspace.runtime}
              </dd>
            </div>
            <div className="min-w-0">
              <dt className="sr-only">Databases</dt>
              <dd className="text-xs tabular-nums">
                <Database
                  className="inline size-3.5 shrink-0"
                  aria-hidden="true"
                />{' '}
                {workspace.data_network_service_count} database
                {workspace.data_network_service_count === 1 ? '' : 's'}
              </dd>
            </div>
            <div className="min-w-0">
              <dt className="sr-only">Persistent files</dt>
              <dd className="text-xs">
                <HardDrive
                  className="inline size-3.5 shrink-0"
                  aria-hidden="true"
                />{' '}
                {workspace.persistent_volume_healthy
                  ? 'Files healthy'
                  : 'Files need attention'}
              </dd>
            </div>
          </dl>
        )}
      </CardContent>
    </Card>
  )
}

/**
 * One sandbox row-card. Each row owns its own mutations so a slow
 * operation on one sandbox doesn't block actions on another (a pending
 * `Stop` on row A keeps row B's buttons live). The per-row mutation
 * objects are lightweight — React Query dedupes internally.
 *
 * Kept structurally parallel to SandboxDetail's header + status strip:
 * identity on the left, action cluster on the right, live countdown +
 * extend chips below. Clicking anywhere outside an interactive control
 * navigates into the detail page.
 */
function SandboxRow({
  sandbox,
  now,
  onDeleteRequest,
}: {
  sandbox: SandboxView
  now: number
  onDeleteRequest: (s: SandboxView) => void
}) {
  const { user } = useAuth()
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const [customPort, setCustomPort] = useState('')

  const invalidate = () =>
    queryClient.invalidateQueries({ queryKey: listSandboxesQueryKey() })

  const pauseMutation = useMutation({
    ...pauseSandboxMutation(),
    meta: { errorTitle: 'Failed to stop sandbox' },
    onSuccess: () => {
      invalidate()
      toast.success('Sandbox stopped')
    },
  })

  const resumeMutation = useMutation({
    ...resumeSandboxMutation(),
    meta: { errorTitle: 'Failed to resume sandbox' },
    onSuccess: () => {
      invalidate()
      toast.success('Sandbox resumed')
    },
  })

  const restartMutation = useMutation({
    ...restartSandboxMutation(),
    meta: { errorTitle: 'Failed to restart sandbox' },
    onSuccess: () => {
      invalidate()
      toast.success('Sandbox restarted')
    },
  })

  const extendMutation = useMutation({
    ...extendTimeoutMutation(),
    meta: { errorTitle: 'Failed to extend timeout' },
    onSuccess: (_data, vars) => {
      invalidate()
      const secs = vars.body?.extra_secs ?? 0
      toast.success(
        `Timeout extended by ${secs >= 3600 ? `${secs / 3600}h` : `${secs / 60}m`}`
      )
    },
  })

  const running = sandbox.status === 'running'
  const stopped = sandbox.status === 'stopped'
  // A sandbox being removed (reported as `stopping`) has no countdown and
  // no extend, but keeps Delete, which retries the removal.
  const { showCountdown, canDelete } = sandboxRowActions(sandbox.status)
  const hasPreview = Boolean(sandbox.preview_url_template) && running

  const timeLeft = showCountdown
    ? formatCountdown(sandbox.expires_at, now)
    : '—'
  const workspace = isWorkspace(sandbox)
  const expired = isSandboxExpired(sandbox, now)
  const idleDeadlineReached =
    workspace && new Date(sandbox.expires_at).getTime() <= now

  const openPort = (port: number) => {
    if (!sandbox.preview_url_template || port < 1 || port > 65535) return
    const url = sandbox.preview_url_template.replace('{port}', String(port))
    window.open(url, '_blank', 'noopener,noreferrer')
  }

  const customPortValid = useMemo(() => {
    if (!/^\d+$/.test(customPort)) return false
    const n = Number(customPort)
    return n >= 1 && n <= 65535
  }, [customPort])

  // Whole card is clickable so rows behave like links, but we stop the
  // click propagation on every interactive control below. Background
  // click → detail; button click → that button's action only.
  const goToDetail = () => navigate(`/sandboxes/${sandbox.id}`)
  const stop = (e: React.MouseEvent) => e.stopPropagation()

  return (
    <Card
      className={`cursor-pointer transition-colors hover:bg-muted/50 ${
        expired ? 'border-destructive/40' : ''
      }`}
      onClick={goToDetail}
    >
      <CardContent className="py-4 space-y-3">
        {/* Identity row + action cluster */}
        <div className="flex flex-col gap-3 lg:flex-row lg:items-start lg:justify-between">
          <div className="min-w-0 space-y-1">
            <div className="flex items-center gap-2 flex-wrap">
              <Link
                to={`/sandboxes/${sandbox.id}`}
                onClick={stop}
                className="font-semibold leading-none hover:underline truncate"
              >
                {sandbox.name}
              </Link>
              <Badge variant={statusVariant(sandbox.status)}>
                {workspace && stopped ? 'sleeping' : sandbox.status}
              </Badge>
              {/* A workspace behaves differently from an ephemeral sandbox —
                  it wakes on access instead of erroring — so it has to look
                  different, or "stopped" reads as broken rather than idle. */}
              {isWorkspace(sandbox) && (
                <Badge
                  variant="outline"
                  title="Persistent workspace: suspends when idle, wakes on the next command"
                >
                  workspace
                </Badge>
              )}
              <SandboxNodeBadge
                sandbox={sandbox}
                canOpenNode={canViewNodes(user?.role)}
                onClick={stop}
              />
              {sandbox.image && (
                <span className="font-mono text-xs text-muted-foreground truncate">
                  {sandbox.image}
                </span>
              )}
            </div>
            <div
              className="flex items-center gap-2 text-xs font-mono text-muted-foreground"
              onClick={stop}
            >
              <span className="truncate">{sandbox.id}</span>
              <CopyButton
                value={sandbox.id}
                minimal
                className="h-5 w-5 shrink-0"
              />
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-2" onClick={stop}>
            {hasPreview && (
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <Button size="sm" className="gap-1">
                    <ExternalLink className="h-4 w-4" />
                    Open preview
                    <ChevronDown className="h-3 w-3 opacity-70" />
                  </Button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="end" className="w-56">
                  {DEFAULT_PORTS.map((p) => (
                    <DropdownMenuItem
                      key={p.port}
                      onClick={() => openPort(p.port)}
                      className="justify-between"
                    >
                      <span className="font-mono text-xs">:{p.port}</span>
                      <span className="text-muted-foreground text-xs">
                        {p.label}
                      </span>
                    </DropdownMenuItem>
                  ))}
                  <DropdownMenuSeparator />
                  <div className="p-2 space-y-1.5">
                    <Label
                      htmlFor={`port-${sandbox.id}`}
                      className="text-[11px] text-muted-foreground"
                    >
                      Custom port
                    </Label>
                    <form
                      className="flex items-center gap-1.5"
                      onSubmit={(e) => {
                        e.preventDefault()
                        if (customPortValid) openPort(Number(customPort))
                      }}
                    >
                      <Input
                        id={`port-${sandbox.id}`}
                        type="number"
                        min={1}
                        max={65535}
                        placeholder="4321"
                        value={customPort}
                        onChange={(e) => setCustomPort(e.target.value)}
                        className="h-8 text-xs"
                      />
                      <Button
                        type="submit"
                        size="sm"
                        variant="outline"
                        className="h-8"
                        disabled={!customPortValid}
                      >
                        Go
                      </Button>
                    </form>
                  </div>
                </DropdownMenuContent>
              </DropdownMenu>
            )}

            {running && (
              <Button
                variant="outline"
                size="sm"
                onClick={() =>
                  pauseMutation.mutate({ path: { id: sandbox.id } })
                }
                disabled={pauseMutation.isPending}
              >
                <Square className="mr-1 h-4 w-4" />
                Stop
              </Button>
            )}
            {stopped && (
              <Button
                variant="outline"
                size="sm"
                onClick={() =>
                  resumeMutation.mutate({ path: { id: sandbox.id } })
                }
                disabled={resumeMutation.isPending}
              >
                <Play className="mr-1 h-4 w-4" />
                Resume
              </Button>
            )}
            {running && (
              <Button
                variant="outline"
                size="sm"
                onClick={() =>
                  restartMutation.mutate({ path: { id: sandbox.id } })
                }
                disabled={restartMutation.isPending}
                title="Restart"
              >
                <RotateCw className="h-4 w-4" />
              </Button>
            )}
            {canDelete && (
              <Button
                variant="outline"
                size="sm"
                onClick={() => onDeleteRequest(sandbox)}
                className="text-destructive hover:text-destructive"
                title="Delete"
              >
                <Trash2 className="h-4 w-4" />
              </Button>
            )}
          </div>
        </div>

        {/* Live countdown + inline extend — hidden for destroyed rows and
            removals in progress */}
        {showCountdown && (
          <div
            className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between pt-1 border-t"
            onClick={stop}
          >
            <div className="flex items-center gap-4 flex-wrap pt-2">
              <div className="flex items-center gap-2">
                {/* For a workspace this clock counts down to *suspension*,
                    not destruction, and a suspended one wakes on the next
                    command — so it is never shown in destructive red. */}
                <Timer
                  className={`h-4 w-4 ${
                    expired && !workspace
                      ? 'text-destructive'
                      : 'text-muted-foreground'
                  }`}
                />
                <div className="leading-tight">
                  <div
                    className={`font-mono text-xs tabular-nums ${
                      expired && !workspace ? 'text-destructive' : ''
                    }`}
                  >
                    {workspace && stopped
                      ? 'sleeping — wakes on next use'
                      : idleDeadlineReached
                        ? 'suspending idle compute…'
                        : expired
                          ? 'expired'
                          : `${timeLeft} ${workspace ? 'to suspend' : 'left'}`}
                  </div>
                  <div className="text-xs text-muted-foreground">
                    created {formatAge(sandbox.created_at, now)}
                  </div>
                </div>
              </div>
            </div>
            <div className="flex items-center gap-1.5 pt-2 sm:pt-0">
              <span className="text-xs text-muted-foreground mr-1">
                Extend:
              </span>
              <Button
                variant="outline"
                size="sm"
                className="h-7 text-xs"
                onClick={() =>
                  extendMutation.mutate({
                    path: { id: sandbox.id },
                    body: { extra_secs: 900 },
                  })
                }
                disabled={extendMutation.isPending}
              >
                +15m
              </Button>
              <Button
                variant="outline"
                size="sm"
                className="h-7 text-xs"
                onClick={() =>
                  extendMutation.mutate({
                    path: { id: sandbox.id },
                    body: { extra_secs: 3600 },
                  })
                }
                disabled={extendMutation.isPending}
              >
                +1h
              </Button>
              <Button
                variant="outline"
                size="sm"
                className="h-7 text-xs"
                onClick={() =>
                  extendMutation.mutate({
                    path: { id: sandbox.id },
                    body: { extra_secs: 14400 },
                  })
                }
                disabled={extendMutation.isPending}
              >
                +4h
              </Button>
            </div>
          </div>
        )}
      </CardContent>
    </Card>
  )
}
