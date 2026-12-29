// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  memberProgress,
  type MemberProgressInput,
} from '@/lib/cluster-member-progress'
import { linkedResourceCopy } from '@/lib/service-link-copy'
import {
  clusterDownMembers,
  canOfferPromote,
  clusterHasNoWritablePrimary,
  describeClusterMember,
  memberRemovalBreaksQuorum,
} from '@/lib/cluster-member-status'
import { serviceRefreshQueryKeys } from '@/lib/service-refresh-keys'
import { announceMutationFailure } from '@/lib/mutation-error-toast'
import { announceKeptVolumes } from '@/lib/kept-volumes'
import type { ProblemDetails, RemovalWithKeptVolumes } from '@/api/client'
import { serviceDeletionPlan } from '@/lib/lost-service-deletion'
import { ROUTE_FAILURE_IGNORE_REFUSAL } from '@/lib/route-query-failures'
import { formatParameterValue } from '@/components/storage/edit-service-payload'
import {
  adminListNodesOptions,
  deleteServiceMutation,
  getClusterHealthOptions,
  getClusterHealthQueryKey,
  getProjectsOptions,
  getRestoredDatabasesQueryKey,
  getServiceOptions,
  getServiceClusterDnsQueryKey,
  getServicePreviewEnvironmentVariablesMaskedOptions,
  linkServiceToProjectMutation,
  promoteClusterMemberMutation,
  listServiceProjectsOptions,
  startServiceMutation,
  stopServiceMutation,
} from '@/api/client/@tanstack/react-query.gen'
import {
  revealServiceEnvironmentVariables,
  revealServiceParameter,
} from '@/api/client/sdk.gen'
import { cn } from '@/lib/utils'
import {
  externalServiceBackupsQueryKey,
  listExternalServiceBackupsOptions,
} from '@/lib/external-service-backups'
import { ClusterHealthPanel } from '@/components/storage/ClusterHealthPanel'
import { MonitoringCard } from '@/components/storage/MonitoringCard'
import { EditServiceDialog } from '@/components/storage/EditServiceDialog'
import { ServiceResourcesPanel } from '@/components/storage/ServiceResourcesPanel'
import { ServiceTlsCard } from '@/components/storage/ServiceTlsCard'
import { RestoredDatabasesPanel } from '@/components/storage/RestoredDatabasesPanel'
import { ServiceHealthcheckCard } from '@/components/storage/ServiceHealthcheckCard'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { MajorUpgradeDialog } from '@/components/storage/MajorUpgradeDialog'
import { MajorUpgradeMenuItem } from '@/components/storage/MajorUpgradeMenuItem'
import {
  ServiceHealthBadge,
  ServiceHealthCard,
} from '@/components/storage/ServiceHealthCard'
import { WalHealthPanel } from '@/components/storage/WalHealthPanel'
import { backupDestinationsOptions } from '@/components/storage/backup-destinations-query'
import { TriggerBackupDialog } from '@/components/storage/TriggerBackupDialog'
import {
  ScheduleBackupsAction,
  ServiceBackupsEmpty,
} from '@/components/storage/ServiceBackupSetup'
import {
  SERVICE_BACKUPS_ANCHOR,
  backupDestinationState,
} from '@/lib/service-backup-setup'
import { ActiveRestoreBanner } from '@/pages/service-restore/ActiveRestoreBanner'
import { MigrateS3Dialog } from '@/components/storage/MigrateS3Dialog'
import { UpgradeServiceDialog } from '@/components/storage/UpgradeServiceDialog'
import { s3EngineLabel, s3MigrationSupported } from '@/lib/s3-engine'
import {
  listPgUpgrades,
  phaseIndex,
  PG_UPGRADE_PHASES,
  isTerminal,
} from '@/lib/pg-upgrades'
import { Badge } from '@/components/ui/badge'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import {
  Command,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
} from '@/components/ui/command'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { EnvVariablesDisplay } from '@/components/ui/env-variables-display'
import { ServiceLogo } from '@/components/ui/service-logo'
import { RefreshButton } from '@/components/ui/refresh-button'
import { Skeleton } from '@/components/ui/skeleton'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { ServiceClusterDnsWarning } from '@/components/storage/ServiceClusterDnsWarning'
import { clusterDnsNeedsRecheck } from '@/components/storage/cluster-dns-warning'
import { ServiceFailedCallout } from '@/components/storage/ServiceFailedCallout'
import { ServiceReadinessPanel } from '@/components/storage/ServiceReadinessPanel'
import { serviceRefetchInterval } from '@/lib/service-readiness'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import {
  createCredentialRevealGuard,
  credentialValueForScope,
} from '@/lib/credential-reveal-state'
import { maskValue } from '@/lib/masking'
import { iconForServiceType } from '@/lib/serviceIcons'
import {
  Button,
  Callout,
  CopyAction,
  Detail,
  PageState,
  Status,
  fmtBytes,
  fmtDateTime,
  fmtRelativeTime,
  useUrlState,
  type DetailFact,
  type StatusTone,
} from '@temps-sdk/ds'
import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  AlertCircle,
  Activity,
  ArrowLeft,
  ArrowUpCircle,
  CheckCircle2,
  ChevronDown,
  Clock,
  Database,
  Eye,
  EyeOff,
  HardDrive,
  Link2,
  Loader2,
  Pencil,
  Plus,
  Radio,
  RefreshCcw,
  RotateCcw,
  DatabaseZap,
  ScrollText,
  Server,
  Trash2,
  XCircle,
  BarChart2,
} from 'lucide-react'
import { useCallback, useEffect, useRef, useState } from 'react'
import { Link, useLocation, useNavigate, useParams } from 'react-router'
import { isVerifiedNotFound } from '@/lib/read-failure'
import { toast } from 'sonner'
import { toastRedeployAfterLinkChange } from '@/lib/service-link-redeploy'
import { LogIngestBudgetWarning } from '@/components/observability/LogIngestBudgetNotice'
import { scrollToElementId } from '@/lib/scroll-to-element'

/**
 * Pick the role label to render for a cluster member.
 *
 * `live_state` (from the pg_auto_failover monitor) is the source of
 * truth for "primary" — it flips the moment failover or a manual
 * promotion lands. `role` (from `service_members.role`) is config
 * state: `monitor` for the orchestrator, `replica` for every data
 * node. Showing the stored `role` for primaries was the bug behind
 * "two primaries" displayed after a failover.
 *
 * Rules:
 *   - monitor row → "monitor" (no live_state ever)
 *   - live_state in {primary, single} → "primary"
 *   - live_state set to anything else (secondary, catchingup, …) → "replica"
 *   - live_state missing (monitor unreachable, just-created) → fall back
 *     to stored `role` so the UI doesn't suddenly say "replica" for
 *     every node when the monitor blips
 */
/**
 * Compact wall-clock duration: `<1s`, `42s`, `1m 5s`, `2h 13m`.
 * Sub-second durations render as `<1s` so a backup that legitimately
 * finished doesn't look like a zero-duration ghost row.
 */
function formatShortDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return '<1s'
  const seconds = Math.floor(ms / 1000)
  if (seconds === 0) return '<1s'
  if (seconds < 60) return `${seconds}s`
  const minutes = Math.floor(seconds / 60)
  const remSeconds = seconds % 60
  if (minutes < 60) {
    return remSeconds ? `${minutes}m ${remSeconds}s` : `${minutes}m`
  }
  const hours = Math.floor(minutes / 60)
  const remMinutes = minutes % 60
  return remMinutes ? `${hours}h ${remMinutes}m` : `${hours}h`
}

/** A running service, or one still waiting on its readiness check, can be stopped. */
function isStoppable(status: string): boolean {
  return status === 'running' || status === 'starting'
}

export function ServiceDetail() {
  const { id } = useParams<{ id: string }>()
  const location = useLocation()
  const { setBreadcrumbs } = useBreadcrumbs()
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const [isDeleteDialogOpen, setIsDeleteDialogOpen] = useState(false)
  const [isUpgradeDialogOpen, setIsUpgradeDialogOpen] = useState(false)
  const [isMigrateS3DialogOpen, setIsMigrateS3DialogOpen] = useState(false)
  const [isMajorUpgradeDialogOpen, setIsMajorUpgradeDialogOpen] =
    useState(false)
  const [isEditDialogOpen, setIsEditDialogOpen] = useState(false)
  const [isBackupDialogOpen, setIsBackupDialogOpen] = useState(false)
  const [isStopDialogOpen, setIsStopDialogOpen] = useState(false)
  const [memberToRemove, setMemberToRemove] = useState<{
    id: number
    container_name: string
    role: string
  } | null>(null)
  const [memberToPromote, setMemberToPromote] = useState<{
    id: number
    container_name: string
  } | null>(null)
  const [error, setError] = useState<string | null>(null)
  const prevStatusRef = useRef<string | undefined>(undefined)
  const [visibleParameters, setVisibleParameters] = useState<Set<string>>(
    new Set()
  )
  const [revealedParameters, setRevealedParameters] = useState<
    Record<string, { value: string; scope: string }>
  >({})
  const [revealingParameters, setRevealingParameters] = useState<
    Record<string, { token: string; scope: string }>
  >({})
  const parameterRevealGuard = useRef(createCredentialRevealGuard())
  const clearParameterReveals = useCallback(() => {
    setVisibleParameters(new Set())
    setRevealedParameters({})
    setRevealingParameters({})
  }, [])

  const {
    data: service,
    isLoading,
    error: queryError,
    refetch,
    isFetching: isFetchingService,
  } = useQuery({
    ...getServiceOptions({
      path: { id: parseInt(id!) },
    }),
    enabled: !!id,
    refetchInterval: (query) =>
      serviceRefetchInterval(query.state.data?.service),
  })
  const parameterRevealScope = `${id}:${location.key}:${service?.service.updated_at ?? 'loading'}`

  useEffect(() => {
    const guard = createCredentialRevealGuard()
    parameterRevealGuard.current = guard
    // eslint-disable-next-line react-hooks/set-state-in-effect
    clearParameterReveals()
    return () => guard.invalidate()
  }, [parameterRevealScope, clearParameterReveals])

  // Query for PostgreSQL major-version upgrades. Only relevant for postgres
  // services; harmless for others (the query is enabled conditionally below).
  const isPostgres = service?.service?.service_type === 'postgres'
  // The Cluster members card reads each member's state from the monitor,
  // not just its container. Same query (and cache entry) as the Cluster
  // health panel below, so it is fetched once.
  const isPostgresCluster =
    isPostgres && service?.service?.topology === 'cluster'
  // Whether a member's node is lost decides how many data members its
  // removal must leave, as on the server. Without access to the node list
  // (it needs SettingsRead) the member's own `unreachable` mark stands in,
  // so a refusal is expected and not reported as a page failure.
  const { data: nodeList } = useQuery({
    ...adminListNodesOptions(),
    enabled: !!id && isPostgresCluster,
    retry: false,
    refetchInterval: 15000,
    meta: { routeFailure: ROUTE_FAILURE_IGNORE_REFUSAL },
  })
  const clusterHealthQuery = useQuery({
    ...getClusterHealthOptions({ path: { id: parseInt(id!) } }),
    enabled: !!id && isPostgresCluster,
    refetchInterval: 5000,
    staleTime: 0,
  })
  const clusterHealth = {
    report: clusterHealthQuery.data,
    failed: clusterHealthQuery.isError,
  }
  const { data: pgUpgrades } = useQuery({
    queryKey: ['pg-upgrades', id],
    queryFn: () => listPgUpgrades(parseInt(id!)),
    enabled: !!id && isPostgres,
    // Poll every 3s while any upgrade is still running so the card reflects
    // phase progression without a manual refresh.
    refetchInterval: (query) => {
      const rows = query.state.data
      if (!rows) return false
      return rows.some((u) => !isTerminal(u.status)) ? 3000 : false
    },
  })

  // Query for environment variables
  const {
    data: envVars,
    isLoading: envVarsLoading,
    error: envVarsError,
  } = useQuery({
    ...getServicePreviewEnvironmentVariablesMaskedOptions({
      path: { id: parseInt(id!) },
    }),
    enabled: !!id,
    staleTime: 5 * 60 * 1000, // Cache for 5 minutes
  })

  // Query for linked projects
  const {
    data: linkedProjectsResponse,
    isLoading: linkedProjectsLoading,
    refetch: refetchLinkedProjects,
  } = useQuery({
    ...listServiceProjectsOptions({
      path: { id: parseInt(id!) },
    }),
    enabled: !!id,
  })

  // All projects for the link popover
  const { data: allProjectsData } = useQuery({
    ...getProjectsOptions({ query: { page: 1, per_page: 100 } }),
  })

  // Backups for this service — single DB-only query, no S3 fan-out.
  // Replaces the previous multi-source fan-out that issued one slow S3 scan
  // per configured source on every page load.
  const serviceId = id ? parseInt(id) : undefined
  // Pagination lives in the URL (RULES.md "the URL is the state") so a
  // refreshed or shared link reproduces the same backups page.
  const { get: getBackupsUrlState, patch: patchBackupsUrlState } =
    useUrlState<'backupsPage'>()
  const backupsPage = Math.max(
    1,
    Number(getBackupsUrlState('backupsPage') ?? '1') || 1
  )
  const setBackupsPage = useCallback(
    (page: number) =>
      patchBackupsUrlState({ backupsPage: page <= 1 ? undefined : page }),
    [patchBackupsUrlState]
  )
  const BACKUPS_PAGE_SIZE = 5

  const {
    data: serviceBackupsData,
    isLoading: isLoadingBackups,
    isFetching: isFetchingBackups,
    isPlaceholderData: isBackupsPlaceholderData,
    refetch: refetchBackups,
  } = useQuery({
    ...listExternalServiceBackupsOptions(
      serviceId,
      backupsPage,
      BACKUPS_PAGE_SIZE
    ),
    enabled: !!serviceId,
    // Keep the previous page (and its `total`) on screen while the next page
    // loads; without it `data` is undefined mid-navigation and the page-range
    // clamp below would read total=0 and bounce the user back to page 1.
    placeholderData: keepPreviousData,
  })

  const serviceBackups = serviceBackupsData?.backups ?? []

  // Backup destinations decide whether the Backups card can offer to back
  // this database up or must onboard a destination first.
  const backupSourcesQuery = useQuery({
    ...backupDestinationsOptions(),
    retry: false,
  })
  const backupSources = backupSourcesQuery.data ?? []
  const backupSetupState = backupDestinationState(backupSourcesQuery)
  const backupsTotalPages = Math.max(
    1,
    Math.ceil((serviceBackupsData?.total ?? 0) / BACKUPS_PAGE_SIZE)
  )

  useEffect(() => {
    // Only trust the total once the requested page has actually loaded: before
    // that (initial load, deep link, or placeholder data from the previous
    // page) the total is unknown or stale and must not clamp the page.
    if (!serviceBackupsData || isBackupsPlaceholderData) return
    if (backupsPage > backupsTotalPages) {
      // The server total can shrink after a backup is removed while this page
      // is open; synchronize the requested page back into the valid range.
      setBackupsPage(backupsTotalPages)
    }
  }, [
    backupsPage,
    backupsTotalPages,
    serviceBackupsData,
    isBackupsPlaceholderData,
    setBackupsPage,
  ])

  const paginatedBackups = serviceBackups

  const [isLinkPopoverOpen, setIsLinkPopoverOpen] = useState(
    () =>
      (
        location.state as {
          openLinkedProjects?: boolean
        } | null
      )?.openLinkedProjects === true
  )

  const linkService = useMutation({
    ...linkServiceToProjectMutation(),
    meta: { errorTitle: 'Failed to link service' },
    onSuccess: (_data, variables) => {
      toast.success('Service linked successfully')
      refetchLinkedProjects()
      void queryClient.invalidateQueries({
        queryKey: getRestoredDatabasesQueryKey({
          path: { id: variables.path.id },
        }),
      })
      setIsLinkPopoverOpen(false)
      const project = allProjectsData?.projects?.find(
        (candidate) => candidate.id === variables.body.project_id
      )
      if (project && service) {
        void toastRedeployAfterLinkChange(
          project,
          { kind: 'linked', serviceName: service.service.name },
          toast
        )
      }
    },
  })

  useEffect(() => {
    if (service) {
      setBreadcrumbs([
        { label: 'Databases', href: '/storage' },
        {
          label: service.service.name || 'Service Details',
          href: `/storage/${id}`,
        },
      ])
    } else {
      setBreadcrumbs([
        { label: 'Databases', href: '/storage' },
        { label: 'Service details', href: `/storage/${id}` },
      ])
    }
  }, [setBreadcrumbs, id, service])

  usePageTitle(service?.service?.name || 'Service Details')

  // Links back from backup setup land on the Backups card (`#backups`).
  const serviceLoaded = !!service
  useEffect(() => {
    if (!serviceLoaded || location.hash !== `#${SERVICE_BACKUPS_ANCHOR}`) return
    scrollToElementId(SERVICE_BACKUPS_ANCHOR, { behavior: 'smooth' })
  }, [serviceLoaded, location.hash])

  // Notify when cluster creation or a readiness-gated start settles
  useEffect(() => {
    const currentStatus = service?.service?.status
    const prevStatus = prevStatusRef.current
    const name = service?.service?.name ?? 'Service'
    if (prevStatus === 'creating' && currentStatus === 'running') {
      toast.success('Cluster created successfully')
    } else if (prevStatus === 'creating' && currentStatus === 'failed') {
      toast.error('Cluster creation failed')
    } else if (prevStatus === 'starting' && currentStatus === 'running') {
      toast.success(`${name} is ready and accepting requests`)
    } else if (prevStatus === 'starting' && currentStatus === 'failed') {
      toast.error(`${name} failed to initialize`)
    }
    // Running again may mean a new container (Stop then Start recreates one
    // without the cluster resolver), so its DNS warning is read again.
    if (clusterDnsNeedsRecheck(prevStatus, currentStatus) && id) {
      void queryClient.invalidateQueries({
        queryKey: getServiceClusterDnsQueryKey({
          path: { id: parseInt(id) },
        }),
      })
    }
    prevStatusRef.current = currentStatus
  }, [service?.service?.status, service?.service?.name, id, queryClient])

  const startService = useMutation({
    ...startServiceMutation(),
    meta: {
      errorTitle: 'Failed to start service',
    },
    onSuccess: () => {
      refetch()
      setError(null)
    },
  })

  const stopService = useMutation({
    ...stopServiceMutation(),
    meta: {
      errorTitle: 'Failed to stop service',
    },
    onSuccess: () => {
      toast.success('Service stopped successfully')
      refetch()
    },
  })

  const retryCluster = useMutation({
    mutationFn: async (options: {
      path: { id: number }
      body: { members: { role: string; node_id?: number }[] }
    }) => {
      const response = await fetch(
        `/api/external-services/${options.path.id}/retry`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          credentials: 'include',
          body: JSON.stringify(options.body),
        }
      )
      if (!response.ok) {
        const error = await response.json().catch(() => ({}))
        throw new Error(error.detail || 'Retry failed')
      }
      return response.json()
    },
    onSuccess: () => {
      toast.success('Cluster retry initiated')
      refetch()
    },
    onError: (error: Error) => {
      toast.error('Failed to retry cluster', {
        description: error.message,
      })
    },
  })

  // Remove a single member from a running cluster. The backend refuses
  // monitor / current primary / quorum-violating removals — surface the
  // detail message verbatim when that happens.
  const removeMember = useMutation({
    mutationFn: async (options: { serviceId: number; memberId: number }) => {
      const response = await fetch(
        `/api/external-services/${options.serviceId}/members/${options.memberId}`,
        {
          method: 'DELETE',
          credentials: 'include',
        }
      )
      if (!response.ok) {
        const err = await response.json().catch(() => ({}))
        throw new Error(err.detail || 'Failed to remove member')
      }
      return response.status === 204
        ? null
        : ((await response.json()) as RemovalWithKeptVolumes)
    },
    onSuccess: (removal) => {
      toast.success('Cluster member removed')
      announceKeptVolumes(removal)
      setMemberToRemove(null)
      refetch()
      queryClient.invalidateQueries({
        queryKey: getClusterHealthQueryKey({ path: { id: parseInt(id!) } }),
      })
    },
    onError: (error: Error) => {
      toast.error('Failed to remove cluster member', {
        description: error.message,
      })
    },
  })

  // Switch the primary over to a replica. The server refuses unless the
  // primary replicates synchronously and the replica has caught up, makes
  // the old primary read-only, waits for the replica to flush its last
  // write, then asks the failover monitor to promote; it answers with the
  // switchover's status, which the cluster panel keeps showing.
  const promoteMember = useMutation({
    ...promoteClusterMemberMutation(),
    meta: { errorTitle: 'Failed to promote cluster member' },
    onSuccess: (status) => {
      toast.success('Switchover started', { description: status.detail })
      setMemberToPromote(null)

      // Refetch immediately so the dialog closes onto fresh data, then a
      // few more times while the monitor finishes the promotion and the
      // role reconciler (5s tick) moves the role-aliased addresses.
      const ping = () => {
        refetch()
        queryClient.invalidateQueries({
          queryKey: getClusterHealthQueryKey({ path: { id: parseInt(id!) } }),
        })
      }
      ping()
      const delays = [1500, 3500, 6500, 10000]
      delays.forEach((ms) => setTimeout(ping, ms))
    },
    // A per-mutation onError replaces the app-wide default one, so announce
    // the refusal here (a permission or network error records no switchover
    // status). The cluster panel shows a recorded one too, with what state
    // the primary was left in.
    onError: (error, _variables, _onMutateResult, context) => {
      announceMutationFailure(error as unknown as ProblemDetails, context)
      queryClient.invalidateQueries({
        queryKey: getClusterHealthQueryKey({ path: { id: parseInt(id!) } }),
      })
    },
  })

  const deleteService = useMutation({
    ...deleteServiceMutation(),
    meta: {
      errorTitle: 'Failed to delete service',
    },
    onSuccess: (removal) => {
      toast.success('Service deleted successfully')
      announceKeptVolumes(removal)
      navigate('/storage')
    },
    onError: (error: any) => {
      toast.error('Failed to delete service', {
        description:
          error.detail || error.message || 'An unexpected error occurred',
      })
      setIsDeleteDialogOpen(false)
    },
  })

  const handleServiceAction = async () => {
    if (!service) return

    if (isStoppable(service.service.status)) {
      setIsStopDialogOpen(true)
    } else if (
      service.service.status === 'stopped' ||
      service.service.status === 'failed'
    ) {
      // Start can take 5–15s for Postgres (reconcile + recreate path).
      // toast.promise surfaces all three states without blocking the UI,
      // matching the rollback/promote patterns elsewhere in the app.
      toast.promise(startService.mutateAsync({ path: { id: parseInt(id!) } }), {
        loading: `Starting ${service.service.name}…`,
        success: `${service.service.name} started`,
      })
    }
  }

  const handleStop = async () => {
    stopService.mutate(
      { path: { id: parseInt(id!) } },
      { onSettled: () => setIsStopDialogOpen(false) }
    )
  }

  const deletionPlan = serviceDeletionPlan(service?.service.status ?? '')
  const handleDelete = () => {
    deleteService.mutate({
      path: { id: parseInt(id!) },
      ...(deletionPlan.unlink ? { query: { unlink: true } } : {}),
    })
  }

  if (isLoading) {
    return (
      <Detail
        title={<Skeleton className="h-7 w-56" />}
        facts={[0, 1, 2, 3].map(() => ({
          label: <Skeleton className="h-3 w-16" />,
          value: <Skeleton className="h-4 w-24" />,
        }))}
        main={
          <>
            <Skeleton className="h-40 w-full rounded-lg" />
            <Skeleton className="h-56 w-full rounded-lg" />
          </>
        }
        aside={<Skeleton className="h-48 w-full rounded-lg" />}
      />
    )
  }

  if (queryError && isVerifiedNotFound(queryError)) {
    return (
      <PageState
        variant="empty"
        icon={AlertCircle}
        title="Service not found"
        description="This storage service does not exist, or it has been deleted."
        action={
          <Button asChild>
            <Link to="/storage">All storage services</Link>
          </Button>
        }
      />
    )
  }

  // A failed refresh keeps the loaded page (and its open dialogs); only a
  // service that never loaded is replaced by the error.
  if (!service) {
    return (
      <PageState
        variant="failed"
        icon={AlertCircle}
        title="Couldn't load service"
        description="This service may not exist, or you may not have permission to view it."
        action={<Button onClick={() => void refetch()}>Retry</Button>}
      />
    )
  }

  // Mirrors the Badge tone previously hand-rolled on the status pill —
  // the Detail template's single verdict, derived from the record's own
  // status field. `creating` maps to the `running` tone (spinner) since
  // that's the tone family for "in progress".
  const SERVICE_STATUS_VERDICT: Record<
    string,
    { tone: StatusTone; label: string }
  > = {
    running: { tone: 'ok', label: 'Running' },
    stopped: { tone: 'idle', label: 'Stopped' },
    pending: { tone: 'running', label: 'Pending' },
    creating: { tone: 'running', label: 'Creating' },
    starting: { tone: 'running', label: 'Starting' },
    restarting: { tone: 'running', label: 'Restarting' },
    failed: { tone: 'error', label: 'Failed' },
    // Its node stopped sending heartbeats and was failed over.
    unavailable: { tone: 'error', label: 'Node lost' },
  }
  // A running cluster with a member whose container is not running is not
  // "Running": that is how a cluster without its monitor looked healthy.
  const downMembers =
    service.service.topology === 'cluster'
      ? clusterDownMembers(
          service.service.status,
          service.service.members ?? []
        )
      : undefined
  // A running cluster with no member that can take a write is an outage
  // for every linked app, whatever its own status says (F-ui-4).
  const noWritablePrimary =
    service.service.topology === 'cluster' &&
    service.service.status === 'running' &&
    clusterHasNoWritablePrimary(clusterHealth, service.service.members ?? [])
  const verdict = noWritablePrimary
    ? { tone: 'error' as StatusTone, label: 'No writable primary' }
    : downMembers
      ? { tone: 'warn' as StatusTone, label: 'Degraded' }
      : (SERVICE_STATUS_VERDICT[service.service.status] ?? {
          tone: 'idle' as StatusTone,
          label: service.service.status,
        })

  const s3Engine = s3EngineLabel(
    service.service.service_type,
    service.current_parameters
  )
  const canMigrateS3 = s3MigrationSupported(
    service.service.service_type,
    service.current_parameters
  )

  const facts: DetailFact[] = [
    {
      label: 'Type',
      value: (
        <span className="inline-flex items-center gap-1.5">
          <ServiceLogo
            service={service.service.service_type}
            className="h-3.5 w-3.5"
          />
          {service.service.service_type}
        </span>
      ),
    },
    ...(s3Engine ? [{ label: 'Engine', value: s3Engine }] : []),
    {
      label: 'Topology',
      value:
        service.service.topology === 'cluster'
          ? `Cluster (${service.service.members?.length ?? 0})`
          : 'Standalone',
    },
    {
      label: 'Health',
      value:
        service.service.status === 'running' ? (
          <ServiceHealthBadge serviceId={parseInt(id!)} />
        ) : (
          '—'
        ),
    },
    {
      label: 'Created',
      value: (
        <span title={fmtDateTime(service.service.created_at)}>
          {fmtRelativeTime(service.service.created_at)}
        </span>
      ),
    },
  ]

  return (
    <>
      <Detail
        title={service.service.name}
        verdict={<Status tone={verdict.tone} label={verdict.label} />}
        facts={facts}
        actions={
          <>
            <RefreshButton
              queryKeys={serviceRefreshQueryKeys(
                service.service.id,
                id,
                externalServiceBackupsQueryKey(service.service.id)
              )}
            />
            {/*
              Linked projects: collapsed into a header chip so the body of the
              page can stay focused on Health + Configuration. Click to see the
              list and link more projects inline.
            */}
            <Popover
              open={isLinkPopoverOpen}
              onOpenChange={setIsLinkPopoverOpen}
            >
              <PopoverTrigger asChild>
                <Button
                  variant="outline"
                  size="sm"
                  className="min-h-12 gap-2 sm:min-h-8"
                >
                  <Link2 className="h-4 w-4" />
                  {linkedProjectsLoading ? (
                    <Loader2 className="h-3 w-3 animate-spin" />
                  ) : (
                    <span>{linkedProjectsResponse?.length || 0} linked</span>
                  )}
                </Button>
              </PopoverTrigger>
              <PopoverContent className="w-[320px] p-0" align="end">
                <div className="border-b p-3">
                  <p className="text-xs font-medium text-muted-foreground">
                    Linked services
                  </p>
                  <LinkedResourceNote
                    serviceType={service.service.service_type}
                  />
                  {linkedProjectsLoading ? (
                    <div className="mt-2 flex items-center gap-2 text-xs text-muted-foreground">
                      <Loader2 className="h-3 w-3 animate-spin" />
                      Loading…
                    </div>
                  ) : linkedProjectsResponse &&
                    linkedProjectsResponse.length > 0 ? (
                    <ul className="mt-2 space-y-1">
                      {linkedProjectsResponse.map((link) => (
                        <li
                          key={link.id}
                          className="flex items-center justify-between gap-2 text-sm"
                        >
                          <span className="truncate">{link.project.slug}</span>
                          <Link
                            to={`/projects/${link.project.slug}`}
                            className="text-xs text-muted-foreground hover:text-foreground"
                          >
                            View →
                          </Link>
                        </li>
                      ))}
                    </ul>
                  ) : (
                    <p className="mt-2 text-xs text-muted-foreground">
                      No services linked yet.
                    </p>
                  )}
                </div>
                <Command>
                  <CommandInput placeholder="Link a service..." />
                  <CommandList>
                    <CommandEmpty>No services found.</CommandEmpty>
                    <CommandGroup>
                      {allProjectsData?.projects
                        ?.filter(
                          (p) =>
                            !linkedProjectsResponse?.some(
                              (lp) => lp.project.id === p.id
                            )
                        )
                        .map((project) => (
                          <CommandItem
                            key={project.id}
                            value={project.slug}
                            onSelect={() => {
                              linkService.mutate({
                                path: { id: parseInt(id!) },
                                body: { project_id: project.id },
                              })
                            }}
                          >
                            {project.slug}
                          </CommandItem>
                        ))}
                    </CommandGroup>
                  </CommandList>
                </Command>
              </PopoverContent>
            </Popover>

            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button
                  variant="outline"
                  size="sm"
                  className="min-h-12 gap-2 sm:min-h-8"
                >
                  <Eye className="h-4 w-4" />
                  Explore
                  <ChevronDown className="h-3.5 w-3.5 text-muted-foreground" />
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end" className="min-w-48">
                {service.service.status === 'running' && (
                  <DropdownMenuItem asChild className="min-h-12 sm:min-h-8">
                    <Link to={`/storage/${id}/monitoring`}>
                      <Activity className="mr-2 h-4 w-4" />
                      Monitoring
                    </Link>
                  </DropdownMenuItem>
                )}
                <DropdownMenuItem asChild className="min-h-12 sm:min-h-8">
                  <Link to={`/storage/${id}/browse`}>
                    <Database className="mr-2 h-4 w-4" />
                    Browse data
                  </Link>
                </DropdownMenuItem>
                <DropdownMenuItem asChild className="min-h-12 sm:min-h-8">
                  <Link to={`/storage/${id}/logs`}>
                    <ScrollText className="mr-2 h-4 w-4" />
                    Logs
                  </Link>
                </DropdownMenuItem>
                {service.service.service_type === 'postgres' && (
                  <DropdownMenuItem asChild className="min-h-12 sm:min-h-8">
                    <Link to={`/storage/${id}/query-performance`}>
                      <BarChart2 className="mr-2 h-4 w-4" />
                      Query performance
                    </Link>
                  </DropdownMenuItem>
                )}
              </DropdownMenuContent>
            </DropdownMenu>
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button
                  variant="outline"
                  size="sm"
                  className="min-h-12 gap-2 sm:min-h-8"
                >
                  Actions
                  <ChevronDown className="h-3.5 w-3.5 text-muted-foreground" />
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end">
                <DropdownMenuItem
                  className="min-h-12 sm:min-h-8"
                  onClick={() => setIsBackupDialogOpen(true)}
                >
                  <HardDrive className="h-4 w-4 mr-2" />
                  Backup
                </DropdownMenuItem>
                <DropdownMenuItem
                  className="min-h-12 sm:min-h-8"
                  onClick={() => navigate(`/storage/${parseInt(id!)}/restore`)}
                >
                  <RotateCcw className="h-4 w-4 mr-2" />
                  Restore…
                </DropdownMenuItem>
                <DropdownMenuItem
                  className="min-h-12 sm:min-h-8"
                  onClick={() =>
                    navigate(`/storage/${parseInt(id!)}/import-data`)
                  }
                >
                  <DatabaseZap className="h-4 w-4 mr-2" />
                  Import data…
                </DropdownMenuItem>
                <DropdownMenuItem
                  className="min-h-12 sm:min-h-8"
                  onClick={() => setIsEditDialogOpen(true)}
                >
                  <Pencil className="h-4 w-4 mr-2" />
                  Edit
                </DropdownMenuItem>
                {/* An upgrade replaces the container, which the server
                    refuses for a service on a worker node. */}
                {service.service.node_id == null ? (
                  <DropdownMenuItem
                    className="min-h-12 sm:min-h-8"
                    onClick={() => setIsUpgradeDialogOpen(true)}
                  >
                    <ArrowUpCircle className="h-4 w-4 mr-2" />
                    Upgrade
                  </DropdownMenuItem>
                ) : null}
                {canMigrateS3 ? (
                  <DropdownMenuItem
                    className="min-h-12 sm:min-h-8"
                    onClick={() => setIsMigrateS3DialogOpen(true)}
                  >
                    <DatabaseZap className="h-4 w-4 mr-2" />
                    Migrate data from another S3 service…
                  </DropdownMenuItem>
                ) : null}
                <MajorUpgradeMenuItem
                  service={service.service}
                  onSelect={() => setIsMajorUpgradeDialogOpen(true)}
                />
                <DropdownMenuSeparator />
                <DropdownMenuItem
                  onClick={handleServiceAction}
                  disabled={
                    service.service.status === 'creating' ||
                    startService.isPending ||
                    stopService.isPending
                  }
                  className={cn(
                    'min-h-12 sm:min-h-8',
                    isStoppable(service.service.status) &&
                      'text-destructive focus:text-destructive'
                  )}
                >
                  {startService.isPending || stopService.isPending ? (
                    <Loader2 className="h-4 w-4 mr-2 animate-spin" />
                  ) : isStoppable(service.service.status) ? (
                    <AlertCircle className="h-4 w-4 mr-2" />
                  ) : (
                    <RefreshCcw className="h-4 w-4 mr-2" />
                  )}
                  {isStoppable(service.service.status)
                    ? 'Stop'
                    : service.service.status === 'creating'
                      ? 'Creating...'
                      : 'Start'}
                </DropdownMenuItem>
                <DropdownMenuSeparator />
                <DropdownMenuItem
                  onClick={() => setIsDeleteDialogOpen(true)}
                  className="min-h-12 text-destructive focus:text-destructive sm:min-h-8"
                >
                  <Trash2 className="h-4 w-4 mr-2" />
                  Delete
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          </>
        }
        main={
          <>
            {error ? <Callout tone="error">{error}</Callout> : null}
            {queryError ? (
              <Callout tone="error" title="Couldn't refresh service">
                Showing the last loaded service.{' '}
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => void refetch()}
                  disabled={isFetchingService}
                >
                  Retry service
                </Button>
              </Callout>
            ) : null}

            <ActiveRestoreBanner serviceId={service.service.id} />

            {/* What the last restore brought back, and links missing its data. */}
            <RestoredDatabasesPanel
              key={service.service.id}
              serviceId={service.service.id}
              serviceType={service.service.service_type}
            />

            {/* This service's containers over the log ingestion budget. */}
            <LogIngestBudgetWarning
              scope={{ externalServiceId: service.service.id }}
            />

            {/*
              Why a service is still starting, or why it failed to
              initialize and what to do next. Renders nothing otherwise.
            */}
            <ServiceReadinessPanel
              serviceId={service.service.id}
              status={service.service.status}
              readiness={service.service.readiness}
              onRetry={handleServiceAction}
              retryPending={startService.isPending}
              onTryAnotherImage={
                service.service.node_id == null
                  ? () => setIsUpgradeDialogOpen(true)
                  : undefined
              }
              onRecreate={() => setIsDeleteDialogOpen(true)}
            />

            {/*
              Why a standalone service failed when the readiness panel has
              nothing to say, such as a creation that was interrupted, with
              Start and Delete. Renders nothing otherwise.
            */}
            <ServiceFailedCallout
              status={service.service.status}
              topology={service.service.topology}
              errorMessage={service.service.error_message}
              readiness={service.service.readiness}
              onStart={handleServiceAction}
              startPending={startService.isPending}
              onDelete={() => setIsDeleteDialogOpen(true)}
            />

            {/*
              A container that cannot resolve overlay addresses, so its
              backups cannot reach an object store on another node.
              Renders nothing otherwise.
            */}
            <ServiceClusterDnsWarning serviceId={service.service.id} />

            {/*
              Health is the highest-signal block on this page, so it sits
              directly under the header.
            */}
            {service.service.status === 'running' ? (
              <ServiceHealthCard serviceId={parseInt(id!)} />
            ) : null}

            {/*
            Postgres-only WAL bloat / archive misconfiguration surface. Renders
            nothing when there are no warnings, so it's safe to mount
            unconditionally for non-Postgres services (the component itself
            checks the type and bails before fetching).
          */}
            {service.service.status === 'running' ? (
              <WalHealthPanel
                serviceId={parseInt(id!)}
                serviceType={service.service.service_type}
                // A service on a worker node cannot change its image here
                // (the server refuses it), so it gets no upgrade action.
                onUpgrade={
                  service.service.node_id
                    ? undefined
                    : () => setIsUpgradeDialogOpen(true)
                }
                onBackup={() => setIsBackupDialogOpen(true)}
                isImported={!!service.current_parameters?.container_name}
              />
            ) : null}

            {service.service.status === 'running' && (
              <MonitoringCard
                serviceId={service.service.id}
                engine={service.service.service_type}
                dockerImage={
                  service.current_parameters?.docker_image ?? undefined
                }
                metricsEnabled={service.service.metrics_enabled ?? false}
                onMonitoringChange={() => refetch()}
                cluster={service.service.topology === 'cluster'}
              />
            )}

            {service.service.status === 'unavailable' && (
              <Callout
                tone="error"
                title="The node this service runs on is lost"
              >
                {service.service.error_message ??
                  `Node ${service.service.node_id ?? ''} is offline and was failed over.`}{' '}
                Deploys of linked projects fail until it is back. If it is gone
                for good, restore a backup onto another node, delete this
                service (deleting it also unlinks it from its projects), then
                link the projects to the restored service.
              </Callout>
            )}

            {downMembers && (
              <Callout tone="warning" title="Cluster member not running">
                {downMembers.join(', ')}{' '}
                {downMembers.length === 1 ? 'is' : 'are'} down. Temps is
                starting {downMembers.length === 1 ? 'it' : 'them'} again; the
                health history shows each attempt.
              </Callout>
            )}

            {/* Cluster Creation Progress */}
            {service.service.topology === 'cluster' &&
              service.service.status === 'creating' && (
                <Callout tone="info" title="Creating cluster members…">
                  Members are created one at a time, the monitor first. Each row
                  below shows what it is doing.
                </Callout>
              )}

            {/* Cluster Creation Failed */}
            {service.service.topology === 'cluster' &&
              service.service.status === 'failed' && (
                <Callout tone="error" title="Cluster creation failed">
                  <div className="flex items-center justify-between gap-4">
                    <span>
                      {(service.service as Record<string, unknown>)
                        .error_message
                        ? String(
                            (service.service as Record<string, unknown>)
                              .error_message
                          )
                        : 'An unknown error occurred.'}
                    </span>
                    <Button
                      size="sm"
                      variant="outline"
                      busy={retryCluster.isPending}
                      busyLabel="Retrying…"
                      onClick={() => {
                        // Reconstruct members from preserved service_members records,
                        // or send empty array to let the backend reconstruct.
                        const members =
                          service.service.members &&
                          service.service.members.length > 0
                            ? service.service.members.map(
                                (m: {
                                  role: string
                                  node_id?: number | null
                                }) => ({
                                  role: m.role,
                                  node_id: m.node_id ?? undefined,
                                })
                              )
                            : []
                        retryCluster.mutate({
                          path: { id: parseInt(id!) },
                          body: { members },
                        })
                      }}
                    >
                      <RefreshCcw className="h-4 w-4 mr-1" />
                      Retry
                    </Button>
                  </div>
                </Callout>
              )}

            {/* Cluster Members Section */}
            {service.service.topology === 'cluster' &&
              service.service.members &&
              service.service.members.length > 0 && (
                <Card>
                  <CardHeader>
                    <div className="flex items-start justify-between gap-2">
                      <div>
                        <CardTitle className="flex items-center gap-2">
                          <span>Cluster Members</span>
                          <Badge variant="outline">
                            {service.service.members.length}
                          </Badge>
                        </CardTitle>
                        <CardDescription>
                          pg_auto_failover cluster nodes
                        </CardDescription>
                      </div>
                      {/* Scaling is only safe while the cluster is healthy and
                        a monitor exists. Hide the button entirely otherwise
                        rather than opening a dialog that will fail. */}
                      {service.service.status === 'running' &&
                        service.service.service_type === 'postgres' &&
                        service.service.members.some(
                          (m) => m.role === 'monitor'
                        ) && (
                          <Button variant="outline" size="sm" asChild>
                            <Link to={`/storage/${id}/members/add`}>
                              <Plus className="h-4 w-4 mr-1" />
                              Add replica
                            </Link>
                          </Button>
                        )}
                    </div>
                  </CardHeader>
                  <CardContent>
                    <div className="space-y-2">
                      {service.service.members.map((member) => {
                        // The backend rejects removal of monitor + current
                        // primary + members below quorum; mirror those rules
                        // here so the UI doesn't show a button that will
                        // 400. A member whose node is lost protects nothing,
                        // so once the monitor confirms another member as
                        // the primary, it only needs one data member left.
                        const wouldBreakQuorum = memberRemovalBreaksQuorum(
                          member,
                          service.service.members ?? [],
                          nodeList?.nodes,
                          clusterHealth
                        )
                        // "Is this currently the primary?" is a runtime
                        // question — read live_state, not the stored role
                        // (which is now `replica` for every data node).
                        const presentation = describeClusterMember(
                          member,
                          clusterHealth
                        )
                        // Remove: only a member a current answer says is
                        // not the primary; an unknown role keeps it.
                        const removable =
                          member.role !== 'monitor' &&
                          presentation.confirmedNotPrimary &&
                          !wouldBreakQuorum &&
                          service.service.status === 'running'
                        // Promote: a running data member the monitor
                        // confirms is registered and not the primary.
                        // Backend re-validates.
                        const promotable = canOfferPromote(
                          member,
                          presentation,
                          service.service.status
                        )
                        return (
                          <div
                            key={member.id}
                            className="flex items-center justify-between gap-2 p-3 rounded-md border border-border"
                          >
                            <div className="flex items-center gap-3 min-w-0">
                              {member.status === 'creating' ? (
                                <Loader2 className="h-4 w-4 animate-spin text-muted-foreground flex-shrink-0" />
                              ) : (
                                <Server className="h-4 w-4 text-muted-foreground flex-shrink-0" />
                              )}
                              <div className="flex flex-col min-w-0">
                                <div className="flex min-w-0 items-center gap-2">
                                  <span className="font-mono text-sm truncate">
                                    {member.container_name}
                                  </span>
                                  <Badge
                                    variant={presentation.role.variant}
                                    className="capitalize text-xs"
                                    title={presentation.role.title}
                                  >
                                    {presentation.role.label}
                                  </Badge>
                                </div>
                                <div className="flex items-center gap-2 text-xs text-muted-foreground">
                                  {member.hostname && (
                                    <span>{member.hostname}</span>
                                  )}
                                  {member.port && <span>:{member.port}</span>}
                                  {member.node_id && (
                                    <span className="ml-1">
                                      (node {member.node_id})
                                    </span>
                                  )}
                                </div>
                                <MemberProgressLine member={member} />
                              </div>
                            </div>
                            <div className="flex items-center gap-2 flex-shrink-0">
                              <Badge
                                variant={presentation.status.variant}
                                className="capitalize"
                                title={presentation.status.title}
                              >
                                {member.status === 'creating' && (
                                  <Loader2 className="h-3 w-3 animate-spin mr-1" />
                                )}
                                {presentation.status.label}
                              </Badge>
                              {promotable && (
                                <Button
                                  variant="ghost"
                                  size="icon"
                                  className="h-8 w-8 text-muted-foreground hover:text-foreground"
                                  aria-label={`Promote ${member.container_name} to primary`}
                                  title="Promote to primary"
                                  onClick={() =>
                                    setMemberToPromote({
                                      id: member.id,
                                      container_name: member.container_name,
                                    })
                                  }
                                >
                                  <ArrowUpCircle className="h-4 w-4" />
                                </Button>
                              )}
                              {removable && (
                                <Button
                                  variant="ghost"
                                  size="icon"
                                  className="h-8 w-8 text-muted-foreground hover:text-destructive"
                                  aria-label={`Remove ${member.container_name}`}
                                  onClick={() =>
                                    setMemberToRemove({
                                      id: member.id,
                                      container_name: member.container_name,
                                      role: member.role,
                                    })
                                  }
                                >
                                  <Trash2 className="h-4 w-4" />
                                </Button>
                              )}
                            </div>
                          </div>
                        )
                      })}
                    </div>
                  </CardContent>
                </Card>
              )}

            {/* Per-cluster live health panel — reads from pg_auto_failover monitor */}
            {service.service.topology === 'cluster' &&
              service.service.service_type === 'postgres' && (
                <ClusterHealthPanel serviceId={service.service.id} />
              )}

            {/* Resources: container runtime, live CPU/mem, applied limits */}
            <ServiceResourcesPanel
              serviceId={service.service.id}
              serviceName={service.service.name}
            />

            {/* The container's Docker healthcheck and its overrides */}
            <ServiceHealthcheckCard
              serviceId={service.service.id}
              serviceName={service.service.name}
              serviceStatus={service.service.status}
            />

            {/* Server TLS for managed PostgreSQL (ADR-093) */}
            {service.service.service_type === 'postgres' && (
              <ServiceTlsCard
                serviceId={service.service.id}
                serviceName={service.service.name}
                serviceStatus={service.service.status}
              />
            )}

            {/* Backups Section */}
            <Card id={SERVICE_BACKUPS_ANCHOR} className="scroll-mt-20">
              <CardHeader>
                <div className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
                  <div className="space-y-1.5 min-w-0">
                    <CardTitle className="flex items-center gap-2">
                      <span>Backups</span>
                      <Badge variant="outline">
                        {isLoadingBackups ? (
                          <Loader2 className="h-3 w-3 animate-spin" />
                        ) : (
                          (serviceBackupsData?.total ?? 0)
                        )}
                      </Badge>
                    </CardTitle>
                    <CardDescription>
                      Backups of this service stored across your S3 sources
                    </CardDescription>
                  </div>
                  <div className="flex shrink-0 flex-wrap items-center gap-2">
                    <Button
                      variant="outline"
                      size="icon"
                      className="h-9 w-9"
                      aria-label="Refresh backups"
                      title="Refresh backups"
                      onClick={() => void refetchBackups()}
                      disabled={isFetchingBackups}
                    >
                      <RefreshCcw
                        className={cn(
                          'h-4 w-4',
                          isFetchingBackups && 'animate-spin'
                        )}
                      />
                    </Button>
                    <Button
                      variant="outline"
                      size="sm"
                      className="gap-2"
                      onClick={() => setIsBackupDialogOpen(true)}
                    >
                      <HardDrive className="h-4 w-4" />
                      <span className="hidden sm:inline">Trigger backup</span>
                      <span className="sm:hidden">Backup</span>
                    </Button>
                    <ScheduleBackupsAction
                      serviceId={service.service.id}
                      state={backupSetupState}
                      sources={backupSources}
                    />
                  </div>
                </div>
              </CardHeader>
              <CardContent>
                {isLoadingBackups ? (
                  <div className="flex items-center justify-center py-8">
                    <Loader2 className="h-4 w-4 animate-spin mr-2" />
                    <span className="text-sm text-muted-foreground">
                      Loading backups...
                    </span>
                  </div>
                ) : serviceBackups.length === 0 ? (
                  <ServiceBackupsEmpty
                    serviceId={service.service.id}
                    state={backupSetupState}
                    sources={backupSources}
                    onTriggerBackup={() => setIsBackupDialogOpen(true)}
                  />
                ) : (
                  <ul role="list" className="@container divide-y divide-border">
                    {paginatedBackups.map((backup) => {
                      const key =
                        backup.backup_id ||
                        String(backup.external_service_backup_id)
                      const state = backup.state || 'unknown'
                      const isCompleted = state === 'completed'
                      const isFailed = state === 'failed'
                      const isRunning =
                        state === 'running' || state === 'pending'

                      // Duration only when we have both endpoints. Sub-second
                      // backups render as `<1s` rather than `0s` so the user
                      // sees "yes, it really did finish".
                      const startedMs = new Date(backup.started_at).getTime()
                      const finishedMs = backup.finished_at
                        ? new Date(backup.finished_at).getTime()
                        : null
                      const durationLabel =
                        finishedMs && finishedMs > startedMs
                          ? formatShortDuration(finishedMs - startedMs)
                          : null

                      const linkTo = backup.backup_id
                        ? `/backups/s3-sources/${backup.s3_source_id}/backups/${backup.backup_id}`
                        : `/backups/s3-sources/${backup.s3_source_id}`

                      // All backups in this list belong to the current
                      // service, so the icon is the service type (postgres
                      // -> Database, mongodb -> Leaf, redis -> Server, …).
                      // Using `service.service.service_type` directly keeps
                      // the row in lock-step with the page header even when
                      // the backend hasn't surfaced an `engine` field on
                      // this entry yet (legacy rows).
                      const ServiceIcon = iconForServiceType(
                        service.service.service_type
                      )

                      return (
                        <li key={key}>
                          <Link
                            to={linkTo}
                            className="flex items-center gap-3 py-3 transition-colors hover:bg-muted/40 focus:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:rounded-md @md:gap-4 -mx-2 px-2"
                          >
                            <div className="flex size-9 shrink-0 items-center justify-center rounded-md bg-muted">
                              <ServiceIcon className="size-4 text-muted-foreground" />
                            </div>

                            {/* Title + meta. Lead with the human-readable
                              service/source line, secondary line packs the
                              actionable detail (exact time, duration, size,
                              short UUID, error preview). */}
                            <div className="min-w-0 flex-1">
                              <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                                {/* Two groups that wrap whole, so every row
                                  breaks in the same place whatever its length. */}
                                <div className="flex min-w-0 items-center gap-2">
                                  <p className="truncate text-sm font-medium">
                                    <TimeAgo date={backup.started_at} />
                                  </p>
                                  <span
                                    className="hidden text-xs text-muted-foreground @md:inline"
                                    aria-hidden
                                  >
                                    ·
                                  </span>
                                  <span className="font-mono text-xs text-muted-foreground tabular-nums hidden @md:inline">
                                    {fmtDateTime(backup.started_at)}
                                  </span>
                                </div>
                                <div className="flex basis-full items-center gap-2 @2xl:basis-auto">
                                  {backup.backup_type ? (
                                    <Badge
                                      variant="outline"
                                      className="text-xs"
                                    >
                                      {backup.backup_type}
                                    </Badge>
                                  ) : null}
                                  {isCompleted ? (
                                    <Badge
                                      variant="outline"
                                      className="gap-1 border-emerald-500/50 bg-emerald-500/10 text-emerald-700 dark:text-emerald-400 text-xs"
                                    >
                                      <CheckCircle2 className="h-3 w-3" />
                                      Completed
                                    </Badge>
                                  ) : isRunning ? (
                                    <Badge
                                      variant="secondary"
                                      className="gap-1 text-xs"
                                    >
                                      <Radio className="h-3 w-3 animate-pulse" />
                                      {state === 'pending'
                                        ? 'Pending'
                                        : 'Running'}
                                    </Badge>
                                  ) : isFailed ? (
                                    <Badge
                                      variant="destructive"
                                      className="gap-1 text-xs"
                                    >
                                      <XCircle className="h-3 w-3" />
                                      Failed
                                    </Badge>
                                  ) : (
                                    <Badge
                                      variant="outline"
                                      className="text-xs"
                                    >
                                      {state}
                                    </Badge>
                                  )}
                                </div>
                              </div>
                              <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-0.5 text-xs text-muted-foreground tabular-nums">
                                <span className="truncate">
                                  {backup.s3_source_name}
                                </span>
                                {backup.size_bytes && backup.size_bytes > 0 ? (
                                  <span className="inline-flex items-center gap-1">
                                    <HardDrive className="h-3 w-3" />
                                    {fmtBytes(backup.size_bytes)}
                                  </span>
                                ) : null}
                                {durationLabel ? (
                                  <span className="inline-flex items-center gap-1">
                                    <Clock className="h-3 w-3" />
                                    {durationLabel}
                                  </span>
                                ) : null}
                                {backup.backup_id ? (
                                  <span className="hidden font-mono @lg:inline">
                                    #{backup.backup_id.slice(0, 8)}
                                  </span>
                                ) : null}
                              </div>
                              {/* Error preview — only when the backup actually
                                failed. Hard-caps the rendered string at ~160
                                chars and clips with CSS `truncate` so a long
                                stack trace can't blow out the card width even
                                if a parent flex container forgets `min-w-0`.
                                Full message is on the BackupDetail page (and
                                surfaced via `title` on hover). */}
                              {isFailed && backup.error_message ? (
                                <p
                                  className="mt-1 truncate text-xs text-destructive"
                                  title={backup.error_message}
                                >
                                  {backup.error_message.length > 160
                                    ? `${backup.error_message.slice(0, 160)}…`
                                    : backup.error_message}
                                </p>
                              ) : null}
                            </div>

                            <Button
                              variant="ghost"
                              size="sm"
                              className="hidden gap-2 @md:flex"
                              tabIndex={-1}
                              asChild={false}
                            >
                              View
                              <ArrowLeft className="h-4 w-4 rotate-180" />
                            </Button>
                          </Link>
                        </li>
                      )
                    })}
                  </ul>
                )}
                {backupsTotalPages > 1 && (
                  <ResponsivePagination
                    className="mt-4"
                    page={backupsPage}
                    pageSize={BACKUPS_PAGE_SIZE}
                    total={serviceBackupsData?.total ?? 0}
                    totalPages={backupsTotalPages}
                    onPageChange={setBackupsPage}
                    ariaLabel="Backups pagination"
                  />
                )}
              </CardContent>
            </Card>

            {isPostgres && pgUpgrades && pgUpgrades.length > 0 ? (
              <Card>
                <CardHeader>
                  <CardTitle className="flex items-center gap-2">
                    <ArrowUpCircle className="h-5 w-5" />
                    Major version upgrades
                  </CardTitle>
                  <CardDescription>
                    History of PostgreSQL major-version upgrades for this
                    service. Click a row to see phase progress and logs.
                  </CardDescription>
                </CardHeader>
                <CardContent>
                  <div className="space-y-2">
                    {pgUpgrades.map((u) => {
                      const totalPhases = PG_UPGRADE_PHASES.length - 1 // exclude "completed"
                      const pct =
                        u.status === 'completed'
                          ? 100
                          : Math.round(
                              (phaseIndex(u.phase) / totalPhases) * 100
                            )
                      const statusVariant =
                        u.status === 'completed'
                          ? 'default'
                          : u.status === 'failed'
                            ? 'destructive'
                            : u.status === 'cancelled' ||
                                u.status === 'rolled_back'
                              ? 'secondary'
                              : 'outline'
                      const isActive = !isTerminal(u.status)
                      return (
                        <Link
                          key={u.id}
                          to={`/storage/${id}/upgrades/${u.id}`}
                          className="block rounded-lg border p-3 hover:bg-muted/50 transition-colors"
                        >
                          <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
                            <div className="flex flex-wrap items-center gap-2 min-w-0">
                              <span className="font-medium text-sm">
                                #{u.id}
                              </span>
                              <span className="text-sm text-muted-foreground truncate">
                                {u.from_version} → {u.to_version}
                              </span>
                              {isActive ? (
                                <Loader2 className="h-3 w-3 animate-spin text-muted-foreground" />
                              ) : null}
                            </div>
                            <div className="flex items-center gap-2">
                              <Badge
                                variant={statusVariant}
                                className="text-xs"
                              >
                                {u.status}
                              </Badge>
                              <span className="text-xs text-muted-foreground whitespace-nowrap">
                                <TimeAgo date={u.created_at} />
                              </span>
                            </div>
                          </div>
                          {isActive ? (
                            <div className="mt-2">
                              <div className="flex justify-between text-xs text-muted-foreground mb-1">
                                <span className="truncate">
                                  Phase: {u.phase}
                                </span>
                                <span className="whitespace-nowrap ml-2">
                                  {pct}%
                                </span>
                              </div>
                              <div className="h-1.5 bg-muted rounded overflow-hidden">
                                <div
                                  className="h-full bg-primary transition-all"
                                  style={{ width: `${pct}%` }}
                                />
                              </div>
                            </div>
                          ) : u.error_message ? (
                            <p className="mt-2 text-xs text-destructive line-clamp-2">
                              {u.error_message}
                            </p>
                          ) : null}
                        </Link>
                      )
                    })}
                  </div>
                </CardContent>
              </Card>
            ) : null}
          </>
        }
        aside={
          <>
            {/* Service Configuration Section */}
            <Card>
              <CardHeader>
                <CardTitle>Configuration</CardTitle>
                <CardDescription>Current service parameters</CardDescription>
              </CardHeader>
              <CardContent>
                {service.current_parameters &&
                Object.keys(service.current_parameters).length > 0 ? (
                  <dl className="divide-y divide-border">
                    {Object.entries(service.current_parameters).map(
                      ([key, value]) => {
                        const isSensitive =
                          service.sensitive_parameters?.includes(key) ?? false
                        const revealScope = parameterRevealScope
                        const revealedParameter = revealedParameters[key]
                        const revealedValue = credentialValueForScope(
                          revealedParameter,
                          revealScope
                        )
                        const isVisible =
                          visibleParameters.has(key) &&
                          revealedValue !== undefined
                        const isRevealing =
                          revealingParameters[key]?.scope === revealScope
                        // Coerce non-primitive values to a JSON string so a
                        // future structured sub-block (`resources`, etc.)
                        // doesn't crash the page with "Objects are not valid
                        // as a React child". Primitives render unchanged.
                        const safeValue =
                          value != null && typeof value === 'object'
                            ? JSON.stringify(value)
                            : value
                        const displayValue = isSensitive
                          ? isVisible
                            ? (revealedValue ?? maskValue(safeValue))
                            : maskValue(safeValue)
                          : safeValue
                        const hasValue = Boolean(safeValue)

                        return (
                          <div
                            key={key}
                            className="grid grid-cols-1 gap-1 py-3 sm:grid-cols-3 sm:gap-4"
                          >
                            <dt className="text-sm font-medium capitalize text-foreground">
                              {key
                                .replace(/_/g, ' ')
                                .replace(/\b\w/g, (char) => char.toUpperCase())}
                            </dt>
                            <dd className="flex min-w-0 items-center gap-2 sm:col-span-2">
                              <span className="min-w-0 flex-1 break-all font-mono text-sm text-muted-foreground tabular-nums">
                                {hasValue ? (
                                  displayValue
                                ) : (
                                  <span className="italic">Not set</span>
                                )}
                              </span>
                              {hasValue && isSensitive && (
                                <Button
                                  variant="ghost"
                                  size="icon"
                                  className="h-8 w-8 shrink-0"
                                  disabled={isRevealing}
                                  onClick={async () => {
                                    if (isVisible) {
                                      parameterRevealGuard.current.cancel(key)
                                      setVisibleParameters((prev) => {
                                        const next = new Set(prev)
                                        next.delete(key)
                                        return next
                                      })
                                      setRevealedParameters((prev) => {
                                        const next = { ...prev }
                                        delete next[key]
                                        return next
                                      })
                                      return
                                    }

                                    const requestToken = crypto.randomUUID()
                                    const revealRequest =
                                      parameterRevealGuard.current.begin(key)
                                    setRevealingParameters((prev) => ({
                                      ...prev,
                                      [key]: {
                                        token: requestToken,
                                        scope: revealScope,
                                      },
                                    }))
                                    try {
                                      const response =
                                        await revealServiceParameter({
                                          path: {
                                            id: service.service.id,
                                            param_name: key,
                                          },
                                          throwOnError: true,
                                        })
                                      if (
                                        !parameterRevealGuard.current.isCurrent(
                                          key,
                                          revealRequest
                                        )
                                      ) {
                                        return
                                      }
                                      setRevealedParameters((prev) => ({
                                        ...prev,
                                        [key]: {
                                          value: response.data.value,
                                          scope: revealScope,
                                        },
                                      }))
                                      setVisibleParameters((prev) => {
                                        const next = new Set(prev)
                                        next.add(key)
                                        return next
                                      })
                                    } catch {
                                      toast.error(
                                        `Failed to reveal ${key.replace(/_/g, ' ')}`
                                      )
                                    } finally {
                                      if (
                                        parameterRevealGuard.current.finish(
                                          key,
                                          revealRequest
                                        )
                                      ) {
                                        setRevealingParameters((prev) => {
                                          if (
                                            prev[key]?.token !== requestToken
                                          ) {
                                            return prev
                                          }
                                          const next = { ...prev }
                                          delete next[key]
                                          return next
                                        })
                                      }
                                    }
                                  }}
                                  title={
                                    isVisible ? 'Hide value' : 'Reveal value'
                                  }
                                >
                                  {isRevealing ? (
                                    <Loader2 className="h-4 w-4 animate-spin" />
                                  ) : isVisible ? (
                                    <EyeOff className="h-4 w-4" />
                                  ) : (
                                    <Eye className="h-4 w-4" />
                                  )}
                                </Button>
                              )}
                              {hasValue && (!isSensitive || isVisible) && (
                                <CopyAction
                                  value={
                                    isSensitive
                                      ? (revealedValue ?? '')
                                      : formatParameterValue(value)
                                  }
                                  minimal
                                  className="h-8 w-8 shrink-0"
                                />
                              )}
                            </dd>
                          </div>
                        )
                      }
                    )}
                  </dl>
                ) : (
                  <div className="text-sm text-muted-foreground">
                    No parameters configured
                  </div>
                )}
              </CardContent>
            </Card>

            {/* Environment Variables Section */}
            <Card>
              <CardHeader>
                <CardTitle>Environment variables</CardTitle>
                <CardDescription>
                  Preview of environment variables available to the services
                  linked to it
                </CardDescription>
              </CardHeader>
              <CardContent>
                {envVarsLoading ? (
                  <div className="flex items-center justify-center py-8">
                    <Loader2 className="h-4 w-4 animate-spin mr-2" />
                    <span className="text-sm text-muted-foreground">
                      Loading environment variables...
                    </span>
                  </div>
                ) : envVarsError ? (
                  <div className="text-center py-8">
                    <AlertCircle className="h-8 w-8 mx-auto text-muted-foreground mb-2" />
                    <p className="text-sm text-muted-foreground">
                      Failed to load environment variables
                    </p>
                  </div>
                ) : envVars ? (
                  <>
                    <EnvVariablesDisplay
                      key={id}
                      variables={envVars}
                      showCopy={true}
                      showMaskToggle={true}
                      defaultMasked={true}
                      maxHeight="20rem"
                      reveal={async () =>
                        (
                          await revealServiceEnvironmentVariables({
                            path: { id: parseInt(id!) },
                            throwOnError: true,
                          })
                        ).data
                      }
                    />
                    <p className="text-xs text-muted-foreground text-center mt-3">
                      These variables are automatically available to every
                      linked service
                    </p>
                  </>
                ) : null}
              </CardContent>
            </Card>
          </>
        }
      />

      <Dialog open={isStopDialogOpen} onOpenChange={setIsStopDialogOpen}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Stop service</DialogTitle>
            <DialogDescription>
              Are you sure you want to stop{' '}
              <span className="font-medium text-foreground">
                {service.service.name}
              </span>
              ? Every linked service will lose access to it until it is started
              again.
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button
              variant="outline"
              onClick={() => setIsStopDialogOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="destructive"
              onClick={handleStop}
              busy={stopService.isPending}
              busyLabel="Stopping…"
            >
              Stop service
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <ConfirmDeleteDialog
        open={isDeleteDialogOpen}
        onOpenChange={setIsDeleteDialogOpen}
        resourceType="service"
        resourceName={service.service.name}
        requireTypedName
        consequences={deletionPlan.consequences}
        isPending={deleteService.isPending}
        onConfirm={handleDelete}
      />

      <ConfirmDeleteDialog
        open={memberToRemove !== null}
        onOpenChange={(open) => {
          if (!open) setMemberToRemove(null)
        }}
        resourceType="cluster member"
        resourceName={memberToRemove?.container_name ?? ''}
        verb="Remove"
        consequences={
          <>
            Drops it from the failover monitor of {service.service.name}, then
            deletes its container, its data volume, and its DNS record. If the
            monitor does not confirm the drop, its data is kept: remove the
            member again to finish if it is still listed. On an offline node,
            the container and its data stay until the node is back and the
            monitor confirms the drop.
          </>
        }
        isPending={removeMember.isPending}
        onConfirm={() => {
          if (memberToRemove)
            removeMember.mutate({
              serviceId: parseInt(id!),
              memberId: memberToRemove.id,
            })
        }}
      />

      <Dialog
        open={!!memberToPromote}
        onOpenChange={(open) => {
          if (!open) setMemberToPromote(null)
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Promote to primary</DialogTitle>
            <DialogDescription>
              Make{' '}
              <span className="font-mono text-foreground">
                {memberToPromote?.container_name}
              </span>{' '}
              the primary without losing a committed write. The current primary
              becomes read-only and its sessions end, so writes fail for a few
              seconds until this member takes over; applications should
              reconnect and retry. Refused while the primary does not replicate
              synchronously or this member has not caught up.
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button
              variant="outline"
              onClick={() => setMemberToPromote(null)}
              disabled={promoteMember.isPending}
            >
              Cancel
            </Button>
            <Button
              onClick={() =>
                memberToPromote &&
                promoteMember.mutate({
                  path: {
                    id: parseInt(id!),
                    member_id: memberToPromote.id,
                  },
                })
              }
              busy={promoteMember.isPending}
              busyLabel="Promoting…"
            >
              Promote
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <UpgradeServiceDialog
        open={isUpgradeDialogOpen}
        onOpenChange={setIsUpgradeDialogOpen}
        serviceId={parseInt(id!)}
        serviceName={service.service.name}
        currentImage={service.current_parameters?.docker_image || undefined}
        serviceType={service.service.service_type}
        onSuccess={() => refetch()}
      />

      <MigrateS3Dialog
        open={isMigrateS3DialogOpen}
        onOpenChange={setIsMigrateS3DialogOpen}
        serviceId={parseInt(id!)}
        serviceName={service.service.name}
        onSuccess={() => refetch()}
      />

      <MajorUpgradeDialog
        open={isMajorUpgradeDialogOpen}
        onOpenChange={setIsMajorUpgradeDialogOpen}
        serviceId={parseInt(id!)}
        serviceName={service.service.name}
        currentImage={service.current_parameters?.docker_image || ''}
      />

      <EditServiceDialog
        open={isEditDialogOpen}
        onOpenChange={setIsEditDialogOpen}
        service={service.service}
        currentParameters={service.current_parameters}
        onSuccess={() => {
          clearParameterReveals()
          refetch()
          queryClient.invalidateQueries({
            queryKey: getServiceOptions({
              path: { id: parseInt(id!) },
            }).queryKey,
          })
        }}
      />

      <TriggerBackupDialog
        open={isBackupDialogOpen}
        onOpenChange={setIsBackupDialogOpen}
        serviceId={parseInt(id!)}
        serviceName={service.service.name}
        onSuccess={() => {
          // Reload the service so any status transition (e.g. "backing_up")
          // shows immediately, this service's Backups card (the enqueue
          // already inserted a `pending` row, which then polls to a terminal
          // state), plus the S3 source list and every per-source index.
          refetch()
          queryClient.invalidateQueries({
            queryKey: externalServiceBackupsQueryKey(parseInt(id!)),
          })
          queryClient.invalidateQueries({
            queryKey: getServiceOptions({
              path: { id: parseInt(id!) },
            }).queryKey,
          })
          queryClient.invalidateQueries({
            predicate: (query) => {
              const key = query.queryKey[0] as { _id?: string } | undefined
              return (
                key?._id === 'listSourceBackups' || key?._id === 'listS3Sources'
              )
            },
          })
        }}
      />
    </>
  )
}

/** What linking gives a project, worded for this service's engine. */
function LinkedResourceNote({ serviceType }: { serviceType: string }) {
  const copy = linkedResourceCopy(serviceType)
  return (
    <p className="mt-1 text-[11px] leading-relaxed text-muted-foreground">
      {copy.lead}{' '}
      {copy.example ? (
        <>
          <code className="rounded bg-muted px-1 py-0.5 font-mono">
            {copy.example}
          </code>{' '}
        </>
      ) : null}
      {copy.trail}
    </p>
  )
}

function MemberProgressLine({ member }: { member: MemberProgressInput }) {
  const progress = memberProgress(member)
  if (!progress) return null
  return (
    <p
      className={
        progress.tone === 'error'
          ? 'text-xs text-destructive break-words'
          : 'text-xs text-muted-foreground'
      }
    >
      {progress.text}
    </p>
  )
}
