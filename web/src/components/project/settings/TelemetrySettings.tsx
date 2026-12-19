// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Where this project's spans are stored, and how much of each span may leave
 * the instance (ADR-040 fidelity + ADR-041 write mode).
 *
 * The two controls live together because they are gated on each other: a
 * Cloud-primary project must be at `queryable` fidelity, and a `queryable`
 * project cannot be lowered back to `metered` while it is Cloud-primary. Split
 * across two screens, an operator would meet each refusal without the context
 * that explains it.
 *
 * The Cloud-primary option **always renders**, including on an instance that
 * has never been linked. When it is unavailable it says what it would do, what
 * is missing, and links to the page that fixes it — the server answers with
 * `cloud_write_mode_available: false` plus a reason and a setup path in exactly
 * that state, so this never has to guess.
 */

import {
  ProjectResponse,
  type CloudTelemetryFidelity,
  type CloudTelemetryWriteMode,
  type ProjectCloudTelemetryResponse,
} from '@/api/client'
import {
  getProjectCloudTelemetry,
  updateProjectCloudTelemetry,
} from '@/api/client/sdk.gen'
import {
  getCloudTelemetryStatusQueryKey,
  getProjectCloudTelemetryOptions,
  getProjectCloudTelemetryQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { problemDetail, problemSetupPath } from '@/lib/api-problem'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Checkbox } from '@/components/ui/checkbox'
import {
  CLOUD_AI_METADATA_KEYS,
  cloudAiMetadataMissing,
} from '@/lib/cloud-ai-metadata'
import {
  allowedRequestPathKeys,
  cloudRequestPathState,
  requestPathChange as requestPathChangeFor,
  nextCloudAllowlist,
} from '@/lib/cloud-request-path'
import { Label } from '@/components/ui/label'
import { SettingsSection } from '@/components/ui/settings-section'
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import { Skeleton } from '@/components/ui/skeleton'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { formatDistanceToNow } from 'date-fns'
import {
  AlertTriangle,
  ArrowRight,
  CloudUpload,
  HardDrive,
  Info,
} from 'lucide-react'
import { useEffect, useState } from 'react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { PageHeader } from '@temps-sdk/ds'

/** Poll while spans are failing or queued, so the alert tracks reality. */
const DELIVERY_POLL_ACTIVE_MS = 15_000
/** Slower otherwise, so a failure that starts while the page is open appears. */
const DELIVERY_POLL_IDLE_MS = 60_000

interface TelemetrySettingsProps {
  project: ProjectResponse
}

const WRITE_MODE_COPY: Record<
  CloudTelemetryWriteMode,
  { title: string; description: string; icon: typeof HardDrive }
> = {
  local: {
    title: 'Store spans on this instance',
    description:
      'Spans are written to this instance’s span store first, then optionally mirrored to Temps Cloud. This is the default and what every service did before Cloud-primary writes existed.',
    icon: HardDrive,
  },
  cloud: {
    title: 'Write spans to Temps Cloud',
    description:
      'Spans go straight to this instance’s durable telemetry queue and are shipped to Temps Cloud. No span for this service is stored on this instance — which is how a local span store stops being necessary. Traces are then read back from Cloud.',
    icon: CloudUpload,
  },
}

const FIDELITY_COPY: Record<
  CloudTelemetryFidelity,
  { title: string; description: string }
> = {
  metered: {
    title: 'Metered',
    description:
      'Only pseudonymised counters and timings leave this instance. Nothing readable — no span names, no attributes — so these spans cannot be searched in Cloud.',
  },
  queryable: {
    title: 'Queryable',
    description:
      'Span names, timings and the allowlisted attributes leave this instance, so traces can be searched and read in Cloud.',
  },
}

function WriteModeBadge({
  settings,
}: {
  settings: ProjectCloudTelemetryResponse
}) {
  if (settings.effective_write_mode === settings.write_mode) {
    return (
      <Badge
        variant={settings.write_mode === 'cloud' ? 'default' : 'secondary'}
      >
        {settings.write_mode === 'cloud' ? 'Cloud-primary' : 'Local'}
      </Badge>
    )
  }
  // Intent and reality disagree — a quota or credential fallback. Showing only
  // the declared mode here would tell the operator their spans are somewhere
  // they are not.
  return <Badge variant="destructive">Falling back to local storage</Badge>
}

/**
 * Shown only while delivery is failing *now* — spans that already failed an
 * attempt are still being retried. It clears on its own once Cloud accepts
 * again. Spans that were lost to a past failure are history, not an alert, and
 * live in {@link DeliveryGapList}: an alert driven by them would stay red on an
 * instance that recovered long ago.
 */
function DeliveryFailingAlert({
  settings,
}: {
  settings: ProjectCloudTelemetryResponse
}) {
  if (!settings.delivery_failing) return null
  return (
    <Alert variant="destructive">
      <AlertTriangle className="h-4 w-4" />
      <AlertTitle>Delivery to Temps Cloud is failing</AlertTitle>
      <AlertDescription className="space-y-2">
        <p>
          {settings.retrying_spans.toLocaleString()} span
          {settings.retrying_spans === 1 ? ' is' : 's are'} waiting to be
          delivered
          {settings.delivery_failing_since
            ? `, the oldest since ${new Date(settings.delivery_failing_since).toLocaleString()}`
            : ''}
          . They are not in Traces until Temps Cloud accepts them. Spans that
          run out of retries are lost and listed under Storage history.
        </p>
        {settings.delivery_failure_action && (
          <p>{settings.delivery_failure_action}</p>
        )}
        {settings.delivery_failure_error && (
          <p className="font-mono text-xs break-all">
            {settings.delivery_failure_error}
          </p>
        )}
        {settings.delivery_failure_setup_path && (
          <Button asChild size="sm" variant="outline" className="gap-1.5">
            <Link to={settings.delivery_failure_setup_path}>
              Open Temps Cloud settings
              <ArrowRight className="size-3.5" />
            </Link>
          </Button>
        )}
      </AlertDescription>
    </Alert>
  )
}

/**
 * Stretches of span time that reached this instance but never reached Temps
 * Cloud. Neutral on purpose: the failure is over, and what the operator needs
 * is which time range in Traces is incomplete and why.
 */
function DeliveryGapList({
  settings,
}: {
  settings: ProjectCloudTelemetryResponse
}) {
  const gaps = settings.delivery_gaps
  if (gaps.length === 0) return null
  const listed = gaps.reduce((sum, gap) => sum + gap.undelivered_spans, 0)
  const unlisted = Math.max(settings.dead_lettered_spans - listed, 0)
  return (
    <div className="space-y-2">
      <p className="text-xs font-medium">
        Spans never delivered to Temps Cloud
      </p>
      {gaps.map((gap) => (
        <div
          key={`${gap.first_span_at}-${gap.last_span_at}`}
          className="rounded-md border bg-muted/30 p-3 text-xs leading-5"
        >
          <p className="font-medium">
            {gap.undelivered_spans.toLocaleString()} span
            {gap.undelivered_spans === 1 ? '' : 's'} from{' '}
            {new Date(gap.first_span_at).toLocaleString()} to{' '}
            {new Date(gap.last_span_at).toLocaleString()}
          </p>
          <p className="mt-1 text-muted-foreground">
            Retries ran out
            {gap.gave_up_at
              ? ` on ${new Date(gap.gave_up_at).toLocaleString()}`
              : ''}
            , so traces from this range are incomplete in Traces.
          </p>
          {gap.last_error && (
            <p className="mt-1 font-mono break-all text-muted-foreground">
              {gap.last_error}
            </p>
          )}
        </div>
      ))}
      {settings.delivery_gaps_truncated && (
        <p className="text-xs text-muted-foreground">
          Only the {gaps.length} most recent periods are listed.{' '}
          {unlisted > 0
            ? `${unlisted.toLocaleString()} older undelivered span${unlisted === 1 ? '' : 's'} ${unlisted === 1 ? 'is' : 'are'} not shown here.`
            : ''}
        </p>
      )}
    </div>
  )
}

export function TelemetrySettings({ project }: TelemetrySettingsProps) {
  usePageTitle(`Telemetry storage - ${project.name}`)
  const queryClient = useQueryClient()

  const {
    data: settings,
    isPending,
    isError,
    error,
    refetch,
  } = useQuery({
    ...getProjectCloudTelemetryOptions({ path: { project_id: project.id } }),
    // Delivery state changes without anyone touching this page: a failing
    // alert has to clear once Cloud accepts again, and a new failure has to
    // appear, while the operator is looking at it.
    refetchInterval: (query) =>
      query.state.data?.delivery_failing || query.state.data?.queued_spans
        ? DELIVERY_POLL_ACTIVE_MS
        : DELIVERY_POLL_IDLE_MS,
  })

  const [writeMode, setWriteMode] = useState<CloudTelemetryWriteMode>('local')
  const [fidelity, setFidelity] = useState<CloudTelemetryFidelity>('metered')
  const [aiMetadata, setAiMetadata] = useState(false)
  const [requestPath, setRequestPath] = useState<boolean | 'indeterminate'>(
    false
  )

  // Reset the draft controls only when the *saved* values change (a save, or
  // another operator's edit). Keyed on the whole response, the delivery-state
  // polling above would overwrite an unsaved choice every few seconds.
  const savedWriteMode = settings?.write_mode
  const savedFidelity = settings?.fidelity
  const savedAllowlist = settings?.attribute_allowlist
  useEffect(() => {
    if (!savedWriteMode || !savedFidelity || !savedAllowlist) return
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setWriteMode(savedWriteMode)
    setFidelity(savedFidelity)
    setAiMetadata(
      CLOUD_AI_METADATA_KEYS.every((key) => savedAllowlist.includes(key))
    )
    setRequestPath(cloudRequestPathState(savedAllowlist))
  }, [savedWriteMode, savedFidelity, savedAllowlist])

  const save = useMutation({
    mutationFn: async ({
      nextWriteMode,
      nextFidelity,
      metadataChange,
      requestPathChange,
      writeModeChanged,
      fidelityChanged,
    }: {
      nextWriteMode: CloudTelemetryWriteMode
      nextFidelity: CloudTelemetryFidelity
      metadataChange: boolean | null
      requestPathChange: boolean | null
      writeModeChanged: boolean
      fidelityChanged: boolean
    }) => {
      // The allowlist is a replacement field. Read it from the server at save
      // time so another operator's additions and removals survive this edit.
      const latest =
        metadataChange === null && requestPathChange === null
          ? null
          : (
              await getProjectCloudTelemetry({
                path: { project_id: project.id },
                throwOnError: true,
              })
            ).data
      const allowlist = latest
        ? nextCloudAllowlist(latest.attribute_allowlist, {
            aiMetadata: metadataChange,
            requestPath: requestPathChange,
          })
        : null
      const { data } = await updateProjectCloudTelemetry({
        path: { project_id: project.id },
        body: {
          ...(writeModeChanged ? { write_mode: nextWriteMode } : {}),
          ...(fidelityChanged ? { fidelity: nextFidelity } : {}),
          ...(allowlist ? { attribute_allowlist: allowlist } : {}),
        },
        throwOnError: true,
      })
      return data
    },
    onSuccess: (updated) => {
      queryClient.setQueryData(
        getProjectCloudTelemetryQueryKey({ path: { project_id: project.id } }),
        updated
      )
      void queryClient.invalidateQueries({
        queryKey: getCloudTelemetryStatusQueryKey(),
      })
      toast.success(
        updated.write_mode === 'cloud'
          ? 'This service’s spans now go to Temps Cloud. They are no longer stored on this instance.'
          : 'This service’s spans are stored on this instance.'
      )
    },
    onError: (mutationError) => {
      // The refusal names the one missing prerequisite. Surfacing a generic
      // failure here would leave the operator guessing between four unrelated
      // fixes.
      toast.error(
        problemDetail(
          mutationError,
          'Could not change this service’s telemetry storage.'
        ),
        {
          action: problemSetupPath(mutationError)
            ? {
                label: 'Fix this',
                onClick: () => {
                  window.location.href = problemSetupPath(
                    mutationError
                  ) as string
                },
              }
            : undefined,
          duration: 12_000,
        }
      )
    },
  })

  if (isPending) {
    return (
      <div className="w-full space-y-4 px-4 py-8 sm:px-6">
        <Skeleton className="h-8 w-64" />
        <Skeleton className="h-48 w-full" />
        <Skeleton className="h-40 w-full" />
      </div>
    )
  }

  if (isError || !settings) {
    return (
      <div className="w-full px-4 py-8 sm:px-6">
        <Alert variant="destructive">
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>Telemetry storage settings unavailable</AlertTitle>
          <AlertDescription className="space-y-3">
            <p>
              {problemDetail(
                error,
                'This instance could not report where this service’s spans are stored.'
              )}
            </p>
            <Button size="sm" variant="outline" onClick={() => void refetch()}>
              Try again
            </Button>
          </AlertDescription>
        </Alert>
      </div>
    )
  }

  const cloudAvailable = settings.cloud_write_mode_available
  const savedAiMetadata = CLOUD_AI_METADATA_KEYS.every((key) =>
    settings.attribute_allowlist.includes(key)
  )
  const savedRequestPath = cloudRequestPathState(settings.attribute_allowlist)
  const savedRequestPathKeys = allowedRequestPathKeys(
    settings.attribute_allowlist
  )
  const dirty =
    writeMode !== settings.write_mode ||
    fidelity !== settings.fidelity ||
    aiMetadata !== savedAiMetadata ||
    requestPath !== savedRequestPath
  // Lowering fidelity while Cloud-primary is refused by the server; saying so
  // here is cheaper for the operator than a round trip that ends in an error.
  const downgradeBlocked = writeMode === 'cloud' && fidelity === 'metered'

  return (
    <div className="w-full space-y-6">
      <PageHeader
        title="Telemetry storage"
        description={`Where ${project.name}’s spans are stored, and how much of each span may leave this instance.`}
        actions={<WriteModeBadge settings={settings} />}
      />

      {settings.effective_write_mode !== settings.write_mode && (
        <Alert variant="destructive">
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>
            Spans are not going where this service’s settings say
          </AlertTitle>
          <AlertDescription>
            {settings.effective_reason_message ??
              'Temps Cloud is not accepting this service’s spans, so they are being stored on this instance instead.'}{' '}
            The setting below is unchanged and takes effect again automatically
            once Cloud accepts.
          </AlertDescription>
        </Alert>
      )}

      <DeliveryFailingAlert settings={settings} />

      {settings.queued_spans > 0 && !settings.delivery_failing && (
        <Alert>
          <Info className="h-4 w-4" />
          <AlertTitle>
            {settings.queued_spans.toLocaleString()} span
            {settings.queued_spans === 1 ? '' : 's'} waiting to reach Temps
            Cloud
          </AlertTitle>
          <AlertDescription>
            These are durably queued on this instance and survive a restart.
            They are not readable in Traces until Cloud accepts them.
          </AlertDescription>
        </Alert>
      )}

      {/* ── Write mode ─────────────────────────────────────────────── */}
      <SettingsSection
        id="setting-span-storage"
        title="Where spans are stored"
        description="Choose whether this service's spans are stored locally or in Temps Cloud"
        icon={HardDrive}
      >
        <div className="space-y-4">
          <RadioGroup
            value={writeMode}
            onValueChange={(value) =>
              setWriteMode(value as CloudTelemetryWriteMode)
            }
            className="space-y-3"
          >
            {(['local', 'cloud'] as const).map((mode) => {
              const copy = WRITE_MODE_COPY[mode]
              const disabled = mode === 'cloud' && !cloudAvailable
              return (
                <div
                  key={mode}
                  className={`flex gap-3 rounded-lg border p-4 ${
                    disabled ? 'opacity-70' : ''
                  }`}
                >
                  <RadioGroupItem
                    value={mode}
                    id={`write-mode-${mode}`}
                    disabled={disabled}
                    className="mt-1"
                  />
                  <div className="min-w-0 flex-1 space-y-1">
                    <Label
                      htmlFor={`write-mode-${mode}`}
                      className="flex items-center gap-2 text-sm font-medium"
                    >
                      <copy.icon className="size-4 text-muted-foreground" />
                      {copy.title}
                    </Label>
                    <p className="text-xs leading-5 text-muted-foreground">
                      {copy.description}
                    </p>
                    {disabled && settings.reason && (
                      // Never render nothing: the option stays visible and
                      // explains itself instead of disappearing.
                      <div className="mt-2 rounded-md border border-dashed bg-muted/40 p-3">
                        <p className="text-xs leading-5 text-muted-foreground">
                          {settings.reason}
                        </p>
                        {settings.setup_path && (
                          <Button
                            asChild
                            size="sm"
                            variant="outline"
                            className="mt-2 gap-1.5"
                          >
                            <Link to={settings.setup_path}>
                              Set this up
                              <ArrowRight className="size-3.5" />
                            </Link>
                          </Button>
                        )}
                      </div>
                    )}
                  </div>
                </div>
              )
            })}
          </RadioGroup>

          {writeMode === 'cloud' && settings.write_mode !== 'cloud' && (
            <Alert>
              <AlertTriangle className="h-4 w-4" />
              <AlertTitle>What changes when you save this</AlertTitle>
              <AlertDescription>
                New spans stop being written to this instance. Spans already
                stored here stay readable until they age out of retention, and
                traces from after the switch are read back from Temps Cloud. A
                query that crosses the switch is answered from one side and told
                you where it was cut — never silently merged.
              </AlertDescription>
            </Alert>
          )}
        </div>
      </SettingsSection>

      {/* ── Fidelity ───────────────────────────────────────────────── */}
      <SettingsSection
        id="setting-span-fidelity"
        title="Span fidelity"
        defaultOpen={cloudAiMetadataMissing(settings)}
        description="Control how much of each span leaves this instance for Temps Cloud"
        icon={CloudUpload}
      >
        <div className="space-y-4">
          <RadioGroup
            value={fidelity}
            onValueChange={(value) =>
              setFidelity(value as CloudTelemetryFidelity)
            }
            className="space-y-3"
          >
            {(['metered', 'queryable'] as const).map((tier) => {
              const copy = FIDELITY_COPY[tier]
              return (
                <div key={tier} className="flex gap-3 rounded-lg border p-4">
                  <RadioGroupItem
                    value={tier}
                    id={`fidelity-${tier}`}
                    className="mt-1"
                  />
                  <div className="min-w-0 flex-1 space-y-1">
                    <Label
                      htmlFor={`fidelity-${tier}`}
                      className="text-sm font-medium"
                    >
                      {copy.title}
                    </Label>
                    <p className="text-xs leading-5 text-muted-foreground">
                      {copy.description}
                    </p>
                  </div>
                </div>
              )
            })}
          </RadioGroup>

          <div className="flex items-start gap-3 rounded-lg border p-4">
            <Checkbox
              id="cloud-ai-metadata"
              checked={aiMetadata}
              onCheckedChange={(value) => setAiMetadata(value === true)}
              disabled={fidelity !== 'queryable'}
            />
            <div className="space-y-1">
              <Label htmlFor="cloud-ai-metadata">
                Allow AI metadata in Cloud
              </Label>
              <p className="text-xs leading-5 text-muted-foreground">
                Send provider, model, operation, and token counts so AI Activity
                can identify model calls. This option adds no prompts,
                responses, or tool content. It applies to new spans after
                saving; attributes omitted from older spans cannot be recovered.
                Requires queryable fidelity.
              </p>
            </div>
          </div>

          <div className="flex items-start gap-3 rounded-lg border p-4">
            <Checkbox
              id="cloud-request-path"
              checked={requestPath}
              onCheckedChange={(value) => setRequestPath(value === true)}
              aria-describedby="cloud-request-path-help"
              disabled={fidelity !== 'queryable'}
            />
            <div className="space-y-1">
              <Label htmlFor="cloud-request-path">
                Allow request paths in Cloud
              </Label>
              <p
                id="cloud-request-path-help"
                className="text-xs leading-5 text-muted-foreground"
              >
                Send url.path and http.target, so a page’s backend requests can
                be found in Cloud-served windows. http.target includes the query
                string. It applies to new spans after saving; spans sent while
                request paths were not allowed don’t carry them. Requires
                queryable fidelity.
              </p>
              {savedRequestPath === 'indeterminate' && (
                <p className="text-xs leading-5">
                  Only {savedRequestPathKeys.join(' and ')} is allowed now.
                  Check to allow both, or clear to remove it.
                </p>
              )}
            </div>
          </div>

          {settings.attribute_allowlist.length > 0 && (
            <div className="rounded-md border bg-muted/30 p-3">
              <p className="text-xs font-medium">Attributes allowed to leave</p>
              <div className="mt-2 flex flex-wrap gap-1.5">
                {settings.attribute_allowlist.map((key) => (
                  <Badge
                    key={key}
                    variant="outline"
                    className="font-mono text-[11px]"
                  >
                    {key}
                  </Badge>
                ))}
              </div>
            </div>
          )}

          {downgradeBlocked && (
            <Alert variant="destructive">
              <AlertTriangle className="h-4 w-4" />
              <AlertTitle>
                Metered fidelity cannot be combined with Cloud-primary writes
              </AlertTitle>
              <AlertDescription>
                Metered spans are pseudonymised placeholders that cannot be read
                back, and a Cloud-primary service stores nothing here — this
                service’s traces would exist nowhere. Choose “Store spans on
                this instance”, or keep fidelity at Queryable.
              </AlertDescription>
            </Alert>
          )}
        </div>
        <div className="mt-6 flex justify-end gap-2">
          {dirty && (
            <Button
              variant="ghost"
              onClick={() => {
                setWriteMode(settings.write_mode)
                setFidelity(settings.fidelity)
                setAiMetadata(savedAiMetadata)
                setRequestPath(savedRequestPath)
              }}
              disabled={save.isPending}
            >
              Cancel
            </Button>
          )}
          <Button
            onClick={() =>
              save.mutate({
                nextWriteMode: writeMode,
                nextFidelity: fidelity,
                metadataChange:
                  aiMetadata !== savedAiMetadata ? aiMetadata : null,
                requestPathChange: requestPathChangeFor(
                  requestPath,
                  savedRequestPath
                ),
                writeModeChanged: writeMode !== settings.write_mode,
                fidelityChanged: fidelity !== settings.fidelity,
              })
            }
            disabled={!dirty || downgradeBlocked || save.isPending}
          >
            {save.isPending ? 'Saving…' : 'Save changes'}
          </Button>
        </div>
      </SettingsSection>

      {/* ── History ────────────────────────────────────────────────── */}
      {(settings.intervals.length > 0 ||
        settings.gap_windows.length > 0 ||
        settings.delivery_gaps.length > 0) && (
        <Card>
          <CardHeader>
            <CardTitle className="text-base">Storage history</CardTitle>
            <CardDescription>
              Where this service’s spans actually went, which is what decides
              which store answers a query for a given time range.
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-4">
            {settings.gap_windows.length > 0 && (
              <div className="space-y-2">
                <p className="text-xs font-medium text-destructive">
                  Spans not captured anywhere
                </p>
                {settings.gap_windows.map((gap) => (
                  <div
                    key={`${gap.started_at}-${gap.ended_at}`}
                    className="rounded-md border border-destructive/40 bg-destructive/5 p-3 text-xs leading-5"
                  >
                    <p className="font-medium">
                      {gap.dropped_spans.toLocaleString()} span
                      {gap.dropped_spans === 1 ? '' : 's'} lost between{' '}
                      {new Date(gap.started_at).toLocaleString()} and{' '}
                      {new Date(gap.ended_at).toLocaleString()}
                    </p>
                    <p className="mt-1 text-muted-foreground">{gap.message}</p>
                  </div>
                ))}
              </div>
            )}

            <DeliveryGapList settings={settings} />

            <div className="overflow-hidden rounded-md border">
              {settings.intervals.map((interval) => (
                <div
                  key={`${interval.mode}-${interval.effective_from}`}
                  className="flex flex-col gap-1 border-b p-3 last:border-b-0 sm:flex-row sm:items-center sm:justify-between"
                >
                  <div className="min-w-0">
                    <p className="text-sm font-medium">
                      {interval.mode === 'cloud'
                        ? 'Temps Cloud'
                        : 'This instance'}
                    </p>
                    <p className="text-xs text-muted-foreground">
                      {interval.message}
                    </p>
                  </div>
                  <p className="shrink-0 text-xs text-muted-foreground">
                    {new Date(interval.effective_from).toLocaleString()} —{' '}
                    {interval.effective_to
                      ? new Date(interval.effective_to).toLocaleString()
                      : `now (${formatDistanceToNow(new Date(interval.effective_from), { addSuffix: true })})`}
                  </p>
                </div>
              ))}
            </div>
          </CardContent>
        </Card>
      )}
    </div>
  )
}
