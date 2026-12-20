// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  disconnectCloudMutation,
  enrollCloudMutation,
  ensureCloudBackupScheduleMutation,
  getCloudCapabilityOptions,
  getCloudStatusOptions,
  reconcileCloudBackupSourceMutation,
  repointContinuousArchiveSourceMutation,
  updateCloudFeaturesMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  CloudStatus,
  ManagedBackupArchiveConflict,
  ManagedBackupSchedule,
  ManagedBackupSetup,
} from '@/api/client/types.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { cloudOrganizationChange } from '@/lib/cloudOrganizationChangeProblem'
import { getErrorMessage } from '@/utils/errorHandling'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  AlertCircle,
  Bell,
  Check,
  CheckCircle2,
  CalendarClock,
  Cloud,
  DatabaseBackup,
  ExternalLink,
  Loader2,
  MonitorSmartphone,
  Radio,
  RefreshCw,
  ShieldCheck,
  Unplug,
} from 'lucide-react'
import { useEffect, useState } from 'react'
import type { ReactNode } from 'react'
import { useForm } from 'react-hook-form'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { z } from 'zod'

const enrollmentSchema = z.object({
  enrollmentCode: z
    .string()
    .trim()
    .min(1, 'Paste the enrollment code from Temps Cloud'),
})

type EnrollmentForm = z.infer<typeof enrollmentSchema>

export function CloudSettingsPage() {
  const { setBreadcrumbs } = useBreadcrumbs()
  const queryClient = useQueryClient()
  const capability = useQuery({
    ...getCloudCapabilityOptions(),
    retry: false,
  })
  const status = useQuery({
    ...getCloudStatusOptions(),
    refetchInterval: 5_000,
    retry: false,
  })
  const [confirmDisconnectOpen, setConfirmDisconnectOpen] = useState(false)
  const enroll = useMutation({
    ...enrollCloudMutation(),
    meta: { errorTitle: 'Could not connect this instance' },
  })
  const disconnect = useMutation({
    ...disconnectCloudMutation(),
    meta: { errorTitle: 'Could not disconnect this instance' },
  })
  const updateFeatures = useMutation({
    ...updateCloudFeaturesMutation(),
    meta: { errorTitle: 'Could not update this Temps Cloud setting' },
  })
  const reconcileBackupSource = useMutation({
    ...reconcileCloudBackupSourceMutation(),
    meta: { errorTitle: 'Could not retry managed backup setup' },
  })
  const ensureBackupSchedule = useMutation({
    ...ensureCloudBackupScheduleMutation(),
    meta: { errorTitle: 'Could not create the nightly backup schedule' },
  })
  const repointArchive = useMutation({
    ...repointContinuousArchiveSourceMutation(),
    meta: { errorTitle: 'Could not move the archive to Temps Cloud' },
  })
  const form = useForm<EnrollmentForm>({
    resolver: zodResolver(enrollmentSchema),
    defaultValues: { enrollmentCode: '' },
  })

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Temps Cloud' },
    ])
  }, [setBreadcrumbs])
  usePageTitle('Temps Cloud')

  const organizationChange = enroll.isError
    ? cloudOrganizationChange(enroll.error)
    : null
  const connected = status.data?.status === 'linked'
  const credentialRejected = status.data?.status === 'credential_rejected'
  const stateUnreadable = status.data?.status === 'state_unreadable'
  const degraded = connected && status.data?.health !== 'healthy'
  const cloudConsoleUrl = status.data?.backend_url ?? 'https://app.temps.sh'
  const cloudBillingUrl = `${cloudConsoleUrl.replace(/\/+$/, '')}/billing`
  const refresh = () =>
    Promise.all([
      queryClient.invalidateQueries({
        queryKey: getCloudStatusOptions().queryKey,
      }),
      queryClient.invalidateQueries({
        queryKey: getCloudCapabilityOptions().queryKey,
      }),
    ])

  const submit = form.handleSubmit(async ({ enrollmentCode }) => {
    try {
      await enroll.mutateAsync({ body: { enrollment_code: enrollmentCode } })
      form.reset()
      await refresh()
      toast.success('Instance connected to Temps Cloud')
    } catch (error) {
      // The app-wide mutation handler already toasts this failure. A code for
      // another organization means this instance is linked after all, so the
      // status is refreshed and the way out is shown below.
      if (cloudOrganizationChange(error)) await refresh()
    }
  })

  const remove = async () => {
    try {
      await disconnect.mutateAsync({})
      enroll.reset()
      await refresh()
      toast.success('Temps Cloud disconnected')
    } catch {
      // The app-wide mutation handler already toasts this failure.
    }
  }

  const createBackupSchedule = async () => {
    try {
      const managedBackupSetup = await ensureBackupSchedule.mutateAsync({})
      mergeManagedBackupSetup(managedBackupSetup)
      if (managedBackupSetup.schedule) {
        toast.success(
          `Schedule "${managedBackupSetup.schedule.name}" targets Temps Cloud`
        )
      } else {
        toast.error(managedBackupSetup.message)
      }
    } catch {
      // The app-wide mutation handler already toasts this failure.
    }
  }

  // Move one service's continuous archive to the managed destination so the
  // nightly Cloud schedule can back it up. The endpoint is the same one the
  // service page uses; the status poll picks up the cleared conflict.
  const repointToCloud = async (conflict: ManagedBackupArchiveConflict) => {
    const managedSourceId =
      status.data?.managed_backup_setup?.managed_s3_source_id
    if (managedSourceId == null) return
    try {
      await repointArchive.mutateAsync({
        path: { id: conflict.service_id },
        body: { new_s3_source_id: managedSourceId },
      })
      await refresh()
      toast.success(`${conflict.service_name} now archives to Temps Cloud`)
    } catch {
      // The app-wide mutation handler already toasts this failure.
    }
  }

  const setFeature = async (
    feature:
      | 'telemetry_enabled'
      | 'backups_enabled'
      | 'notifications_enabled'
      | 'console_access_enabled',
    enabled: boolean,
    label: string
  ) => {
    if (!status.data) return
    try {
      const updatedStatus = await updateFeatures.mutateAsync({
        body: { [feature]: enabled },
      })
      queryClient.setQueryData(getCloudStatusOptions().queryKey, updatedStatus)
      toast.success(`${label} ${enabled ? 'enabled' : 'disabled'}`)
    } catch {
      // The app-wide mutation handler already toasts this failure.
    }
  }

  // Merge into whatever the 5s poll has fetched since the request started,
  // not into the snapshot captured before it.
  const mergeManagedBackupSetup = (managedBackupSetup: ManagedBackupSetup) =>
    queryClient.setQueryData(
      getCloudStatusOptions().queryKey,
      (current: CloudStatus | undefined) =>
        current
          ? { ...current, managed_backup_setup: managedBackupSetup }
          : current
    )

  const retryBackupSource = async () => {
    try {
      const managedBackupSetup = await reconcileBackupSource.mutateAsync({})
      mergeManagedBackupSetup(managedBackupSetup)

      if (managedBackupSetup.ready) {
        toast.success('Managed backup source is ready')
      } else if (managedBackupSetup.action === 'renew_subscription') {
        toast.error('Renew the Cloud subscription to resume backup uploads')
      } else {
        toast.error(managedBackupSetup.message)
      }
    } catch {
      // The app-wide mutation handler already toasts this failure.
    }
  }

  if (status.isLoading) {
    return (
      <div className="w-full space-y-6 pb-12">
        <Skeleton className="h-24 w-full" />
        <Skeleton className="h-64 w-full" />
      </div>
    )
  }

  if (status.isError) {
    return (
      <div className="w-full pb-12">
        <Alert variant="destructive">
          <AlertCircle className="size-4" />
          <AlertTitle>Temps Cloud status unavailable</AlertTitle>
          <AlertDescription className="space-y-3">
            <p>
              {getErrorMessage(
                status.error,
                'The server could not report whether Temps Cloud is available.'
              )}
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => void status.refetch()}
              disabled={status.isFetching}
            >
              {status.isFetching ? <Loader2 className="animate-spin" /> : null}
              Try again
            </Button>
          </AlertDescription>
        </Alert>
      </div>
    )
  }

  return (
    <div className="w-full space-y-8 pb-12">
      <header className="border-b border-border pb-7">
        <div className="mb-3 flex items-center gap-2 font-mono text-[11px] uppercase tracking-[0.16em] text-muted-foreground">
          <Cloud className="size-3.5" /> Optional control plane
        </div>
        <h1 className="text-3xl font-semibold tracking-[-0.045em]">
          Temps Cloud
        </h1>
        <p className="mt-3 max-w-2xl text-sm leading-6 text-muted-foreground">
          See this instance alongside the rest of your fleet. Application
          traffic and primary telemetry storage stay on this machine.
        </p>
      </header>

      {organizationChange && (
        <Alert variant="destructive">
          <AlertCircle className="size-4" />
          <AlertTitle>Disconnect from Cloud first</AlertTitle>
          <AlertDescription className="space-y-3">
            <p className="[overflow-wrap:anywhere]">
              {organizationChange.detail}
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => setConfirmDisconnectOpen(true)}
              disabled={disconnect.isPending}
            >
              {disconnect.isPending ? (
                <Loader2 className="animate-spin" />
              ) : (
                <Unplug />
              )}
              Disconnect
            </Button>
          </AlertDescription>
        </Alert>
      )}

      {capability.isError && (
        <Alert variant="destructive">
          <AlertCircle className="size-4" />
          <AlertTitle>Temps Cloud capability unavailable</AlertTitle>
          <AlertDescription className="space-y-3">
            <p>
              {getErrorMessage(
                capability.error,
                'The server could not check whether new Cloud connections are available.'
              )}
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => void capability.refetch()}
              disabled={capability.isFetching}
            >
              {capability.isFetching ? (
                <Loader2 className="animate-spin" />
              ) : null}
              Try again
            </Button>
          </AlertDescription>
        </Alert>
      )}

      {capability.isSuccess && !capability.data.configured && (
        <Alert variant="destructive">
          <AlertCircle className="size-4" />
          <AlertTitle>Cloud connection needs configuration</AlertTitle>
          <AlertDescription>
            {capability.data?.reason ??
              'The managed backend is not configured.'}
          </AlertDescription>
        </Alert>
      )}

      {degraded ? (
        <Alert variant="destructive">
          <AlertCircle className="size-4" />
          <AlertTitle>Cloud connection is degraded</AlertTitle>
          <AlertDescription className="space-y-3">
            <p>
              {status.data?.health_message ||
                'Temps Cloud is linked, but the latest health check did not succeed. Local traffic and storage continue normally.'}
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => void status.refetch()}
              disabled={status.isFetching}
            >
              {status.isFetching ? <Loader2 className="animate-spin" /> : null}
              Check again
            </Button>
          </AlertDescription>
        </Alert>
      ) : null}

      <ConsoleAccessCard
        connected={connected}
        stateUnreadable={stateUnreadable}
        checked={status.data?.console_access_enabled ?? false}
        pending={updateFeatures.isPending}
        onCheckedChange={(enabled) =>
          void setFeature(
            'console_access_enabled',
            enabled,
            'Console access through Temps Cloud'
          )
        }
      />

      {connected ? (
        <div className="space-y-6">
          <Card className="overflow-hidden border-border shadow-none">
            <div className="grid border-b border-border bg-muted/20 md:grid-cols-[1fr_auto] md:items-center">
              <div className="p-6">
                <p className="mb-2 font-mono text-[10px] uppercase tracking-[0.15em] text-muted-foreground">
                  Connection state
                </p>
                <div className="flex items-center gap-3">
                  <span className="grid size-9 place-items-center rounded-full border border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-500">
                    <Check className="size-4" />
                  </span>
                  <div>
                    <h2 className="font-semibold">Connected</h2>
                    <p className="text-sm text-muted-foreground">
                      {status.data?.account_email
                        ? `Cloud account: ${status.data.account_email}`
                        : 'Cloud account unavailable — reconnect to refresh it'}
                    </p>
                    <p className="mt-0.5 text-xs text-muted-foreground">
                      {status.data?.status_message}
                    </p>
                  </div>
                </div>
              </div>
              <div className="border-t border-border p-6 md:border-l md:border-t-0">
                <Button
                  variant="outline"
                  onClick={() => setConfirmDisconnectOpen(true)}
                  disabled={disconnect.isPending}
                >
                  <Unplug /> Disconnect
                </Button>
              </div>
            </div>
            <CardContent className="grid gap-px bg-border p-0 sm:grid-cols-3">
              <StatusCell
                label="Mirror health"
                value={status.data?.health ?? 'unknown'}
                detail={status.data?.health_message ?? ''}
              />
              <StatusCell
                label="Instance ID"
                value={status.data?.instance_id?.slice(0, 12) ?? '—'}
                detail="Stable across reconnections"
                mono
              />
              <StatusCell
                label="Buffered spans"
                value={String(status.data?.spooled_spans ?? 0)}
                detail="Local storage remains primary"
                mono
              />
            </CardContent>
          </Card>

          <Card className="border-border shadow-none">
            <CardContent className="space-y-5 p-6">
              <div>
                <p className="font-mono text-[10px] uppercase tracking-[0.15em] text-muted-foreground">
                  Explicit data controls
                </p>
                <h2 className="mt-2 text-lg font-semibold">Cloud exports</h2>
                <p className="mt-1 text-sm text-muted-foreground">
                  Connecting does not export data. Enable only the Cloud
                  features you want this instance to use.
                </p>
              </div>

              {updateFeatures.isError ? (
                <Alert variant="destructive">
                  <AlertCircle className="size-4" />
                  <AlertTitle>Could not update Cloud exports</AlertTitle>
                  <AlertDescription>
                    {getErrorMessage(
                      updateFeatures.error,
                      'The server did not save the export choice. Try the switch again.'
                    )}
                  </AlertDescription>
                </Alert>
              ) : null}

              <div className="divide-y divide-border border-y border-border">
                <FeatureToggle
                  icon={<Radio />}
                  label="Export telemetry to Cloud"
                  description="Mirror privacy-filtered spans with opaque identifiers and no application-controlled attributes."
                  checked={status.data?.telemetry_enabled ?? false}
                  disabled={updateFeatures.isPending}
                  onCheckedChange={(enabled) =>
                    void setFeature(
                      'telemetry_enabled',
                      enabled,
                      'Cloud telemetry export'
                    )
                  }
                />
                <FeatureToggle
                  icon={<DatabaseBackup />}
                  label="Export backups to Cloud"
                  description="Upload eligible completed backup objects for managed recovery while keeping the local copy authoritative."
                  checked={status.data?.backups_enabled ?? false}
                  disabled={updateFeatures.isPending}
                  onCheckedChange={(enabled) =>
                    void setFeature(
                      'backups_enabled',
                      enabled,
                      'Cloud backup export'
                    )
                  }
                />
                {status.data?.managed_backup_setup ? (
                  <BackupSourceStatus
                    setup={status.data.managed_backup_setup}
                    cloudBillingUrl={cloudBillingUrl}
                    isRetrying={reconcileBackupSource.isPending}
                    onRetry={() => void retryBackupSource()}
                    isCreatingSchedule={ensureBackupSchedule.isPending}
                    onCreateSchedule={() => void createBackupSchedule()}
                    repointingServiceId={
                      repointArchive.isPending
                        ? (repointArchive.variables?.path.id ?? null)
                        : null
                    }
                    onRepoint={(conflict) => void repointToCloud(conflict)}
                  />
                ) : null}
                <FeatureToggle
                  icon={<Bell />}
                  label="Send notifications through Cloud"
                  description="Allow notification providers configured for Temps Cloud to send alert payloads."
                  checked={status.data?.notifications_enabled ?? false}
                  disabled={updateFeatures.isPending}
                  onCheckedChange={(enabled) =>
                    void setFeature(
                      'notifications_enabled',
                      enabled,
                      'Cloud notification delivery'
                    )
                  }
                />
              </div>
            </CardContent>
          </Card>
        </div>
      ) : credentialRejected ? (
        <Card className="border-destructive/40 shadow-none">
          <CardContent className="space-y-5 p-6 md:p-8">
            <Alert
              variant="destructive"
              className="border-0 p-0 [&>svg]:left-0 [&>svg]:top-0"
            >
              <AlertCircle className="size-4" />
              <AlertTitle>Connection lost</AlertTitle>
              <AlertDescription className="space-y-3">
                <p>
                  Temps Cloud rejected this installation’s saved credential. The
                  previous link is still stored on this instance.
                </p>
                {status.data?.account_email && (
                  <p>Cloud account: {status.data.account_email}</p>
                )}
                <p>
                  Disconnect the previous link, then paste a reconnect code from
                  the existing instance in Temps Cloud.
                </p>
                <p>
                  Disconnecting disables Cloud exports, removes managed backup
                  schedules, and revokes Cloud console access and its sessions.
                  It removes the saved Cloud credential. Local services and
                  deployments remain available. After reconnecting, review your
                  Cloud exports and backup schedule.
                </p>
                <p>{status.data?.health_message}</p>
              </AlertDescription>
            </Alert>
            {disconnect.isError && (
              <Alert variant="destructive">
                <AlertTitle>Could not disconnect this instance</AlertTitle>
                <AlertDescription>
                  {getErrorMessage(
                    disconnect.error,
                    'The previous Cloud link could not be removed. Try again.'
                  )}
                </AlertDescription>
              </Alert>
            )}
            <Button
              type="button"
              variant="outline"
              onClick={() => setConfirmDisconnectOpen(true)}
              disabled={disconnect.isPending}
            >
              {disconnect.isPending ? (
                <Loader2 className="animate-spin" />
              ) : (
                <Unplug />
              )}
              Disconnect
            </Button>
          </CardContent>
        </Card>
      ) : stateUnreadable ? (
        <Card className="border-destructive/40 shadow-none">
          <CardContent className="p-6 md:p-8">
            <Alert variant="destructive" className="border-0 p-0">
              <AlertCircle className="size-4" />
              <AlertTitle>Cloud credentials need recovery</AlertTitle>
              <AlertDescription className="space-y-3">
                <p>{status.data?.status_message}</p>
                <p>
                  Temps will not overwrite the existing credential file. Restore
                  the encryption key that created it, or back up and remove the
                  unreadable Cloud state file before reconnecting.
                </p>
              </AlertDescription>
            </Alert>
          </CardContent>
        </Card>
      ) : (
        <div
          id="cloud-connect"
          className="grid gap-8 lg:grid-cols-[minmax(0,1fr)_280px]"
        >
          <Card className="border-border shadow-none">
            <CardContent className="p-6 md:p-8">
              <div className="mb-8 flex items-start justify-between gap-4">
                <div>
                  <p className="mb-2 font-mono text-[10px] uppercase tracking-[0.15em] text-muted-foreground">
                    Two-step setup
                  </p>
                  <h2 className="text-xl font-semibold tracking-tight">
                    Connect this instance
                  </h2>
                </div>
                <span className="rounded-full border border-border px-2.5 py-1 font-mono text-[10px] text-muted-foreground">
                  ~30 sec
                </span>
              </div>
              <form onSubmit={submit} className="space-y-5">
                <div className="space-y-2">
                  <div className="flex items-center justify-between">
                    <Label htmlFor="enrollment-code">
                      1. Paste enrollment code
                    </Label>
                    <a
                      href={cloudConsoleUrl}
                      target="_blank"
                      rel="noreferrer"
                      className="text-xs text-muted-foreground underline underline-offset-4 hover:text-foreground"
                    >
                      Get a code
                    </a>
                  </div>
                  <Input
                    id="enrollment-code"
                    autoFocus
                    placeholder="ABCD-EFGH"
                    className="h-12 font-mono uppercase tracking-[0.12em]"
                    aria-invalid={Boolean(form.formState.errors.enrollmentCode)}
                    {...form.register('enrollmentCode')}
                  />
                  {form.formState.errors.enrollmentCode && (
                    <p className="text-xs text-destructive">
                      {form.formState.errors.enrollmentCode.message}
                    </p>
                  )}
                </div>
                <Button
                  type="submit"
                  className="h-11 w-full"
                  disabled={
                    enroll.isPending ||
                    !capability.isSuccess ||
                    !capability.data.configured
                  }
                >
                  {enroll.isPending ? (
                    <Loader2 className="animate-spin" />
                  ) : (
                    <Radio />
                  )}{' '}
                  2. Connect
                </Button>
              </form>
              <p className="mt-5 text-xs leading-5 text-muted-foreground">
                The code is exchanged for an instance-only credential stored
                with owner-only file permissions. Connecting does not export
                data by itself. Telemetry mirroring, Cloud backup uploads, and
                Cloud notification delivery are separate opt-ins and remain off
                until you enable them. When telemetry mirroring is enabled,
                spans contain opaque trace and span aliases, a neutral operation
                category, timestamp, and duration. Source code, environment
                variables, secrets, and application traffic never leave this
                instance.
              </p>
            </CardContent>
          </Card>

          <aside className="static h-auto border-0 bg-transparent p-0">
            <ol className="space-y-5">
              <TrustItem icon={<ShieldCheck />} title="Local stays primary">
                A Cloud outage never blocks ingest, deploys, or traffic.
              </TrustItem>
              <TrustItem icon={<Radio />} title="Background mirror">
                Accepted spans move through a bounded, non-blocking queue.
              </TrustItem>
              <TrustItem icon={<AlertCircle />} title="Visible failure">
                Buffering, dropped mirror data, and rejected credentials are
                explicit.
              </TrustItem>
            </ol>
          </aside>
        </div>
      )}
      <ConfirmDeleteDialog
        open={confirmDisconnectOpen}
        onOpenChange={setConfirmDisconnectOpen}
        resourceType="Temps Cloud account"
        resourceName={status.data?.account_email || cloudConsoleUrl}
        verb="Disconnect"
        irreversible={false}
        consequences="Disconnecting disables Cloud exports, removes managed backup schedules, and revokes Cloud console access and its sessions. It removes the saved Cloud credential. Local services and deployments remain available. To reconnect you need a new enrollment code from Temps Cloud."
        isPending={disconnect.isPending}
        onConfirm={() => {
          void remove().finally(() => setConfirmDisconnectOpen(false))
        }}
      />
    </div>
  )
}

/**
 * ADR-045 §5: the console-access switch is always rendered, even when this
 * instance isn't linked to Temps Cloud at all — per CLAUDE.md "Feature
 * Discoverability", an unconfigured feature must onboard rather than
 * disappear. When not linked, the row stays visible but disabled, states
 * the precise reason, and links to the section below that fixes it.
 */
function ConsoleAccessCard({
  connected,
  stateUnreadable,
  checked,
  pending,
  onCheckedChange,
}: {
  connected: boolean
  stateUnreadable: boolean
  checked: boolean
  pending: boolean
  onCheckedChange: (checked: boolean) => void
}) {
  const description =
    'Cloud members with the owner or admin role on this instance can open ' +
    'this console at its Cloud console URL — no inbound port required. ' +
    'Enable this explicitly after linking the instance. Turning this off ' +
    'immediately revokes the ' +
    'Cloud sign-in provider and signs out every session created through it.'

  return (
    <Card className="border-border shadow-none">
      <CardContent className="space-y-4 p-6">
        <div>
          <p className="font-mono text-[10px] uppercase tracking-[0.15em] text-muted-foreground">
            Remote administration
          </p>
          <h2 className="mt-2 text-lg font-semibold">
            Console access through Temps Cloud
          </h2>
        </div>
        <div className="divide-y divide-border border-y border-border">
          <FeatureToggle
            icon={<MonitorSmartphone />}
            label="Console access through Temps Cloud"
            description={description}
            checked={connected && checked}
            disabled={!connected || pending}
            onCheckedChange={onCheckedChange}
          />
        </div>
        {!connected ? (
          <p className="text-xs text-muted-foreground">
            Not available — this instance is not connected to Temps Cloud.{' '}
            {stateUnreadable ? (
              'Resolve the Cloud credential issue above, then reconnect to enable it.'
            ) : (
              <a
                href="#cloud-connect"
                className="underline underline-offset-4 hover:text-foreground"
              >
                Connect it below
              </a>
            )}
          </p>
        ) : null}
      </CardContent>
    </Card>
  )
}

function BackupSourceStatus({
  setup,
  cloudBillingUrl,
  isRetrying,
  onRetry,
  isCreatingSchedule,
  onCreateSchedule,
  repointingServiceId,
  onRepoint,
}: {
  setup: ManagedBackupSetup
  cloudBillingUrl: string
  isRetrying: boolean
  onRetry: () => void
  isCreatingSchedule: boolean
  onCreateSchedule: () => void
  repointingServiceId: number | null
  onRepoint: (conflict: ManagedBackupArchiveConflict) => void
}) {
  const subscriptionRequired = setup.status === 'subscription_required'
  const ready = setup.status === 'ready'
  const retryable =
    setup.status === 'needs_setup' || setup.status === 'unavailable'
  const alertVariant = subscriptionRequired
    ? 'warning'
    : retryable
      ? 'destructive'
      : 'default'

  let title = 'Managed backup source disabled'
  if (ready) title = 'Managed backup source ready'
  if (retryable) title = 'Managed backup source needs attention'
  if (subscriptionRequired) title = 'Cloud subscription required'

  return (
    <div className="py-4 pl-10" aria-live="polite">
      <Alert
        variant={alertVariant}
        className={
          ready
            ? 'border-emerald-500/30 bg-emerald-500/5 [&>svg]:text-emerald-500'
            : undefined
        }
      >
        {ready ? (
          <CheckCircle2 className="size-4" />
        ) : setup.status === 'disabled' ? (
          <DatabaseBackup className="size-4" />
        ) : (
          <AlertCircle className="size-4" />
        )}
        <AlertTitle>{title}</AlertTitle>
        <AlertDescription className="space-y-3">
          <p>{setup.message}</p>
          {subscriptionRequired ? (
            <div className="space-y-3">
              <p>
                Local backups remain available. Managed uploads resume after the
                Temps Cloud subscription is renewed.
              </p>
              <Button asChild size="sm">
                <a href={cloudBillingUrl} target="_blank" rel="noreferrer">
                  Renew subscription <ExternalLink className="size-3.5" />
                </a>
              </Button>
            </div>
          ) : null}
          {retryable || ready ? (
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={onRetry}
              disabled={isRetrying}
            >
              <RefreshCw className={isRetrying ? 'animate-spin' : undefined} />
              {ready ? 'Check again' : 'Retry setup'}
            </Button>
          ) : null}
        </AlertDescription>
      </Alert>
      {ready ? (
        <BackupScheduleStatus
          schedule={setup.schedule ?? null}
          isCreating={isCreatingSchedule}
          onCreate={onCreateSchedule}
        />
      ) : null}
      {ready && setup.archive_conflicts.length > 0 ? (
        <ArchiveConflicts
          conflicts={setup.archive_conflicts}
          repointingServiceId={repointingServiceId}
          onRepoint={onRepoint}
        />
      ) : null}
    </div>
  )
}

/**
 * A ready destination that nothing writes to is not "nightly backups". This
 * block states which schedule targets Temps Cloud, or that none does and
 * what one click would create (ADR-044).
 */
function BackupScheduleStatus({
  schedule,
  isCreating,
  onCreate,
}: {
  schedule: ManagedBackupSchedule | null
  isCreating: boolean
  onCreate: () => void
}) {
  if (schedule) {
    const nextRun = schedule.next_run
      ? new Date(schedule.next_run).toLocaleString()
      : 'not scheduled'
    return (
      <div className="mt-3 flex items-start gap-3 rounded-md border border-border p-4 text-sm">
        <CalendarClock className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
        <div className="min-w-0 flex-1 space-y-1">
          <p className="font-medium">
            {schedule.name}
            {schedule.enabled ? null : (
              <span className="ml-2 text-xs font-normal text-muted-foreground">
                (paused)
              </span>
            )}
          </p>
          <p className="text-muted-foreground">
            Runs{' '}
            <code className="font-mono">{schedule.schedule_expression}</code>,
            keeps each backup {schedule.retention_period} day
            {schedule.retention_period === 1 ? '' : 's'}. Next run: {nextRun}.
          </p>
          <Link
            to="/backups"
            className="inline-block text-xs underline underline-offset-4 hover:text-foreground"
          >
            Edit in backups
          </Link>
        </div>
      </div>
    )
  }
  return (
    <Alert className="mt-3">
      <CalendarClock className="size-4" />
      <AlertTitle>No schedule writes to Temps Cloud yet</AlertTitle>
      <AlertDescription className="space-y-3">
        <p>
          The destination is ready, but no backup schedule targets it, so
          nothing is being backed up to Cloud. Creating the default schedule
          backs up every database and the control plane nightly at 02:00 and
          keeps each backup for your plan&apos;s retention. You can rename,
          retime or delete it afterwards like any other schedule.
        </p>
        <div className="flex flex-wrap items-center gap-3">
          <Button
            type="button"
            size="sm"
            onClick={onCreate}
            disabled={isCreating}
          >
            {isCreating ? (
              <Loader2 className="animate-spin" />
            ) : (
              <CalendarClock />
            )}
            Create nightly schedule
          </Button>
          <Link
            to="/backups"
            className="text-xs underline underline-offset-4 hover:text-foreground"
          >
            Or pick the destination on an existing schedule
          </Link>
        </div>
      </AlertDescription>
    </Alert>
  )
}

/**
 * A Postgres or MariaDB service whose WAL or binlog archive is pinned to
 * another S3 source fails every night under the Cloud schedule: archiving
 * must not move between sources silently. Name each one and offer the
 * audited repoint (ADR-044).
 */
function ArchiveConflicts({
  conflicts,
  repointingServiceId,
  onRepoint,
}: {
  conflicts: ManagedBackupArchiveConflict[]
  repointingServiceId: number | null
  onRepoint: (conflict: ManagedBackupArchiveConflict) => void
}) {
  return (
    <Alert variant="warning" className="mt-3">
      <AlertCircle className="size-4" />
      <AlertTitle>
        {conflicts.length === 1
          ? '1 service archives somewhere else'
          : `${conflicts.length} services archive somewhere else`}
      </AlertTitle>
      <AlertDescription className="space-y-3">
        <p>
          These services keep their WAL or binlog archive on another S3 source,
          so the Cloud schedule cannot back them up and their runs fail.
          Repointing moves archiving to Temps Cloud from now on; data already
          archived stays under the old source and is no longer replayable from
          here.
        </p>
        <ul className="space-y-2">
          {conflicts.map((conflict) => (
            <li
              key={conflict.service_id}
              className="flex flex-wrap items-center justify-between gap-2"
            >
              <span>
                <span className="font-medium">{conflict.service_name}</span>{' '}
                <span className="text-muted-foreground">
                  ({conflict.service_type}) archives to{' '}
                  {conflict.pinned_s3_source_name}
                </span>
              </span>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => onRepoint(conflict)}
                disabled={repointingServiceId !== null}
              >
                {repointingServiceId === conflict.service_id ? (
                  <Loader2 className="animate-spin" />
                ) : null}
                Repoint to Temps Cloud
              </Button>
            </li>
          ))}
        </ul>
      </AlertDescription>
    </Alert>
  )
}

function StatusCell({
  label,
  value,
  detail,
  mono = false,
}: {
  label: string
  value: string
  detail: string
  mono?: boolean
}) {
  return (
    <div className="bg-card p-5">
      <p className="text-xs text-muted-foreground">{label}</p>
      <p
        className={`mt-2 text-sm font-semibold capitalize ${mono ? 'font-mono' : ''}`}
      >
        {value.split('_').join(' ')}
      </p>
      <p className="mt-1 text-[11px] leading-4 text-muted-foreground">
        {detail}
      </p>
    </div>
  )
}

function FeatureToggle({
  icon,
  label,
  description,
  checked,
  disabled,
  onCheckedChange,
}: {
  icon: ReactNode
  label: string
  description: string
  checked: boolean
  disabled: boolean
  onCheckedChange: (checked: boolean) => void
}) {
  return (
    <div className="grid grid-cols-[28px_minmax(0,1fr)_auto] items-start gap-3 py-4">
      <span className="mt-0.5 text-muted-foreground [&>svg]:size-4">
        {icon}
      </span>
      <div>
        <p className="text-sm font-medium">{label}</p>
        <p className="mt-1 text-xs leading-5 text-muted-foreground">
          {description}
        </p>
      </div>
      <Switch
        className="mt-0.5"
        checked={checked}
        disabled={disabled}
        onCheckedChange={onCheckedChange}
        aria-label={label}
      />
    </div>
  )
}

function TrustItem({
  icon,
  title,
  children,
}: {
  icon: ReactNode
  title: string
  children: ReactNode
}) {
  return (
    <li className="grid grid-cols-[28px_1fr] gap-3 border-t border-border pt-4 first:border-0 first:pt-0">
      <span className="mt-0.5 text-muted-foreground [&>svg]:size-4">
        {icon}
      </span>
      <div>
        <h3 className="text-sm font-medium">{title}</h3>
        <p className="mt-1 text-xs leading-5 text-muted-foreground">
          {children}
        </p>
      </div>
    </li>
  )
}
