// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  cancelDomainOrderMutation,
  createOrRecreateOrderMutation,
  finalizeOrderMutation,
  getDomainByIdOptions,
  getDomainOrderOptions,
  getEnvironmentsOptions,
  getHttpChallengeDebugOptions,
  getProjectsInfiniteOptions,
  getPublicIpOptions,
  getVisibleCustomDomainByHostnameOptions,
  listCustomDomainsForProjectOptions,
  listDnsProvidersOptions as listProvidersOptions,
  listRenewalAttemptsOptions,
  reassignProjectCustomDomainMutation,
  renewDomainMutation,
  setupDnsChallengeMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { AddressRecordProvision } from '@/components/domains/AddressRecordProvision'
import { DomainCertificateSettingsPanel } from '@/components/domains/DomainCertificateSettingsPanel'
import type {
  CertificateEarlyDistrust,
  DnsProviderResponse,
} from '@/api/client'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import { ReadFailure } from '@/components/ui/read-failure'
import { isVerifiedNotFound } from '@/lib/read-failure'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { CopyButton } from '@/components/ui/copy-button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogTitle,
  DialogTrigger,
} from '@/components/ui/dialog'
import { Label } from '@/components/ui/label'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import {
  isDomainDetailQuery,
  refreshDomainDetail,
} from '@/pages/domain-detail-queries'
import { PageHeader } from '@/components/layout/PageContainer'
import { usePageTitle } from '@/hooks/usePageTitle'
import {
  formatExpiryRemaining,
  formatLocalDate,
  formatLocalDateTime,
  formatUTCDate,
  UTC_DAY,
} from '@/lib/date'
import {
  STATUS_ACTIVE_RENEWAL_FAILED,
  type FailedRetryAction,
  domainRefetchInterval,
  failedRetryAction,
  isIssuanceInFlight,
  isServingCert,
  isTerminalOrderStatus,
  orderRefetchInterval,
} from '@/lib/domain-status'
import {
  selectCustomDomainLookup,
  selectDomainOrder,
} from '@/lib/empty-state-selectors'
import {
  useIsFetching,
  useInfiniteQuery,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { formatDistanceToNowStrict } from 'date-fns'
import {
  renewalAttemptOutcomeLabel,
  renewalAttemptOutcomeVariant,
  renewalAttemptStageLabel,
  renewalAttemptTone,
} from '@/lib/renewal-attempts'
import {
  AlertTriangle,
  ArrowLeft,
  ArrowRightLeft,
  Calendar,
  CheckCircle,
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  Clock,
  ExternalLink,
  Globe,
  History,
  Info,
  Loader2,
  MoreHorizontal,
  RefreshCw,
  Shield,
  Settings2,
  Wand2,
  XCircle,
} from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { Link, useNavigate, useParams } from 'react-router'
import { toast } from 'sonner'
import {
  duplicateLabel,
  isDuplicateDomain,
} from '@/components/domains/domain-duplicates'

type ChallengeData = {
  challenge_type: 'dns-01' | 'http-01'
  dns_txt_records: { name: string; value: string }[]
  key_authorization: string
  token: string
  validation_url: string
  temps_dns_cleanup?: { records: { name: string; value: string }[] }
}

export function DomainDetail() {
  const { id } = useParams<{ id: string }>()
  const { setBreadcrumbs } = useBreadcrumbs()
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const [selectedDnsProvider, setSelectedDnsProvider] = useState<string>('')
  const [isReassignOpen, setIsReassignOpen] = useState(false)
  const [isClearCleanupOpen, setIsClearCleanupOpen] = useState(false)
  const [targetProjectId, setTargetProjectId] = useState('')
  const [targetEnvironmentId, setTargetEnvironmentId] = useState('')

  const domainQueryKey = getDomainByIdOptions({
    path: { domain: Number(id) },
  }).queryKey
  const orderQueryKey = getDomainOrderOptions({
    path: { domain_id: Number(id) },
  }).queryKey

  const domainQuery = useQuery({
    ...getDomainByIdOptions({ path: { domain: Number(id) } }),
    enabled: !!id,
    retry: false,
    // The backend moves a domain between statuses on its own (a failed
    // validation flips it to `failed` while the page still shows
    // `challenge_requested`). Poll while issuance is in flight; the interval
    // is `false` for settled statuses, so polling stops by itself.
    refetchInterval: (query) => {
      const currentOrder = queryClient.getQueryData(
        getDomainOrderOptions({ path: { domain_id: Number(id) } }).queryKey
      )?.order
      const renewing =
        currentOrder &&
        currentOrder.status !== 'valid' &&
        !isTerminalOrderStatus(currentOrder.status)
      return domainRefetchInterval(
        renewing ? 'processing' : query.state.data?.status,
        query.state.dataUpdateCount
      )
    },
  })
  const domain = domainQuery.data

  const assignmentOptions = getVisibleCustomDomainByHostnameOptions({
    path: { hostname: domain?.domain || '' },
  })
  // `null` once loaded means the hostname is not attached to any project.
  const assignmentQuery = useQuery({
    ...assignmentOptions,
    select: selectCustomDomainLookup,
    enabled: !!domain?.domain,
    retry: false,
  })

  const projectsQuery = useInfiniteQuery({
    ...getProjectsInfiniteOptions({ query: { per_page: 100 } }),
    initialPageParam: 1,
    getNextPageParam: (lastPage) => {
      const loaded = lastPage.page * lastPage.per_page
      return loaded < lastPage.total ? lastPage.page + 1 : undefined
    },
    enabled: isReassignOpen && !!assignmentQuery.data,
  })

  const selectedTargetProjectId = Number(targetProjectId)
  const environmentsQuery = useQuery({
    ...getEnvironmentsOptions({
      path: { project_id: selectedTargetProjectId || 0 },
    }),
    enabled: isReassignOpen && selectedTargetProjectId > 0,
  })

  const targetProjects = (projectsQuery.data?.pages ?? [])
    .flatMap((page) => page.projects)
    .filter((project) => project.id !== assignmentQuery.data?.project_id)
  const targetProject = targetProjects.find(
    (project) => project.id === selectedTargetProjectId
  )
  const targetEnvironment = environmentsQuery.data?.find(
    (environment) => environment.id === Number(targetEnvironmentId)
  )

  const reassignDomain = useMutation({
    ...reassignProjectCustomDomainMutation(),
    meta: { errorTitle: 'Failed to move domain' },
    onSuccess: async () => {
      const sourceProjectId = assignmentQuery.data?.project_id
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: domainQueryKey }),
        queryClient.invalidateQueries({ queryKey: assignmentOptions.queryKey }),
        ...(sourceProjectId
          ? [
              queryClient.invalidateQueries({
                queryKey: listCustomDomainsForProjectOptions({
                  path: { project_id: sourceProjectId },
                }).queryKey,
              }),
            ]
          : []),
        ...(targetProject
          ? [
              queryClient.invalidateQueries({
                queryKey: listCustomDomainsForProjectOptions({
                  path: { project_id: targetProject.id },
                }).queryKey,
              }),
            ]
          : []),
      ])
      toast.success(`${domain?.domain ?? 'Domain'} moved successfully`)
      setIsReassignOpen(false)
      if (targetProject) {
        navigate(`/projects/${targetProject.slug}/domains`)
      }
    },
  })

  const resetReassignment = () => {
    setTargetProjectId('')
    setTargetEnvironmentId('')
  }

  const handleReassignmentOpenChange = (open: boolean) => {
    if (reassignDomain.isPending) return
    setIsReassignOpen(open)
    if (!open) resetReassignment()
  }

  const handleReassignDomain = () => {
    const assignment = assignmentQuery.data
    const environmentId = Number(targetEnvironmentId)
    if (!assignment || !targetProject || !environmentId) return

    reassignDomain.mutate({
      path: {
        source_project_id: assignment.project_id,
        domain_id: assignment.id,
      },
      body: {
        target_project_id: targetProject.id,
        target_environment_id: environmentId,
      },
    })
  }

  const orderRequired = !!domain
  const orderQuery = useQuery({
    ...getDomainOrderOptions({ path: { domain_id: Number(id) } }),
    // Renewals keep serving the existing certificate, so an active domain may
    // still have an order that needs validation.
    enabled: orderRequired,
    // `null` once loaded means the domain has no ACME order (not an error).
    select: selectDomainOrder,
    retry: false,
    // The order carries the per-authorization error. It follows the domain's
    // polling and keeps going until the order itself has settled, so a domain
    // seen as `failed` between two order reads never sits beside a stale
    // `pending` order.
    refetchInterval: (query) =>
      orderRefetchInterval(
        query.state.data?.order &&
          query.state.data.order.status !== 'valid' &&
          !isTerminalOrderStatus(query.state.data.order.status) &&
          isServingCert(domain?.status)
          ? 'processing'
          : domain?.status,
        // `state.data` is the raw response, ahead of `select`.
        query.state.data?.order?.status,
        query.state.dataUpdateCount,
        // The domain stops polling when it settles, so its last read is the
        // moment it was seen settled; the order's own last read, relative to
        // that, is how long the catch-up has been running.
        query.state.dataUpdatedAt -
          (queryClient.getQueryState(domainQueryKey)?.dataUpdatedAt ?? 0)
      ),
  })

  const order = orderQuery.data ?? undefined
  const storedReceipt = (order?.authorizations as ChallengeData | undefined)
    ?.temps_dns_cleanup
  // A duplicate's order is never finalized or replaced, so whatever its
  // status, its receipt goes with the row: list the records before that. One
  // that lists nothing asks for nothing.
  const showsReceipt =
    domain && isDuplicateDomain(domain)
      ? storedReceipt?.records?.length !== 0
      : order?.status === 'valid'
  const cleanupReceipt = showsReceipt ? storedReceipt : undefined
  const pendingOrder =
    order && order.status !== 'valid' && !isTerminalOrderStatus(order.status)
  const pendingMethod = pendingOrder
    ? (order.authorizations as ChallengeData | undefined)?.challenge_type
    : undefined

  // A pending order may use a different method than the currently serving
  // certificate. Always render instructions for the order being validated.
  const KNOWN_METHODS = ['dns-01', 'http-01'] as const
  type KnownMethod = (typeof KNOWN_METHODS)[number]
  const isKnownMethod = (m?: string | null): m is KnownMethod =>
    !!m && (KNOWN_METHODS as readonly string[]).includes(m)
  const effectiveMethod: KnownMethod | undefined = isKnownMethod(pendingMethod)
    ? pendingMethod
    : isKnownMethod(domain?.verification_method)
      ? domain?.verification_method
      : undefined

  const { data: httpDebugInfo } = useQuery({
    ...getHttpChallengeDebugOptions({
      path: { domain: domain?.domain || '' },
    }),
    enabled:
      !!domain?.domain &&
      !isDuplicateDomain(domain) &&
      effectiveMethod === 'http-01' &&
      (pendingOrder ||
        domain?.status === 'challenge_requested' ||
        domain?.status === 'pending' ||
        domain?.status === 'pending_http'),
    retry: false,
  })

  const { data: publicIpData } = useQuery({
    ...getPublicIpOptions(),
    enabled:
      !!domain &&
      effectiveMethod === 'http-01' &&
      (pendingOrder ||
        domain?.status === 'challenge_requested' ||
        domain?.status === 'pending' ||
        domain?.status === 'pending_http'),
  })

  const dnsProvidersQuery = useQuery({
    ...listProvidersOptions(),
    enabled:
      !!domain &&
      effectiveMethod === 'dns-01' &&
      (pendingOrder ||
        domain?.status === 'challenge_requested' ||
        domain?.status === 'pending_dns' ||
        domain?.status === 'pending'),
  })

  // A serving certificate can have a pending renewal. Require a successful
  // order read before offering mutations that could replace that order.
  const orderReadFailed = orderRequired && orderQuery.isError
  const orderKnown = !orderRequired || orderQuery.isSuccess
  // A certificate domain is always Temps's to manage: a tunnel elsewhere, or
  // a console opened through Cloudflare, does not take it over.
  const canManageCertificates =
    domainQuery.isSuccess && orderKnown && !orderReadFailed

  const fetchingCount = useIsFetching({
    predicate: (q) => isDomainDetailQuery(q.queryKey),
  })
  const isRefreshing = fetchingCount > 0

  const refreshAll = (opts?: { clearOrder?: boolean }) =>
    refreshDomainDetail(queryClient, {
      clearOrder: opts?.clearOrder ? orderQueryKey : undefined,
    })

  useEffect(() => {
    if (domain) {
      setBreadcrumbs([
        { label: 'Domains', href: '/domains' },
        { label: domain.domain },
      ])
    }
  }, [setBreadcrumbs, domain])

  usePageTitle(domain ? `${domain.domain} - Domain details` : 'Domain details')

  // Tell the operator when a certificate they were waiting on lands, even if
  // they never saw the intermediate statuses.
  const previousStatus = useRef<string | undefined>(undefined)
  const currentStatus = domain?.status
  useEffect(() => {
    if (
      currentStatus === 'active' &&
      isIssuanceInFlight(previousStatus.current)
    ) {
      toast.success('TLS certificate is now active!')
    }
    previousStatus.current = currentStatus
  }, [currentStatus])

  // A failed mutation usually leaves the backend in a new state (a failed
  // validation sets `failed` and `last_error`), so re-read instead of keeping
  // the status the page was showing before the attempt.
  //
  // Registered through `onSettled`, never `onError`: a mutation's own `onError`
  // replaces the app-wide error toast, and a refusal the server did not store
  // on the domain (a limit, an operation already running) would go unannounced.
  const refreshWhenFailed = async (_data: unknown, error: unknown) => {
    if (error) await refreshAll()
  }

  const createOrder = useMutation({
    ...createOrRecreateOrderMutation(),
    meta: { errorTitle: 'Failed to create ACME order' },
    onSuccess: async () => {
      toast.success('ACME order created successfully')
      await refreshAll()
    },
    onSettled: refreshWhenFailed,
  })

  const finalizeOrder = useMutation({
    ...finalizeOrderMutation(),
    meta: {
      errorTitle: cleanupReceipt
        ? 'Failed to clean up DNS records'
        : 'Failed to verify DNS challenge',
    },
    // A failed verification changes server state (the domain moves to `failed`
    // with the error, and the CA may invalidate the order). Refetch right away
    // so the page does not keep showing `challenge_requested` until a reload.
    // A failed validation is returned as an error, so `onSuccess` never runs.
    onSettled: refreshWhenFailed,
    onSuccess: async () => {
      toast.success(
        cleanupReceipt
          ? 'DNS cleanup completed.'
          : 'DNS challenge verified! TLS certificate provisioning in progress.'
      )
      // The domain query keeps polling while issuance is in flight and the
      // effect above announces the active certificate.
      await refreshAll()
    },
  })

  const cancelOrder = useMutation({
    ...cancelDomainOrderMutation(),
    meta: { errorTitle: 'Failed to cancel ACME order' },
    onSuccess: async () => {
      toast.success(
        cleanupReceipt
          ? 'DNS cleanup receipt cleared.'
          : 'ACME order cancelled. You can now start over.'
      )
      setIsClearCleanupOpen(false)
      await refreshAll({ clearOrder: true })
    },
  })

  const renewDomain = useMutation({
    ...renewDomainMutation(),
    meta: { errorTitle: 'Failed to renew certificate' },
    onSuccess: async (data) => {
      const response = data as any
      if (response?.txt_records && response.txt_records.length > 0) {
        toast.success(
          'Renewal order created. Update DNS TXT records and click "Verify & complete" to finalize.',
          { duration: 6000 }
        )
      } else if (response?.Complete) {
        toast.success('Certificate renewed successfully')
      } else {
        toast.success('Certificate renewal initiated')
      }
      await refreshAll()
    },
    onSettled: refreshWhenFailed,
  })

  const setupDns = useMutation({
    ...setupDnsChallengeMutation(),
    meta: { errorTitle: 'Failed to setup DNS records' },
    onSuccess: async (data) => {
      if (data.success) {
        toast.success(data.message)
      } else {
        toast.warning(data.message)
      }
      data.results.forEach((result) => {
        if (!result.success) {
          toast.error(`${result.name}: ${result.message}`)
        }
      })
      await refreshAll()
    },
    onSettled: refreshWhenFailed,
  })

  const handleCreateOrder = () => {
    if (!domain) return
    createOrder.mutate({ path: { domain_id: domain.id } })
  }

  const handleCompleteDns = () => {
    if (!domain) return
    finalizeOrder.mutate({ path: { domain_id: domain.id } })
  }

  const handleSetupDnsRecords = async () => {
    if (!domain || !selectedDnsProvider) return
    await setupDns.mutateAsync({
      path: { domain_id: domain.id },
      body: { dns_provider_id: parseInt(selectedDnsProvider, 10) },
    })
  }

  const handleCancelOrder = () => {
    if (!domain) return
    toast.promise(cancelOrder.mutateAsync({ path: { domain_id: domain.id } }), {
      loading: 'Cancelling ACME order...',
      success: 'ACME order cancelled successfully',
    })
  }

  const handleRenewDomain = async () => {
    if (!domain) return
    const loadingToast = toast.loading(
      domain.verification_method === 'dns-01'
        ? 'Creating renewal order...'
        : 'Renewing certificate...'
    )
    try {
      await renewDomain.mutateAsync({ path: { domain: domain.domain } })
    } catch {
      // handled by meta.errorTitle
    } finally {
      toast.dismiss(loadingToast)
    }
  }

  const isExpiringSoon = (expirationTime?: string | null) => {
    if (!expirationTime) return false
    const expirationDate = new Date(expirationTime)
    const now = new Date()
    const daysUntilExpiration = Math.ceil(
      (expirationDate.getTime() - now.getTime()) / (1000 * 60 * 60 * 24)
    )
    return daysUntilExpiration <= 15
  }

  const getStatusBadgeVariant = (status: string) => {
    switch (status) {
      case 'active':
      case 'valid':
        return 'default' as const
      case STATUS_ACTIVE_RENEWAL_FAILED:
        return 'warning' as const
      case 'pending':
      case 'processing':
        return 'secondary' as const
      case 'failed':
      case 'invalid':
        return 'destructive' as const
      default:
        return 'outline' as const
    }
  }

  if (domainQuery.isPending && !domain) {
    return (
      <div className="flex-1 overflow-auto">
        <div
          role="status"
          className="space-y-4 p-6"
          aria-label="Loading domain"
          aria-busy="true"
        >
          <Skeleton className="h-8 w-64" />
          <Skeleton className="h-48 w-full" />
        </div>
      </div>
    )
  }

  if (!domain) {
    return (
      <div className="flex-1 overflow-auto">
        <div className="w-full px-4 py-6 sm:px-6 lg:px-8">
          {isVerifiedNotFound(domainQuery.error) ? (
            <Alert variant="warning">
              <AlertTriangle className="size-4" />
              <AlertTitle>Domain not found</AlertTitle>
              <AlertDescription>
                The requested domain could not be found.
              </AlertDescription>
            </Alert>
          ) : (
            <ReadFailure
              resource="Domain"
              error={domainQuery.error}
              onRetry={() => domainQuery.refetch()}
              retrying={domainQuery.isFetching}
            />
          )}
          <Button className="mt-4" onClick={() => navigate('/domains')}>
            <ArrowLeft className="mr-2 size-4" />
            Back to domains
          </Button>
        </div>
      </div>
    )
  }

  // Terminal ACME order states (per RFC 8555): cancelled, invalid, revoked, deactivated.
  // When the order is in any of these, no further action is possible on it — the user
  // must create a new order. Treat the order as "absent" for UI gating purposes so we
  // don't strand the user with hidden actions.
  const isOrderTerminal = !!order && isTerminalOrderStatus(order.status)
  const activeOrder = pendingOrder ? order : undefined

  const challengeData = activeOrder?.authorizations as ChallengeData | undefined

  const dnsTxtRecords = challengeData?.dns_txt_records || []
  const hasDnsValues = dnsTxtRecords.length > 0
  const hasHttpChallenge =
    !!activeOrder && effectiveMethod === 'http-01' && !!challengeData

  // A duplicate of a name another row serves is never issued for, renewed,
  // verified or cancelled: it awaits nothing, so no challenge, Verify or
  // Cancel is offered (the server refuses them too); it can only be deleted.
  const isDuplicate = isDuplicateDomain(domain)
  const isPendingState =
    !isDuplicate &&
    (domain.status === 'challenge_requested' ||
      domain.status === 'pending_dns' ||
      domain.status === 'pending_http' ||
      domain.status === 'pending' ||
      (isServingCert(domain.status) && !!activeOrder))

  // The user can (re)create an order when the domain is awaiting issuance and either
  // no order exists or the existing order is in a terminal state.
  const canCreateOrder =
    isPendingState && !activeOrder && orderKnown && !orderReadFailed

  // Renew is meaningful for any ACME-issued certificate. DNS-01 renewals
  // require the user to re-add TXT records, so we expose it as "Start renewal"
  // instead of "Renew". Legacy/unknown values (e.g. "acme") are treated as
  // auto-renewable since the backend resolves the challenge type.
  const canRenew =
    canManageCertificates &&
    !isDuplicate &&
    !!domain.verification_method &&
    !cleanupReceipt
  const renewLabel =
    domain.verification_method === 'dns-01'
      ? 'Start renewal'
      : 'Renew certificate'

  const CurrentVariant = (
    <div className="grid grid-cols-1 lg:grid-cols-3 gap-6">
      <div className="lg:col-span-2 space-y-6">
        <Card>
          <div className="p-6 space-y-4">
            {isDuplicate && (
              <Alert>
                <AlertTriangle className="size-4" />
                <AlertTitle>{duplicateLabel(domain)}</AlertTitle>
                <AlertDescription>
                  This domain is not served, renewed or issued for: another
                  domain of the same name serves its certificate. It is kept so
                  nothing is lost; delete it from Domains once you no longer
                  need it.
                </AlertDescription>
              </Alert>
            )}

            {domain.status === STATUS_ACTIVE_RENEWAL_FAILED && (
              <Alert variant="warning">
                <AlertTriangle className="size-4" />
                <AlertTitle>Certificate renewal failed</AlertTitle>
                <AlertDescription>
                  The current certificate is still valid and being served, but
                  the last automatic renewal attempt failed. Renew it before it
                  expires to avoid downtime.
                  {domain.last_error ? ` Last error: ${domain.last_error}` : ''}
                </AlertDescription>
              </Alert>
            )}

            {isServingCert(domain.status) && (
              <ActiveCertificateInner
                domain={domain}
                onRenew={canRenew ? handleRenewDomain : undefined}
                renewLabel={renewLabel}
                renewing={renewDomain.isPending}
                withHeader
              />
            )}

            {cleanupReceipt && (
              <Alert variant="warning">
                <AlertTriangle className="size-4" />
                <AlertTitle>DNS cleanup pending</AlertTitle>
                <AlertDescription className="space-y-3">
                  <p>
                    {isDuplicate
                      ? 'The certificate order of this duplicate left temporary ACME TXT records. Remove the records below in your DNS provider before you delete this duplicate.'
                      : 'Your certificate was issued. Temporary ACME TXT records still need cleanup. Retry automatic cleanup, or remove the records below in your DNS provider and clear the receipt.'}
                  </p>
                  {Array.isArray(cleanupReceipt.records) && (
                    <ul className="space-y-1 text-xs">
                      {cleanupReceipt.records.map((record, index) => (
                        <li key={index} className="break-all font-mono">
                          {record.name}: {record.value}
                        </li>
                      ))}
                    </ul>
                  )}
                  {!isDuplicate && (
                    <div className="flex flex-wrap gap-2">
                      <Button
                        variant="outline"
                        size="sm"
                        aria-disabled={
                          !canManageCertificates ||
                          finalizeOrder.isPending ||
                          cancelOrder.isPending
                        }
                        onClick={() => {
                          if (
                            canManageCertificates &&
                            !finalizeOrder.isPending &&
                            !cancelOrder.isPending
                          )
                            handleCompleteDns()
                        }}
                      >
                        {finalizeOrder.isPending
                          ? 'Cleaning up…'
                          : 'Retry DNS cleanup'}
                      </Button>
                      <Button
                        variant="outline"
                        size="sm"
                        aria-disabled={
                          !canManageCertificates ||
                          finalizeOrder.isPending ||
                          cancelOrder.isPending
                        }
                        onClick={() => {
                          if (
                            canManageCertificates &&
                            !finalizeOrder.isPending &&
                            !cancelOrder.isPending
                          )
                            setIsClearCleanupOpen(true)
                        }}
                      >
                        Clear cleanup receipt
                      </Button>
                    </div>
                  )}
                </AlertDescription>
              </Alert>
            )}

            {isPendingState && effectiveMethod === 'dns-01' && (
              <>
                <div className="flex items-center justify-between">
                  <h2 className="text-lg font-semibold">
                    DNS challenge required
                  </h2>
                  <Badge variant={getStatusBadgeVariant(domain.status)}>
                    {domain.status}
                  </Badge>
                </div>
                {!orderKnown || orderReadFailed ? (
                  <p className="text-sm text-muted-foreground">
                    Certificate order status is unavailable. Wait for a
                    successful read before changing it.
                  </p>
                ) : !activeOrder ? (
                  <div className="space-y-3 rounded-lg border border-gray-950/10 dark:border-white/10 p-4">
                    <p className="text-sm text-muted-foreground">
                      {isOrderTerminal
                        ? `Previous order ended with status "${order?.status}". Create a new ACME order to continue.`
                        : 'Create an ACME order to get your DNS challenge token.'}
                    </p>
                    <Button
                      onClick={handleCreateOrder}
                      disabled={!canManageCertificates || createOrder.isPending}
                    >
                      {createOrder.isPending ? (
                        <>
                          <Loader2 className="mr-2 size-4 animate-spin" />
                          Creating…
                        </>
                      ) : (
                        <>
                          <Shield className="mr-2 size-4" />
                          {isOrderTerminal
                            ? 'Create new order'
                            : 'Create order'}
                        </>
                      )}
                    </Button>
                  </div>
                ) : hasDnsValues ? (
                  <div className="overflow-hidden rounded-lg border border-gray-950/10 dark:border-white/10">
                    <InlineStepStrip
                      steps={[
                        {
                          label: `Add record${dnsTxtRecords.length > 1 ? 's' : ''}`,
                          state: 'current',
                        },
                        { label: 'Wait for propagation', state: 'upcoming' },
                        { label: 'Verify & finalize', state: 'upcoming' },
                      ]}
                    />
                    <div className="space-y-4 border-t border-gray-950/5 dark:border-white/5 p-4">
                      <div>
                        <p className="text-sm font-medium">
                          Add TXT record{dnsTxtRecords.length > 1 ? 's' : ''} to
                          your DNS provider
                        </p>
                        <p className="text-xs text-muted-foreground">
                          Propagation typically takes 5–15 min (up to 24 h).
                          {dnsTxtRecords[0] && (
                            <>
                              {' '}
                              <a
                                href={`https://www.whatsmydns.net/#TXT/${dnsTxtRecords[0].name}`}
                                target="_blank"
                                rel="noopener noreferrer"
                                className="inline-flex items-center gap-1 underline text-foreground"
                              >
                                Check propagation
                                <ExternalLink className="size-3" />
                              </a>
                            </>
                          )}
                        </p>
                      </div>
                      <DnsRecordsList
                        keyPrefix="current-main"
                        records={dnsTxtRecords}
                      />
                      <DnsAutoProvision
                        providers={dnsProvidersQuery.data ?? []}
                        loading={dnsProvidersQuery.isLoading}
                        failed={dnsProvidersQuery.isError}
                        retrying={dnsProvidersQuery.isFetching}
                        onRetry={() => dnsProvidersQuery.refetch()}
                        selectedProvider={selectedDnsProvider}
                        onProviderChange={setSelectedDnsProvider}
                        onSetup={handleSetupDnsRecords}
                        pending={setupDns.isPending}
                        canManage={canManageCertificates}
                      />
                      <div className="flex flex-wrap gap-2 pt-1">
                        <Button
                          onClick={handleCompleteDns}
                          disabled={
                            finalizeOrder.isPending || !canManageCertificates
                          }
                        >
                          {finalizeOrder.isPending ? (
                            <>
                              <Loader2 className="mr-2 size-4 animate-spin" />
                              Verifying…
                            </>
                          ) : (
                            <>
                              <CheckCircle className="mr-2 size-4" />
                              Verify &amp; finalize
                            </>
                          )}
                        </Button>
                        <Button
                          variant="outline"
                          onClick={handleCancelOrder}
                          disabled={!canManageCertificates}
                        >
                          <XCircle className="mr-2 size-4" />
                          Cancel order
                        </Button>
                      </div>
                    </div>
                  </div>
                ) : (
                  <Alert>
                    <Clock className="size-4" />
                    <AlertTitle>Waiting for challenge data</AlertTitle>
                    <AlertDescription>
                      The DNS challenge is being prepared. This usually takes a
                      few moments.
                    </AlertDescription>
                  </Alert>
                )}
              </>
            )}

            {isPendingState && effectiveMethod === 'http-01' && (
              <>
                {hasHttpChallenge && challengeData ? (
                  <HttpChallengePanel
                    domain={domain}
                    challengeData={challengeData}
                    publicIpData={publicIpData}
                    httpDebugInfo={httpDebugInfo}
                    onVerify={handleCompleteDns}
                    onCancel={handleCancelOrder}
                    verifying={finalizeOrder.isPending}
                    canManage={canManageCertificates}
                    onAddressRecordCreated={() => void refreshAll()}
                    withHeader
                  />
                ) : !orderKnown || orderReadFailed ? (
                  <p className="text-sm text-muted-foreground">
                    Certificate order status is unavailable. Retry before
                    changing it.
                  </p>
                ) : !activeOrder ? (
                  <>
                    <div className="flex items-center justify-between">
                      <h2 className="text-lg font-semibold">
                        HTTP-01 challenge required
                      </h2>
                      <Badge variant={getStatusBadgeVariant(domain.status)}>
                        {domain.status}
                      </Badge>
                    </div>
                    <div className="space-y-3 rounded-lg border border-gray-950/10 dark:border-white/10 p-4">
                      <p className="text-sm text-muted-foreground">
                        {isOrderTerminal
                          ? `Previous order ended with status "${order?.status}". Create a new ACME order to continue.`
                          : 'Create an ACME order to get your HTTP-01 challenge token.'}
                      </p>
                      <Button
                        onClick={handleCreateOrder}
                        disabled={
                          !canManageCertificates || createOrder.isPending
                        }
                      >
                        {createOrder.isPending ? (
                          <>
                            <Loader2 className="mr-2 size-4 animate-spin" />
                            Creating…
                          </>
                        ) : (
                          <>
                            <Shield className="mr-2 size-4" />
                            {isOrderTerminal
                              ? 'Create new order'
                              : 'Create order'}
                          </>
                        )}
                      </Button>
                    </div>
                  </>
                ) : (
                  <Alert>
                    <Clock className="size-4" />
                    <AlertTitle>Waiting for challenge data</AlertTitle>
                    <AlertDescription>
                      The HTTP challenge is being prepared. This usually takes a
                      few moments.
                    </AlertDescription>
                  </Alert>
                )}
              </>
            )}

            {/* Fallback: pending domain whose verification method we can't classify
                (legacy "acme", "tls-alpn-01", or null — with no order to disambiguate).
                Previously this rendered an empty card (blank page). Surface the order
                status and the create/verify path so the user is never stranded. */}
            {isPendingState && !effectiveMethod && (
              <>
                <div className="flex items-center justify-between">
                  <h2 className="text-lg font-semibold">
                    Certificate challenge required
                  </h2>
                  <Badge variant={getStatusBadgeVariant(domain.status)}>
                    {domain.status}
                  </Badge>
                </div>
                <div className="space-y-3 rounded-lg border border-gray-950/10 dark:border-white/10 p-4">
                  <p className="text-sm text-muted-foreground">
                    {!orderKnown || orderReadFailed
                      ? 'Certificate order status is unavailable. Retry before changing it.'
                      : !activeOrder
                        ? isOrderTerminal
                          ? `Previous order ended with status "${order?.status}". Create a new ACME order to continue.`
                          : 'Create an ACME order to begin certificate provisioning for this domain.'
                        : 'An ACME order exists for this domain. Once any required DNS or HTTP records are in place, verify to finalize the certificate.'}
                  </p>
                  <div className="flex flex-wrap gap-2">
                    {canCreateOrder ? (
                      <Button
                        onClick={handleCreateOrder}
                        disabled={
                          !canManageCertificates || createOrder.isPending
                        }
                      >
                        {createOrder.isPending ? (
                          <>
                            <Loader2 className="mr-2 size-4 animate-spin" />
                            Creating…
                          </>
                        ) : (
                          <>
                            <Shield className="mr-2 size-4" />
                            {isOrderTerminal
                              ? 'Create new order'
                              : 'Create order'}
                          </>
                        )}
                      </Button>
                    ) : (
                      <>
                        <Button
                          onClick={handleCompleteDns}
                          disabled={
                            finalizeOrder.isPending || !canManageCertificates
                          }
                        >
                          {finalizeOrder.isPending ? (
                            <>
                              <Loader2 className="mr-2 size-4 animate-spin" />
                              Verifying…
                            </>
                          ) : (
                            <>
                              <CheckCircle className="mr-2 size-4" />
                              Verify &amp; finalize
                            </>
                          )}
                        </Button>
                        <Button
                          variant="outline"
                          onClick={handleCancelOrder}
                          disabled={!canManageCertificates}
                        >
                          <XCircle className="mr-2 size-4" />
                          Cancel order
                        </Button>
                      </>
                    )}
                  </div>
                  {hasDnsValues && (
                    <div className="space-y-2 pt-1">
                      <p className="text-xs text-muted-foreground">
                        Challenge record{dnsTxtRecords.length > 1 ? 's' : ''}{' '}
                        for this order:
                      </p>
                      <DnsRecordsList
                        keyPrefix="current-fallback"
                        records={dnsTxtRecords}
                      />
                    </div>
                  )}
                </div>
              </>
            )}

            {domain.status === 'failed' && (
              <FailedPanel
                domain={domain}
                dnsTxtRecords={dnsTxtRecords}
                retryAction={
                  // Until the order is known, claiming the CA rejected the
                  // challenge would be a guess; fall back to the neutral copy.
                  orderKnown && !orderReadFailed
                    ? failedRetryAction(order)
                    : 'verify'
                }
                onRetry={handleCompleteDns}
                onNewOrder={handleCreateOrder}
                onCancel={handleCancelOrder}
                retrying={finalizeOrder.isPending || createOrder.isPending}
                canManage={canManageCertificates && !isDuplicate}
                keyPrefix="current-failed"
                withHeader
              />
            )}
          </div>
        </Card>
      </div>

      <div className="space-y-6">
        {order?.error && (
          <Card className="border-destructive/30">
            <div className="p-5 space-y-1.5">
              <div className="flex items-center gap-2">
                <AlertTriangle className="size-4 text-destructive" />
                <h3 className="text-sm font-semibold text-destructive">
                  Order error
                </h3>
              </div>
              <p className="text-sm font-medium text-destructive">
                {order.error_type}
              </p>
              <p className="text-xs text-muted-foreground">{order.error}</p>
            </div>
          </Card>
        )}

        <Card>
          <div className="p-5 space-y-4">
            <h2 className="text-sm font-semibold">Key facts</h2>
            <dl className="grid grid-cols-1 gap-x-4 gap-y-3 sm:grid-cols-2">
              <KeyFact
                label="Issued using"
                value={domain.verification_method}
              />
              <KeyFact
                label="Wildcard"
                value={domain.is_wildcard ? 'Yes' : 'No'}
              />
              {domain.certificate && (
                <KeyFact
                  label="Certificate"
                  value={
                    <span className="text-emerald-700 dark:text-emerald-400 font-medium">
                      Present
                    </span>
                  }
                />
              )}
              {domain.expiration_time && (
                <KeyFact
                  label="Expires"
                  value={
                    <span
                      className={
                        isExpiringSoon(domain.expiration_time)
                          ? 'text-amber-700 dark:text-amber-400 font-medium'
                          : ''
                      }
                    >
                      {formatLocalDateTime(domain.expiration_time)}
                    </span>
                  }
                />
              )}
              {domain.last_renewed && (
                <KeyFact
                  label="Last issued"
                  value={formatLocalDateTime(domain.last_renewed)}
                />
              )}
            </dl>
          </div>
        </Card>

        {order && (
          <Card>
            <div className="p-5 space-y-4">
              <div className="flex items-center justify-between">
                <h2 className="text-sm font-semibold">ACME order</h2>
                <Badge variant={getStatusBadgeVariant(order.status)}>
                  {order.status}
                </Badge>
              </div>
              <dl className="space-y-2">
                <CompactDl label="Order ID" value={`#${order.id}`} mono />
                <CompactDl label="Email" value={order.email} />
                {order.expires_at && (
                  <CompactDl
                    label="Expires"
                    value={formatLocalDateTime(order.expires_at)}
                  />
                )}
                <CompactDl
                  label="Created"
                  value={formatLocalDateTime(order.created_at)}
                />
                <CompactDl
                  label="Updated"
                  value={formatLocalDateTime(order.updated_at)}
                />
              </dl>
            </div>
          </Card>
        )}
      </div>
      {/* History is read by name, which is the live domain's: a duplicate
          would show another certificate's attempts as its own. */}
      {!isDuplicate && (
        <div className="lg:col-span-3">
          <RenewalAttemptsTimeline domainName={domain.domain} />
        </div>
      )}
    </div>
  )

  return (
    <div className="flex-1 overflow-auto">
      <div className="w-full space-y-6 p-4 sm:p-6">
        {domainQuery.isError && (
          <ReadFailure
            resource="Domain"
            error={domainQuery.error}
            cached
            onRetry={() => domainQuery.refetch()}
            retrying={domainQuery.isFetching}
          />
        )}
        {orderReadFailed && (
          <ReadFailure
            resource="Certificate order"
            error={orderQuery.error}
            cached={!!order}
            onRetry={() => orderQuery.refetch()}
            retrying={orderQuery.isFetching}
          />
        )}
        {orderReadFailed && (
          <p className="text-sm text-muted-foreground">
            The existing certificate or order may still be available. A failed
            read does not require a new order.
          </p>
        )}
        {/* Header (shared across variants) */}
        <div className="flex items-start gap-3 sm:gap-4">
          <Button
            variant="ghost"
            size="icon"
            className="shrink-0"
            aria-label="Back to domains"
            onClick={() => navigate('/domains')}
          >
            <ArrowLeft className="size-4" />
          </Button>
          <PageHeader
            className="min-w-0 flex-1"
            title={<span className="break-all">{domain.domain}</span>}
            verdict={
              <>
                <Badge variant={getStatusBadgeVariant(domain.status)}>
                  {domain.status}
                </Badge>
                {domain.is_wildcard && (
                  <Badge variant="outline">Wildcard</Badge>
                )}
                {isDuplicate && (
                  <Badge variant="outline">{duplicateLabel(domain)}</Badge>
                )}
              </>
            }
            description="TLS certificate & order management"
            actions={
              <>
                <Dialog>
                  <DialogTrigger asChild>
                    <Button variant="outline" size="sm">
                      <Settings2 className="size-4 sm:mr-2" />
                      <span className="max-sm:sr-only">
                        Certificate settings
                      </span>
                    </Button>
                  </DialogTrigger>
                  <DialogContent className="max-h-[90dvh] w-[calc(100%-2rem)] max-w-3xl overflow-y-auto rounded-lg p-0 gap-0">
                    <DialogTitle className="sr-only">
                      Certificate settings
                    </DialogTitle>
                    <DialogDescription className="sr-only">
                      Configure validation, automatic renewal, and expiry alerts
                      for {domain.domain}.
                    </DialogDescription>
                    <DomainCertificateSettingsPanel
                      key={domain.id}
                      domainId={domain.id}
                      wildcard={domain.is_wildcard}
                    />
                  </DialogContent>
                </Dialog>
                <DropdownMenu>
                  <DropdownMenuTrigger asChild>
                    <Button
                      variant="outline"
                      size="icon"
                      aria-label="More actions"
                    >
                      <MoreHorizontal className="size-4" />
                    </Button>
                  </DropdownMenuTrigger>
                  <DropdownMenuContent align="end" className="w-48">
                    <DropdownMenuItem
                      onSelect={() => refreshAll()}
                      disabled={isRefreshing}
                    >
                      {isRefreshing ? (
                        <Loader2 className="mr-2 size-4 animate-spin" />
                      ) : (
                        <RefreshCw className="mr-2 size-4" />
                      )}
                      Refresh
                    </DropdownMenuItem>
                    {canRenew && isServingCert(domain.status) && (
                      <DropdownMenuItem
                        onSelect={() => handleRenewDomain()}
                        disabled={renewDomain.isPending}
                      >
                        <RefreshCw className="mr-2 size-4" />
                        {renewLabel}
                      </DropdownMenuItem>
                    )}
                    {canCreateOrder && (
                      <DropdownMenuItem
                        onSelect={handleCreateOrder}
                        disabled={
                          !canManageCertificates || createOrder.isPending
                        }
                      >
                        <Shield className="mr-2 size-4" />
                        {isOrderTerminal ? 'Create new order' : 'Create order'}
                      </DropdownMenuItem>
                    )}
                    {activeOrder && isPendingState && (
                      <>
                        {canRenew && isServingCert(domain.status) && (
                          <DropdownMenuSeparator />
                        )}
                        <DropdownMenuItem
                          onSelect={handleCancelOrder}
                          disabled={
                            !canManageCertificates || cancelOrder.isPending
                          }
                          className="text-destructive focus:text-destructive"
                        >
                          <XCircle className="mr-2 size-4" />
                          Cancel order
                        </DropdownMenuItem>
                      </>
                    )}
                    {assignmentQuery.data && (
                      <>
                        {(canRenew ||
                          canCreateOrder ||
                          (activeOrder && isPendingState)) && (
                          <DropdownMenuSeparator />
                        )}
                        <DropdownMenuItem
                          onSelect={() => setIsReassignOpen(true)}
                        >
                          <ArrowRightLeft className="mr-2 size-4" />
                          Move assignment
                        </DropdownMenuItem>
                      </>
                    )}
                  </DropdownMenuContent>
                </DropdownMenu>
              </>
            }
          />
        </div>

        <AlertDialog
          open={isClearCleanupOpen}
          onOpenChange={setIsClearCleanupOpen}
        >
          <AlertDialogContent>
            <AlertDialogHeader>
              <AlertDialogTitle>Clear DNS cleanup receipt?</AlertDialogTitle>
              <AlertDialogDescription>
                Confirm you have removed the listed ACME TXT records for{' '}
                {domain.domain} from your DNS provider. This cancels the
                retained order and removes its cleanup receipt. It does not
                delete DNS records or replace your certificate.
              </AlertDialogDescription>
            </AlertDialogHeader>
            <AlertDialogFooter>
              <AlertDialogCancel>Keep receipt</AlertDialogCancel>
              <Button
                variant="destructive"
                aria-disabled={
                  !cleanupReceipt ||
                  !canManageCertificates ||
                  cancelOrder.isPending ||
                  finalizeOrder.isPending
                }
                onClick={() => {
                  if (
                    cleanupReceipt &&
                    canManageCertificates &&
                    !cancelOrder.isPending &&
                    !finalizeOrder.isPending
                  ) {
                    cancelOrder.mutate({ path: { domain_id: domain.id } })
                  }
                }}
              >
                {cancelOrder.isPending
                  ? 'Clearing…'
                  : 'Records removed, clear receipt'}
              </Button>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>

        <AlertDialog
          open={isReassignOpen}
          onOpenChange={handleReassignmentOpenChange}
        >
          <AlertDialogContent className="w-[calc(100%-2rem)] max-w-xl">
            <AlertDialogHeader>
              <AlertDialogTitle>Move {domain.domain}</AlertDialogTitle>
              <AlertDialogDescription>
                Choose the service first, then the environment that should
                receive this hostname.
              </AlertDialogDescription>
            </AlertDialogHeader>

            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-2">
                <Label htmlFor="target-project">Target service</Label>
                <Select
                  value={targetProjectId}
                  onValueChange={(value) => {
                    setTargetProjectId(value)
                    setTargetEnvironmentId('')
                  }}
                  disabled={projectsQuery.isPending || reassignDomain.isPending}
                >
                  <SelectTrigger id="target-project" className="w-full">
                    <SelectValue
                      placeholder={
                        projectsQuery.isPending
                          ? 'Loading services…'
                          : 'Select a service'
                      }
                    />
                  </SelectTrigger>
                  <SelectContent>
                    {targetProjects.map((project) => (
                      <SelectItem key={project.id} value={String(project.id)}>
                        {project.name}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                {projectsQuery.hasNextPage && (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    className="w-full"
                    onClick={() => projectsQuery.fetchNextPage()}
                    disabled={
                      projectsQuery.isFetchingNextPage ||
                      reassignDomain.isPending
                    }
                  >
                    {projectsQuery.isFetchingNextPage
                      ? 'Loading more services…'
                      : 'Load more services'}
                  </Button>
                )}
                {!projectsQuery.isPending &&
                  !projectsQuery.isError &&
                  targetProjects.length === 0 && (
                    <p className="text-sm text-muted-foreground">
                      No other accessible services are available.
                    </p>
                  )}
                {projectsQuery.isError && (
                  <p className="text-sm text-destructive">
                    Services could not be loaded. Close and try again.
                  </p>
                )}
              </div>

              <div className="space-y-2">
                <Label htmlFor="target-environment">Target environment</Label>
                <Select
                  value={targetEnvironmentId}
                  onValueChange={setTargetEnvironmentId}
                  disabled={
                    !targetProjectId ||
                    environmentsQuery.isPending ||
                    reassignDomain.isPending
                  }
                >
                  <SelectTrigger id="target-environment" className="w-full">
                    <SelectValue
                      placeholder={
                        !targetProjectId
                          ? 'Select a service first'
                          : environmentsQuery.isPending
                            ? 'Loading environments…'
                            : 'Select an environment'
                      }
                    />
                  </SelectTrigger>
                  <SelectContent>
                    {(environmentsQuery.data ?? []).map((environment) => (
                      <SelectItem
                        key={environment.id}
                        value={String(environment.id)}
                      >
                        {environment.name}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                {environmentsQuery.isError && (
                  <p className="text-sm text-destructive">
                    Environments could not be loaded. Select the service again
                    to retry.
                  </p>
                )}
              </div>
            </div>

            <Alert>
              <Info className="size-4" />
              <AlertTitle>
                Certificate and domain history are preserved
              </AlertTitle>
              <AlertDescription>
                Temps changes the route atomically without deleting the domain
                or its TLS certificate. Existing connections and a cold target
                environment may still cause a brief interruption, so confirm the
                destination is ready to serve this hostname.
              </AlertDescription>
            </Alert>

            {targetProject && targetEnvironment && (
              <p className="text-sm text-muted-foreground">
                Confirm moving <strong>{domain.domain}</strong> to{' '}
                <strong>{targetProject.name}</strong> /{' '}
                <strong>{targetEnvironment.name}</strong>.
              </p>
            )}

            <AlertDialogFooter>
              <AlertDialogCancel disabled={reassignDomain.isPending}>
                Cancel
              </AlertDialogCancel>
              <Button
                onClick={handleReassignDomain}
                disabled={
                  !targetProject ||
                  !targetEnvironment ||
                  reassignDomain.isPending
                }
              >
                {reassignDomain.isPending ? (
                  <>
                    <Loader2 className="mr-2 size-4 animate-spin" />
                    Moving…
                  </>
                ) : (
                  'Confirm move'
                )}
              </Button>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>

        {/* Alerts (shared across variants) */}
        {isServingCert(domain.status) && domain.early_distrust && (
          <EarlyDistrustAlert
            distrust={domain.early_distrust}
            canRenew={canRenew}
            renewLabel={renewLabel}
            onRenew={handleRenewDomain}
            renewing={renewDomain.isPending}
          />
        )}
        {isServingCert(domain.status) &&
          !domain.early_distrust &&
          isExpiringSoon(domain.expiration_time) && (
            <ExpiringSoonAlert
              expirationTime={domain.expiration_time}
              canRenew={canRenew}
              renewLabel={renewLabel}
              onRenew={handleRenewDomain}
              renewing={renewDomain.isPending}
            />
          )}

        {domain.last_error && domain.status !== 'failed' && (
          <Alert variant="warning">
            <AlertTriangle className="size-4" />
            <AlertTitle>
              Error: {domain.last_error_type || 'Certificate error'}
            </AlertTitle>
            <AlertDescription>{domain.last_error}</AlertDescription>
          </Alert>
        )}

        {CurrentVariant}

        {effectiveMethod === 'http-01' &&
          isPendingState &&
          !hasHttpChallenge && (
            <Alert>
              <Globe className="size-4" />
              <AlertTitle>HTTP-01 challenge</AlertTitle>
              <AlertDescription>
                Your TLS certificate is being provisioned using HTTP-01
                validation. Ensure your domain&apos;s A record points to your
                server IP and port 80 is accessible.
              </AlertDescription>
            </Alert>
          )}
      </div>
    </div>
  )
}

function DnsRecordsList({
  keyPrefix,
  records,
}: {
  keyPrefix: string
  records: Array<{ name: string; value: string }>
}) {
  if (records.length === 0) return null

  return (
    <div className="divide-y divide-gray-950/5 dark:divide-white/5 overflow-hidden rounded-lg border border-gray-950/10 dark:border-white/10">
      {records.map((record, index) => (
        <div
          key={`${keyPrefix}-${index}`}
          className="grid grid-cols-[auto_1fr_auto] items-start gap-x-3 gap-y-1 px-3 py-2.5 sm:px-4"
        >
          <Badge variant="outline" className="mt-0.5">
            TXT
          </Badge>
          <div className="min-w-0 space-y-1">
            <p className="break-all font-mono text-xs text-foreground">
              <span className="text-muted-foreground">Name:</span> {record.name}
            </p>
            <p className="break-all font-mono text-xs text-foreground">
              <span className="text-muted-foreground">Value:</span>{' '}
              {record.value}
            </p>
          </div>
          <div className="flex flex-col gap-1">
            <CopyButton
              value={record.name}
              minimal
              className="h-7 rounded-md border border-gray-950/10 dark:border-white/10 px-2 py-1 text-xs"
            >
              <span className="max-sm:sr-only">Name</span>
            </CopyButton>
            <CopyButton
              value={record.value}
              minimal
              className="h-7 rounded-md border border-gray-950/10 dark:border-white/10 px-2 py-1 text-xs"
            >
              <span className="max-sm:sr-only">Value</span>
            </CopyButton>
          </div>
        </div>
      ))}
    </div>
  )
}

function DnsAutoProvision({
  providers,
  loading,
  failed,
  retrying,
  onRetry,
  selectedProvider,
  onProviderChange,
  onSetup,
  pending,
  canManage,
}: {
  providers: DnsProviderResponse[]
  loading: boolean
  failed: boolean
  retrying: boolean
  onRetry: () => void
  selectedProvider: string
  onProviderChange: (value: string) => void
  onSetup: () => void
  pending: boolean
  canManage: boolean
}) {
  return (
    <div className="flex flex-col gap-3 rounded-md bg-muted/40 p-4 sm:flex-row sm:items-center">
      <div className="flex flex-1 items-start gap-3">
        <div className="shrink-0 rounded-md bg-primary/10 p-2">
          <Wand2 className="size-4 text-primary" />
        </div>
        <div className="min-w-0">
          <p className="text-sm font-medium">Auto-provision records</p>
          <p className="text-xs text-muted-foreground">
            Create TXT records using a configured DNS provider.
          </p>
        </div>
      </div>
      {loading && providers.length === 0 ? (
        <Skeleton
          role="status"
          className="h-8 w-full sm:w-48"
          aria-label="Loading DNS providers"
        />
      ) : failed && providers.length === 0 ? (
        <div className="space-y-2">
          <p role="alert" className="text-sm text-destructive">
            Could not load DNS providers. Try again.
          </p>
          <Button
            size="sm"
            variant="outline"
            aria-disabled={retrying}
            onClick={() => {
              if (!retrying) onRetry()
            }}
          >
            {retrying ? 'Retrying…' : 'Retry DNS providers'}
          </Button>
        </div>
      ) : providers.length === 0 ? (
        <div className="space-y-2">
          <p className="text-sm text-muted-foreground">
            No DNS provider is configured. Add one to create these TXT records
            automatically.
          </p>
          <Button size="sm" variant="outline" asChild>
            <Link to="/dns-providers">Add DNS provider</Link>
          </Button>
        </div>
      ) : (
        <div className="flex flex-col gap-2 sm:shrink-0 sm:flex-row">
          {failed && (
            <Button
              size="sm"
              variant="outline"
              aria-disabled={retrying}
              onClick={() => {
                if (!retrying) onRetry()
              }}
            >
              {retrying ? 'Retrying…' : 'Retry DNS providers'}
            </Button>
          )}
          <Select value={selectedProvider} onValueChange={onProviderChange}>
            <SelectTrigger className="w-full sm:w-[200px]">
              <SelectValue placeholder="Select provider" />
            </SelectTrigger>
            <SelectContent>
              {providers.map((provider) => (
                <SelectItem key={provider.id} value={provider.id.toString()}>
                  {provider.name} ({provider.provider_type})
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          <Button
            size="sm"
            variant="outline"
            onClick={onSetup}
            disabled={!selectedProvider || pending || !canManage}
          >
            {pending ? (
              <>
                <Loader2 className="mr-2 size-4 animate-spin" />
                Creating…
              </>
            ) : (
              <>
                <Wand2 className="mr-2 size-4" />
                Auto-create
              </>
            )}
          </Button>
        </div>
      )}
    </div>
  )
}

const RENEWAL_ATTEMPTS_PAGE_SIZE = 10

function RenewalAttemptIcon({ outcome }: { outcome: string }) {
  switch (renewalAttemptTone(outcome)) {
    case 'success':
      return <CheckCircle className="size-4 text-green-600 mt-0.5 shrink-0" />
    case 'manual':
      return <Info className="size-4 text-muted-foreground mt-0.5 shrink-0" />
    default:
      return <XCircle className="size-4 text-destructive mt-0.5 shrink-0" />
  }
}

function RenewalAttemptsTimeline({ domainName }: { domainName: string }) {
  const [page, setPage] = useState(1)

  const { data, isLoading } = useQuery({
    ...listRenewalAttemptsOptions({
      path: { domain: domainName },
      query: { page, page_size: RENEWAL_ATTEMPTS_PAGE_SIZE },
    }),
    enabled: !!domainName,
  })

  const attempts = data?.attempts ?? []
  const total = data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / RENEWAL_ATTEMPTS_PAGE_SIZE))

  return (
    <Card>
      <div className="p-6 space-y-4">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2">
            <History className="size-4 text-muted-foreground" />
            <h2 className="text-sm font-semibold">Renewal history</h2>
          </div>
          {total > 0 && (
            <span className="text-xs text-muted-foreground">
              {total} attempt{total === 1 ? '' : 's'}
            </span>
          )}
        </div>

        {isLoading ? (
          <div className="flex items-center gap-2 text-sm text-muted-foreground py-6 justify-center">
            <Loader2 className="size-4 animate-spin" />
            Loading renewal history...
          </div>
        ) : attempts.length === 0 ? (
          <p className="text-sm text-muted-foreground py-6 text-center">
            No renewal attempts recorded yet.
          </p>
        ) : (
          <div className="divide-y divide-border rounded-lg border border-gray-950/10 dark:border-white/10">
            {attempts.map((attempt) => (
              <div
                key={attempt.id}
                className="flex items-start gap-3 px-4 py-3"
              >
                <RenewalAttemptIcon outcome={attempt.outcome} />
                <div className="flex-1 min-w-0 space-y-0.5">
                  <div className="flex items-center gap-2 flex-wrap">
                    <span className="text-sm font-medium">
                      {renewalAttemptStageLabel(attempt.stage)}
                    </span>
                    <Badge
                      variant={renewalAttemptOutcomeVariant(attempt.outcome)}
                      className="text-xs"
                    >
                      {renewalAttemptOutcomeLabel(attempt.outcome)}
                    </Badge>
                    <Badge variant="outline" className="text-xs">
                      {attempt.verification_method}
                    </Badge>
                    {attempt.error_type && (
                      <Badge
                        variant="outline"
                        className="text-xs text-muted-foreground"
                      >
                        {attempt.error_type}
                      </Badge>
                    )}
                  </div>
                  {attempt.error && (
                    <p
                      className={
                        renewalAttemptTone(attempt.outcome) === 'manual'
                          ? 'text-xs text-muted-foreground break-words'
                          : 'text-xs text-destructive break-words'
                      }
                    >
                      {attempt.error}
                    </p>
                  )}
                  <p
                    className="text-xs text-muted-foreground"
                    title={formatUTCDate(attempt.created_at)}
                  >
                    {formatLocalDateTime(attempt.created_at)}
                  </p>
                </div>
              </div>
            ))}
          </div>
        )}

        {total > RENEWAL_ATTEMPTS_PAGE_SIZE && (
          <div className="flex items-center justify-between pt-1">
            <Button
              variant="outline"
              size="sm"
              disabled={page <= 1}
              onClick={() => setPage((p) => Math.max(1, p - 1))}
            >
              <ChevronLeft className="size-4" />
              Previous
            </Button>
            <span className="text-xs text-muted-foreground">
              Page {page} of {totalPages}
            </span>
            <Button
              variant="outline"
              size="sm"
              disabled={page >= totalPages}
              onClick={() => setPage((p) => Math.min(totalPages, p + 1))}
            >
              Next
              <ChevronRight className="size-4" />
            </Button>
          </div>
        )}
      </div>
    </Card>
  )
}

// ============================================================================
// Sub-components
// ============================================================================

type Domain = {
  id: number
  domain: string
  status: string
  verification_method: string
  is_wildcard?: boolean
  last_renewed?: string | null
  expiration_time?: string | null
  certificate?: string | null
  last_error?: string | null
  last_error_type?: string | null
  created_at: string
  updated_at: string
}

/** Browsers refuse the certificate before it expires, because of its issuer. */
function EarlyDistrustAlert({
  distrust,
  canRenew,
  renewLabel,
  onRenew,
  renewing,
}: {
  distrust: CertificateEarlyDistrust
  canRenew: boolean
  renewLabel: string
  onRenew: () => void
  renewing: boolean
}) {
  const refused = formatExpiryRemaining(distrust.at)?.expired
  return (
    <Alert variant={refused ? 'destructive' : 'warning'}>
      <AlertTriangle className="size-4" />
      <AlertTitle>
        {refused
          ? 'Browsers refuse this certificate'
          : `Browsers will refuse this certificate from ${formatLocalDate(distrust.at, UTC_DAY)}`}
      </AlertTitle>
      <AlertDescription className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <span>
          {distrust.authority} issued it, and browsers stop trusting its key.
          Replace it with one from Let&apos;s Encrypt or another authority.
        </span>
        {canRenew && (
          <Button size="sm" onClick={onRenew} disabled={renewing}>
            <RefreshCw className="mr-2 size-4" />
            {renewLabel}
          </Button>
        )}
      </AlertDescription>
    </Alert>
  )
}

function ExpiringSoonAlert({
  expirationTime,
  canRenew,
  renewLabel,
  onRenew,
  renewing,
}: {
  expirationTime?: string | null
  canRenew: boolean
  renewLabel: string
  onRenew: () => void
  renewing: boolean
}) {
  const remaining = expirationTime
    ? formatExpiryRemaining(expirationTime)
    : null
  const variant =
    remaining?.expired || (remaining && remaining.totalHours < 48)
      ? 'destructive'
      : 'warning'
  return (
    <Alert variant={variant as 'destructive' | 'warning'}>
      <AlertTriangle className="size-4" />
      <AlertTitle>
        {remaining?.expired
          ? `Certificate expired ${remaining.short} ago`
          : `Certificate expiring soon${remaining ? ` — in ${remaining.short}` : ''}`}
      </AlertTitle>
      <AlertDescription className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <span>
          The TLS certificate {remaining?.expired ? 'expired' : 'will expire'}{' '}
          on {formatLocalDateTime(expirationTime || 0)}. Renew it before
          expiration to avoid service interruption.
        </span>
        {canRenew && (
          <Button size="sm" onClick={onRenew} disabled={renewing}>
            <RefreshCw className="mr-2 size-4" />
            {renewLabel}
          </Button>
        )}
      </AlertDescription>
    </Alert>
  )
}

function KeyFact({ label, value }: { label: string; value: React.ReactNode }) {
  return (
    <div className="min-w-0">
      <dt className="text-xs font-medium text-muted-foreground">{label}</dt>
      <dd className="mt-0.5 text-sm font-medium truncate tabular-nums">
        {value}
      </dd>
    </div>
  )
}

function CompactDl({
  label,
  value,
  mono,
}: {
  label: string
  value: React.ReactNode
  mono?: boolean
}) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <dt className="text-xs font-medium text-muted-foreground shrink-0">
        {label}
      </dt>
      <dd
        className={
          mono
            ? 'text-xs font-mono text-right truncate min-w-0'
            : 'text-sm text-right truncate min-w-0'
        }
      >
        {value}
      </dd>
    </div>
  )
}

type InlineStep = {
  label: string
  state: 'current' | 'upcoming' | 'complete'
}

function InlineStepStrip({ steps }: { steps: InlineStep[] }) {
  return (
    <ol className="flex items-stretch divide-x divide-gray-950/5 dark:divide-white/5 bg-muted/40">
      {steps.map((step, idx) => {
        const stateClasses =
          step.state === 'current'
            ? 'text-foreground'
            : step.state === 'complete'
              ? 'text-muted-foreground'
              : 'text-muted-foreground'
        const indicatorClasses =
          step.state === 'current'
            ? 'bg-foreground text-background'
            : step.state === 'complete'
              ? 'bg-foreground/70 text-background'
              : 'bg-muted-foreground/20 text-muted-foreground'
        return (
          <li
            key={idx}
            className={`flex flex-1 items-center gap-2 px-3 py-2 text-xs font-medium ${stateClasses}`}
          >
            <span
              className={`inline-flex size-5 items-center justify-center rounded-full text-[11px] tabular-nums ${indicatorClasses}`}
            >
              {idx + 1}
            </span>
            <span className="truncate">{step.label}</span>
          </li>
        )
      })}
    </ol>
  )
}

function ActiveCertificateInner({
  domain,
  onRenew,
  renewLabel = 'Renew certificate',
  canManage,
  renewing,
  withHeader,
}: {
  domain: Domain
  onRenew?: () => void
  renewLabel?: string
  canManage?: boolean
  renewing?: boolean
  withHeader?: boolean
}) {
  const [pemOpen, setPemOpen] = useState(false)
  return (
    <>
      {withHeader && (
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2">
            <CheckCircle className="size-5 text-green-600" />
            <h2 className="text-lg font-semibold">Active TLS certificate</h2>
          </div>
          {onRenew && (
            <Button
              onClick={onRenew}
              variant="outline"
              size="sm"
              disabled={canManage === false || renewing}
            >
              <RefreshCw className="mr-2 size-4" />
              {renewLabel}
            </Button>
          )}
        </div>
      )}
      <Alert className="border-green-200 dark:border-green-900 bg-green-50/50 dark:bg-green-950/10">
        <CheckCircle className="size-4 text-green-600" />
        <AlertDescription>
          Your TLS certificate is active and your domain is secured with HTTPS.
        </AlertDescription>
      </Alert>
      <div className="grid grid-cols-1 gap-4 rounded-lg bg-muted/50 p-4 md:grid-cols-2">
        {domain.last_renewed ? (
          <div className="space-y-1">
            <span className="text-xs font-medium text-muted-foreground">
              Last renewed
            </span>
            <p
              className="text-sm font-medium flex items-center gap-2"
              title={formatUTCDate(domain.last_renewed)}
            >
              <Clock className="size-4" />
              {formatDistanceToNowStrict(new Date(domain.last_renewed), {
                addSuffix: true,
              })}
            </p>
          </div>
        ) : null}
        {domain.expiration_time ? (
          <div className="space-y-1">
            <span className="text-xs font-medium text-muted-foreground">
              Expires
            </span>
            <p
              className="text-sm font-medium flex items-center gap-2"
              title={formatUTCDate(domain.expiration_time)}
            >
              <Calendar className="size-4" />
              in {formatDistanceToNowStrict(new Date(domain.expiration_time))}
            </p>
          </div>
        ) : null}
      </div>
      {domain.certificate && (
        <Collapsible open={pemOpen} onOpenChange={setPemOpen}>
          <div className="flex items-center justify-between">
            <CollapsibleTrigger asChild>
              <Button variant="ghost" size="sm" className="-ml-2 px-2">
                <ChevronDown
                  className={
                    pemOpen
                      ? 'mr-2 size-4 rotate-180 transition-transform'
                      : 'mr-2 size-4 transition-transform'
                  }
                />
                {pemOpen ? 'Hide certificate' : 'Show certificate (PEM)'}
              </Button>
            </CollapsibleTrigger>
            <CopyButton
              value={domain.certificate}
              minimal
              className="size-8 rounded-md"
            />
          </div>
          <CollapsibleContent>
            <pre
              tabIndex={0}
              className="mt-2 p-4 bg-muted rounded-lg text-xs font-mono overflow-x-auto max-h-64 overflow-y-auto"
            >
              {domain.certificate}
            </pre>
          </CollapsibleContent>
        </Collapsible>
      )}
    </>
  )
}

function HttpChallengePanel({
  domain,
  challengeData,
  publicIpData,
  httpDebugInfo,
  onVerify,
  onCancel,
  verifying,
  canManage,
  hideActions,
  withHeader,
  onAddressRecordCreated,
}: {
  domain: Domain
  challengeData: ChallengeData
  publicIpData: any
  httpDebugInfo: any
  onVerify: () => void
  onCancel: () => void
  verifying: boolean
  canManage: boolean
  hideActions?: boolean
  withHeader?: boolean
  onAddressRecordCreated?: () => void
}) {
  const ip =
    publicIpData && typeof publicIpData === 'object' && 'ip' in publicIpData
      ? (publicIpData.ip as string)
      : undefined
  const dnsName = domain.is_wildcard
    ? `*.${domain.domain.replace('*.', '')}`
    : domain.domain
  const challengeUrl = `http://${domain.domain}/.well-known/acme-challenge/${challengeData.token}`

  return (
    <div className="space-y-4">
      {withHeader && (
        <div className="flex items-center justify-between">
          <h2 className="text-lg font-semibold">HTTP-01 challenge</h2>
        </div>
      )}

      {ip && (
        <div className="rounded-lg border border-gray-950/10 dark:border-white/10 bg-muted/40">
          <div className="flex items-center justify-between border-b border-gray-950/5 dark:border-white/5 px-4 py-2.5">
            <div className="flex items-center gap-2">
              <Info className="size-4 text-blue-600" />
              <span className="text-sm font-medium">DNS A record required</span>
            </div>
            <a
              href={`https://www.whatsmydns.net/#A/${domain.domain.replace('*.', '')}`}
              target="_blank"
              rel="noopener noreferrer"
              className="inline-flex items-center gap-1 text-xs text-blue-600 hover:underline"
            >
              Check propagation
              <ExternalLink className="size-3" />
            </a>
          </div>
          <dl className="divide-y divide-gray-950/5 dark:divide-white/5 text-sm">
            <DnsKvRow label="Name" value={dnsName} />
            <DnsKvRow label="Type" value="A" copyable={false} />
            <DnsKvRow label="Value" value={ip} />
          </dl>
        </div>
      )}

      {!domain.is_wildcard && (
        <AddressRecordProvision
          domainId={domain.id}
          canManage={canManage}
          onCreated={onAddressRecordCreated}
        />
      )}

      <div className="space-y-3 rounded-lg border border-gray-950/10 dark:border-white/10 p-4">
        <div className="flex items-center justify-between">
          <span className="text-sm font-medium">Challenge URL</span>
          <a
            href="https://letsdebug.net"
            target="_blank"
            rel="noopener noreferrer"
            className="inline-flex items-center gap-1 text-xs text-blue-600 hover:underline"
          >
            Let&apos;s Debug
            <ExternalLink className="size-3" />
          </a>
        </div>
        <div className="flex items-center gap-2">
          <code className="flex-1 p-2.5 bg-muted rounded text-xs font-mono break-all">
            {challengeUrl}
          </code>
          <CopyButton
            value={challengeUrl}
            minimal
            className="size-8 rounded-md"
          />
        </div>
        <div>
          <span className="text-sm font-medium">Expected response</span>
        </div>
        <div className="flex items-center gap-2">
          <code className="flex-1 p-2.5 bg-muted rounded text-xs font-mono break-all">
            {challengeData.key_authorization}
          </code>
          <CopyButton
            value={challengeData.key_authorization}
            minimal
            className="size-8 rounded-md"
          />
        </div>
      </div>

      {httpDebugInfo?.dns_error && (
        <Alert variant="destructive">
          <AlertTriangle className="size-4" />
          <AlertTitle>DNS configuration issue</AlertTitle>
          <AlertDescription>
            <p>{httpDebugInfo.dns_error}</p>
            <p className="text-sm mt-2">
              Ensure your domain&apos;s A record points to your server IP
              address.
            </p>
          </AlertDescription>
        </Alert>
      )}

      {!httpDebugInfo?.dns_error &&
        httpDebugInfo &&
        httpDebugInfo.dns_a_records.length === 0 && (
          <Alert variant="warning">
            <AlertTriangle className="size-4" />
            <AlertTitle>No DNS records found</AlertTitle>
            <AlertDescription>
              Your domain doesn&apos;t have any A records pointing to a server.
            </AlertDescription>
          </Alert>
        )}

      {!httpDebugInfo?.dns_error &&
        httpDebugInfo &&
        httpDebugInfo.dns_a_records.length > 0 &&
        httpDebugInfo.challenge_exists && (
          <Alert className="border-green-200 dark:border-green-900 bg-green-50/50 dark:bg-green-950/10">
            <CheckCircle className="size-4 text-green-600" />
            <AlertTitle>Ready for validation</AlertTitle>
            <AlertDescription>
              Your domain is pointing to the server and the challenge is ready.
            </AlertDescription>
          </Alert>
        )}

      {!hideActions && (
        <div className="flex flex-wrap gap-2">
          <Button onClick={onVerify} disabled={verifying || !canManage}>
            {verifying ? (
              <>
                <Loader2 className="mr-2 size-4 animate-spin" />
                Verifying…
              </>
            ) : (
              <>
                <CheckCircle className="mr-2 size-4" />
                Verify & provision TLS
              </>
            )}
          </Button>
          <Button variant="outline" onClick={onCancel} disabled={!canManage}>
            <XCircle className="mr-2 size-4" />
            Cancel order
          </Button>
        </div>
      )}
    </div>
  )
}

function DnsKvRow({
  label,
  value,
  copyable = true,
}: {
  label: string
  value: string
  copyable?: boolean
}) {
  return (
    <div className="grid grid-cols-[auto_1fr_auto] items-center gap-3 px-4 py-2.5">
      <dt className="text-xs font-medium text-muted-foreground w-16">
        {label}
      </dt>
      <dd className="min-w-0">
        <code className="text-xs font-mono break-all">{value}</code>
      </dd>
      {copyable ? (
        <CopyButton value={value} minimal className="size-8 rounded-md" />
      ) : (
        <span />
      )}
    </div>
  )
}

function FailedPanel({
  domain,
  dnsTxtRecords,
  retryAction,
  onRetry,
  onNewOrder,
  onCancel,
  retrying,
  canManage,
  keyPrefix,
  withHeader,
}: {
  domain: Domain
  dnsTxtRecords: { name: string; value: string }[]
  /** `new-order` when the CA invalidated the challenge and it cannot be resubmitted. */
  retryAction: FailedRetryAction
  onRetry: () => void
  onNewOrder: () => void
  onCancel: () => void
  retrying: boolean
  canManage: boolean
  keyPrefix: string
  withHeader?: boolean
}) {
  return (
    <div className="space-y-4">
      {withHeader && (
        <div className="flex items-center justify-between">
          <h2 className="text-lg font-semibold">Verification failed</h2>
          <Badge variant="destructive">{domain.status}</Badge>
        </div>
      )}
      <Alert variant="destructive">
        <AlertTriangle className="size-4" />
        <AlertTitle>
          Error: {domain.last_error_type || 'Validation failed'}
        </AlertTitle>
        <AlertDescription>
          {domain.last_error ||
            'Certificate provisioning failed. Verify your DNS records and try again.'}
        </AlertDescription>
      </Alert>
      {retryAction === 'new-order' && (
        <p className="text-sm text-muted-foreground">
          The certificate authority rejected this challenge and it cannot be
          verified again. Start a new order to get fresh DNS records (or HTTP
          token) to publish before verifying.
        </p>
      )}
      <div className="flex flex-wrap gap-2">
        <Button
          onClick={retryAction === 'new-order' ? onNewOrder : onRetry}
          disabled={retrying || !canManage}
        >
          {retrying ? (
            <>
              <Loader2 className="mr-2 size-4 animate-spin" />
              Retrying…
            </>
          ) : retryAction === 'new-order' ? (
            <>
              <Shield className="mr-2 size-4" />
              Start new order
            </>
          ) : (
            <>
              <RefreshCw className="mr-2 size-4" />
              Retry verification
            </>
          )}
        </Button>
        <Button variant="outline" onClick={onCancel} disabled={!canManage}>
          <XCircle className="mr-2 size-4" />
          Cancel order
        </Button>
      </div>
      {dnsTxtRecords.length > 0 && (
        <div className="space-y-2">
          <p className="text-xs text-muted-foreground">
            Reference — verify{' '}
            {dnsTxtRecords.length > 1
              ? 'these records exist'
              : 'this record exists'}{' '}
            in DNS:
          </p>
          <div className="divide-y divide-gray-950/5 dark:divide-white/5 rounded-lg border border-gray-950/10 dark:border-white/10 overflow-hidden">
            {dnsTxtRecords.map((record, index) => (
              <div
                key={`${keyPrefix}-${index}`}
                className="grid grid-cols-[auto_1fr_auto] items-start gap-3 px-4 py-2.5"
              >
                <Badge variant="outline" className="mt-0.5">
                  TXT
                </Badge>
                <div className="min-w-0 space-y-1">
                  <p className="font-mono text-xs break-all">
                    <span className="text-muted-foreground">Name:</span>{' '}
                    {record.name}
                  </p>
                  <p className="font-mono text-xs break-all">
                    <span className="text-muted-foreground">Value:</span>{' '}
                    {record.value}
                  </p>
                </div>
                <CopyButton
                  value={record.value}
                  minimal
                  className="size-8 rounded-md"
                />
              </div>
            ))}
          </div>
        </div>
      )}
    </div>
  )
}
