// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect, useState } from 'react'
import { Link } from 'react-router'
import { zodResolver } from '@hookform/resolvers/zod'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import {
  getDsnForwardingOptions,
  getDsnForwardingQueryKey,
  getErrorAutoResolveOptions,
  getErrorAutoResolveQueryKey,
  getErrorIssueTemplateOptions,
  getErrorIssueTemplateQueryKey,
  getPerformanceThresholdsOptions,
  getPerformanceThresholdsQueryKey,
  listDsnsOptions,
  listForwardingStatusQueryKey,
  updateDsnForwardingMutation,
  updateErrorAutoResolveMutation,
  updateErrorIssueTemplateMutation,
  updatePerformanceThresholdsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  AutoResolveResponse,
  DsnForwardingResponse,
  ErrorIssueTemplateResponse,
  PerformanceThresholdsResponse,
  ProjectDsnResponse,
} from '@/api/client/types.gen'
import { Field, SaveRow } from '@temps-sdk/ds'
import { PageHeader } from '@/components/layout/PageContainer'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ConfirmDialog } from '@/components/ui/confirm-dialog'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { useDebounce } from '@/hooks/useDebounce'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { cn } from '@/lib/utils'
import { TimeAgo } from '../utils/TimeAgo'
import { readFailureServerDetail } from '@/lib/read-failure'
import { queryKeyPrefix } from '@/lib/refresh'
import {
  autoResolveBody,
  autoResolveFormSchema,
  describeForwarding,
  errorTime,
  formatQuietPeriod,
  forwardingCounts,
  forwardingFormSchema,
  issueTemplateBody,
  issueTemplateFormSchema,
  issueTemplateFormValues,
  thresholdsFormSchema,
  type AutoResolveFormData,
  type ForwardingFormData,
  type IssueTemplateFormData,
  type ThresholdsFormData,
} from './automation-settings'
import { NEXT_PASS_NOTE } from './auto-resolve'

const DEFAULT_AUTO_RESOLVE_HOURS = 168

function LoadFailure({
  error,
  what,
  onRetry,
}: {
  error: unknown
  what: string
  onRetry: () => void
}) {
  return (
    <Alert variant="destructive">
      <AlertDescription className="space-y-2">
        <p>
          {readFailureServerDetail(error) ?? `${what} could not be loaded.`}
        </p>
        <Button type="button" size="sm" variant="outline" onClick={onRetry}>
          Retry
        </Button>
      </AlertDescription>
    </Alert>
  )
}

function FormSkeleton() {
  return (
    <div className="space-y-3">
      <Skeleton className="h-4 w-48" />
      <Skeleton className="h-9 w-full sm:w-64" />
    </div>
  )
}

/** Resolve issues that have been quiet for a while, with a preview count. */
export function AutoResolveForm({
  projectId,
  saved,
}: {
  projectId: number
  saved: AutoResolveResponse
}) {
  const queryClient = useQueryClient()
  const form = useForm<AutoResolveFormData>({
    resolver: zodResolver(
      autoResolveFormSchema(saved.min_hours, saved.max_hours)
    ),
    defaultValues: {
      enabled: saved.after_hours != null,
      after_hours: saved.after_hours ?? DEFAULT_AUTO_RESOLVE_HOURS,
    },
  })
  const { reset } = form
  const { isDirty, errors } = form.formState
  useEffect(() => {
    if (!isDirty) {
      reset({
        enabled: saved.after_hours != null,
        after_hours: saved.after_hours ?? DEFAULT_AUTO_RESOLVE_HOURS,
      })
    }
  }, [reset, isDirty, saved.after_hours])

  const enabled = useWatch({ control: form.control, name: 'enabled' })
  const hours = useWatch({ control: form.control, name: 'after_hours' })
  const previewHours = useDebounce(
    enabled &&
      Number.isInteger(hours) &&
      hours >= saved.min_hours &&
      hours <= saved.max_hours
      ? hours
      : null,
    400
  )
  const preview = useQuery({
    ...getErrorAutoResolveOptions({
      path: { project_id: projectId },
      query: { preview_hours: previewHours },
    }),
    enabled: previewHours != null,
  })

  const save = useMutation({
    ...updateErrorAutoResolveMutation(),
    meta: { errorTitle: 'Failed to change auto-resolve' },
    onSuccess: (next) => {
      // The saved value first: `reset` clears `isDirty`, and the effect
      // above would otherwise refill the form from the value read before.
      queryClient.setQueryData(
        getErrorAutoResolveOptions({ path: { project_id: projectId } })
          .queryKey,
        next
      )
      reset({
        enabled: next.after_hours != null,
        after_hours: next.after_hours ?? DEFAULT_AUTO_RESOLVE_HOURS,
      })
      toast.success(
        next.after_hours != null
          ? `Issues now resolve after ${formatQuietPeriod(next.after_hours)} without events`
          : 'Auto-resolve turned off',
        next.after_hours != null ? { description: NEXT_PASS_NOTE } : undefined
      )
      void queryClient.invalidateQueries({
        queryKey: getErrorAutoResolveQueryKey({
          path: { project_id: projectId },
        }),
      })
    },
  })

  let hint: string | undefined
  if (previewHours != null && preview.data) {
    const n = preview.data.would_resolve
    hint = `${n.toLocaleString()} open ${n === 1 ? 'issue' : 'issues'} would resolve now.`
  } else if (previewHours != null && preview.isFetching) {
    hint = 'Counting the issues this would resolve…'
  }

  return (
    <form
      noValidate
      className="space-y-4"
      onSubmit={form.handleSubmit((value) =>
        save.mutate({
          path: { project_id: projectId },
          body: { after_hours: autoResolveBody(value) },
        })
      )}
    >
      <Controller
        control={form.control}
        name="enabled"
        render={({ field }) => (
          <label className="flex items-center gap-3 text-sm">
            <Switch
              checked={field.value}
              onCheckedChange={field.onChange}
              disabled={save.isPending}
              aria-label="Resolve quiet issues automatically"
            />
            Resolve issues with no new events
          </label>
        )}
      />
      {enabled && (
        <Field
          label="After (hours)"
          description={`From ${saved.min_hours} to ${saved.max_hours}. An issue that gets a new event later reopens as a regression.`}
          error={errors.after_hours?.message}
        >
          {(props) => (
            <Input
              {...props}
              type="number"
              inputMode="numeric"
              min={saved.min_hours}
              max={saved.max_hours}
              className="w-full sm:w-40"
              disabled={save.isPending}
              {...form.register('after_hours', { valueAsNumber: true })}
            />
          )}
        </Field>
      )}
      {save.isError && (
        <p className="text-xs text-destructive">
          {readFailureServerDetail(save.error) ??
            'The server did not confirm the change.'}
        </p>
      )}
      <SaveRow dirty={isDirty} saving={save.isPending} hint={hint} />
    </form>
  )
}

/** Title prefix, labels and footer for issues opened in the repository. */
export function IssueTemplateForm({
  projectId,
  saved,
}: {
  projectId: number
  saved: ErrorIssueTemplateResponse
}) {
  const queryClient = useQueryClient()
  const form = useForm<IssueTemplateFormData>({
    resolver: zodResolver(issueTemplateFormSchema(saved)),
    defaultValues: issueTemplateFormValues(saved),
  })
  const { reset } = form
  const { isDirty, errors } = form.formState
  useEffect(() => {
    if (!isDirty) reset(issueTemplateFormValues(saved))
  }, [reset, isDirty, saved])
  const save = useMutation({
    ...updateErrorIssueTemplateMutation(),
    meta: { errorTitle: 'Failed to save the issue template' },
    onSuccess: (next) => {
      reset(issueTemplateFormValues(next))
      toast.success('Issue template saved')
      const key = getErrorIssueTemplateQueryKey({
        path: { project_id: projectId },
      })
      queryClient.setQueryData(key, next)
      void queryClient.invalidateQueries({ queryKey: key })
    },
  })
  return (
    <form
      noValidate
      className="space-y-4"
      onSubmit={form.handleSubmit((value) =>
        save.mutate({
          path: { project_id: projectId },
          body: issueTemplateBody(value),
        })
      )}
    >
      <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
        <Field
          label="Title prefix"
          optional
          description="For example [errors]"
          error={errors.title_prefix?.message}
        >
          {(props) => (
            <Input
              {...props}
              disabled={save.isPending}
              {...form.register('title_prefix')}
            />
          )}
        </Field>
        <Field
          label="Labels"
          optional
          description={`Comma separated, up to ${saved.max_labels}`}
          error={errors.labels?.message}
        >
          {(props) => (
            <Input
              {...props}
              placeholder="bug, from-temps"
              disabled={save.isPending}
              {...form.register('labels')}
            />
          )}
        </Field>
      </div>
      <Field
        label="Body footer"
        optional
        description="Added under the error details, e.g. who to ping"
        error={errors.body_footer?.message}
      >
        {(props) => (
          <Textarea
            {...props}
            rows={3}
            disabled={save.isPending}
            {...form.register('body_footer')}
          />
        )}
      </Field>
      {save.isError && (
        <p className="text-xs text-destructive">
          {readFailureServerDetail(save.error) ??
            'The server did not confirm the change.'}
        </p>
      )}
      <SaveRow dirty={isDirty} saving={save.isPending} />
    </form>
  )
}

/** When repeated queries in one trace become an N+1 issue. */
export function ThresholdsForm({
  projectId,
  saved,
}: {
  projectId: number
  saved: PerformanceThresholdsResponse
}) {
  const queryClient = useQueryClient()
  const values = (t: PerformanceThresholdsResponse): ThresholdsFormData => ({
    n_plus_one_min_repeats: t.n_plus_one_min_repeats,
    n_plus_one_min_total_ms: t.n_plus_one_min_total_ms,
  })
  const form = useForm<ThresholdsFormData>({
    resolver: zodResolver(thresholdsFormSchema(saved)),
    defaultValues: values(saved),
  })
  const { reset } = form
  const { isDirty, errors } = form.formState
  useEffect(() => {
    if (!isDirty) {
      reset({
        n_plus_one_min_repeats: saved.n_plus_one_min_repeats,
        n_plus_one_min_total_ms: saved.n_plus_one_min_total_ms,
      })
    }
  }, [
    reset,
    isDirty,
    saved.n_plus_one_min_repeats,
    saved.n_plus_one_min_total_ms,
  ])
  const save = useMutation({
    ...updatePerformanceThresholdsMutation(),
    meta: { errorTitle: 'Failed to change the N+1 thresholds' },
    onSuccess: (next) => {
      reset(values(next))
      toast.success('N+1 thresholds saved')
      const key = getPerformanceThresholdsQueryKey({
        path: { project_id: projectId },
      })
      queryClient.setQueryData(key, next)
      void queryClient.invalidateQueries({ queryKey: key })
    },
  })
  const isDefault =
    saved.n_plus_one_min_repeats === saved.default_min_repeats &&
    saved.n_plus_one_min_total_ms === saved.default_min_total_ms
  return (
    <form
      noValidate
      className="space-y-4"
      onSubmit={form.handleSubmit((body) =>
        save.mutate({ path: { project_id: projectId }, body })
      )}
    >
      <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
        <Field
          label="Repeated queries"
          description={`At least this many in one trace; default ${saved.default_min_repeats}`}
          error={errors.n_plus_one_min_repeats?.message}
        >
          {(props) => (
            <Input
              {...props}
              type="number"
              inputMode="numeric"
              min={saved.min_repeats}
              max={saved.max_repeats}
              disabled={save.isPending}
              {...form.register('n_plus_one_min_repeats', {
                valueAsNumber: true,
              })}
            />
          )}
        </Field>
        <Field
          label="Total time (ms)"
          description={`Taking at least this long together; default ${saved.default_min_total_ms} ms`}
          error={errors.n_plus_one_min_total_ms?.message}
        >
          {(props) => (
            <Input
              {...props}
              type="number"
              inputMode="numeric"
              min={0}
              max={saved.max_total_ms}
              disabled={save.isPending}
              {...form.register('n_plus_one_min_total_ms', {
                valueAsNumber: true,
              })}
            />
          )}
        </Field>
      </div>
      {save.isError && (
        <p className="text-xs text-destructive">
          {readFailureServerDetail(save.error) ??
            'The server did not confirm the change.'}
        </p>
      )}
      {!isDefault && (
        <div>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={save.isPending}
            title="Use the built-in thresholds"
            onClick={() =>
              form.reset(
                {
                  n_plus_one_min_repeats: saved.default_min_repeats,
                  n_plus_one_min_total_ms: saved.default_min_total_ms,
                },
                { keepDefaultValues: true }
              )
            }
          >
            Use defaults
          </Button>
        </div>
      )}
      <SaveRow dirty={isDirty} saving={save.isPending} />
    </form>
  )
}

const FORWARDING_TONE = {
  off: 'secondary',
  ok: 'default',
  pending: 'outline',
  error: 'destructive',
} as const

/** One DSN's forwarding to another Sentry-compatible tracker. */
export function DsnForwardingRow({
  projectId,
  dsn,
}: {
  projectId: number
  dsn: ProjectDsnResponse
}) {
  const queryClient = useQueryClient()
  const key = getDsnForwardingQueryKey({
    path: { project_id: projectId, dsn_id: dsn.id },
  })
  const forwarding = useQuery(
    getDsnForwardingOptions({
      path: { project_id: projectId, dsn_id: dsn.id },
    })
  )
  const form = useForm<ForwardingFormData>({
    resolver: zodResolver(forwardingFormSchema),
    defaultValues: { forward_dsn: '' },
  })
  const { isDirty, errors } = form.formState
  const save = useMutation({
    ...updateDsnForwardingMutation(),
    meta: { errorTitle: `Failed to change forwarding for ${dsn.name}` },
    onSuccess: (next) => {
      form.reset({ forward_dsn: '' })
      toast.success(
        next.enabled
          ? `${dsn.name} now also sends to ${next.target_host ?? 'the other tracker'}`
          : `${dsn.name} stopped forwarding`
      )
      queryClient.setQueryData(key, next)
      void queryClient.invalidateQueries({ queryKey: key })
      // The server-wide forwarding list on the ingest status page.
      void queryClient.invalidateQueries({
        queryKey: queryKeyPrefix(listForwardingStatusQueryKey),
      })
    },
  })
  const [confirmStop, setConfirmStop] = useState(false)
  const admin = useIsInstanceAdmin()
  const data = forwarding.data
  const status = data ? describeForwarding(data) : null
  const stop = () =>
    save.mutate({
      path: { project_id: projectId, dsn_id: dsn.id },
      body: { forward_dsn: null },
    })
  return (
    <div className="space-y-2 border-t pt-4 first:border-t-0 first:pt-0">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-medium text-sm">{dsn.name}</span>
        {forwarding.isPending && <Skeleton className="h-5 w-40" />}
        {status && (
          <Badge
            variant={FORWARDING_TONE[status.tone]}
            className="max-w-full [overflow-wrap:anywhere] whitespace-normal"
          >
            {status.text}
          </Badge>
        )}
        {data?.target && (
          <code className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
            {data.target}
          </code>
        )}
      </div>
      {data?.enabled && (
        <ForwardingFacts
          forwarding={data}
          failing={status?.tone === 'error'}
          readAt={forwarding.dataUpdatedAt}
          admin={admin}
        />
      )}
      {forwarding.isError && (
        <LoadFailure
          error={forwarding.error}
          what="Forwarding status"
          onRetry={() => void forwarding.refetch()}
        />
      )}
      <form
        noValidate
        className="flex flex-col gap-2 sm:flex-row sm:items-start"
        onSubmit={form.handleSubmit(({ forward_dsn }) =>
          save.mutate({
            path: { project_id: projectId, dsn_id: dsn.id },
            body: { forward_dsn: forward_dsn || null },
          })
        )}
      >
        <div className="flex-1 space-y-1">
          <Input
            aria-label={`DSN to forward ${dsn.name} events to`}
            placeholder="https://<key>@<host>/<project id>"
            autoComplete="off"
            aria-invalid={errors.forward_dsn ? true : undefined}
            disabled={save.isPending}
            {...form.register('forward_dsn')}
          />
          {errors.forward_dsn && (
            <p className="text-xs text-destructive">
              {errors.forward_dsn.message}
            </p>
          )}
          {data?.enabled && isDirty && (
            <p className="text-xs text-muted-foreground">
              Replacing the target starts these counts again.
            </p>
          )}
          {save.isError && (
            <p className="text-xs text-destructive">
              {readFailureServerDetail(save.error) ??
                'The server did not confirm the change.'}
            </p>
          )}
        </div>
        <Button type="submit" size="sm" disabled={!isDirty || save.isPending}>
          {data?.enabled ? 'Replace' : 'Forward'}
        </Button>
        {data?.enabled && (
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={save.isPending}
            onClick={() => setConfirmStop(true)}
          >
            Stop
          </Button>
        )}
      </form>
      <ConfirmDialog
        open={confirmStop}
        onOpenChange={setConfirmStop}
        title="Stop forwarding?"
        description={`Events stop reaching ${data?.target_host ?? 'the other tracker'}. To resume, paste the DSN again.`}
        confirmLabel="Stop"
        onConfirm={() => {
          setConfirmStop(false)
          stop()
        }}
      />
    </div>
  )
}

/**
 * What a forwarding DSN has done since its counts began: always the counts,
 * then the last error, and whether replays go too.
 */
export function ForwardingFacts({
  forwarding,
  failing,
  readAt,
  admin,
}: {
  forwarding: DsnForwardingResponse
  failing: boolean
  /** When the status was read, for "today" in the error time. */
  readAt: number
  admin: boolean
}) {
  return (
    <div className="space-y-1 text-xs">
      <p className="tabular-nums">
        {forwardingCounts(forwarding)}
        {forwarding.last_success_at && (
          <>
            {' · last sent '}
            <TimeAgo date={forwarding.last_success_at} />
          </>
        )}
      </p>
      <p className="text-muted-foreground">
        Counted since {new Date(forwarding.stats_since).toLocaleString()}
        {admin && (
          <>
            {' · '}
            <Link className="underline" to="/settings/error-ingest">
              Server status
            </Link>
          </>
        )}
      </p>
      {forwarding.last_error && forwarding.last_error_at && (
        <p
          className={cn(
            '[overflow-wrap:anywhere]',
            failing ? 'text-destructive' : 'text-muted-foreground'
          )}
        >
          Last error {errorTime(forwarding.last_error_at, new Date(readAt))}:{' '}
          {forwarding.last_error}
        </p>
      )}
      {!forwarding.replay_forwarded && (
        <p className="text-muted-foreground">
          Session replays are not forwarded: this service tracks visitors
          without cookies.
        </p>
      )}
    </div>
  )
}

function DsnForwardingList({
  projectId,
  projectSlug,
}: {
  projectId: number
  projectSlug: string | undefined
}) {
  const dsns = useQuery(listDsnsOptions({ path: { project_id: projectId } }))
  if (dsns.isPending) return <FormSkeleton />
  if (dsns.isError) {
    return (
      <LoadFailure
        error={dsns.error}
        what="DSNs"
        onRetry={() => void dsns.refetch()}
      />
    )
  }
  const active = dsns.data.filter((d) => d.is_active)
  if (active.length === 0) {
    return (
      <p className="text-sm text-muted-foreground">
        No DSN yet. Create one in Setup, then forward its events here.{' '}
        <Link
          className="underline"
          to={`/projects/${projectSlug}/errors/setup`}
        >
          Open setup
        </Link>
      </p>
    )
  }
  return (
    <div className="space-y-4">
      {active.map((dsn) => (
        <DsnForwardingRow key={dsn.id} projectId={projectId} dsn={dsn} />
      ))}
    </div>
  )
}

/**
 * Settings that act on issues without anyone clicking: auto-resolve, issues
 * opened by alert rules, N+1 detection and forwarding to another tracker.
 */
export function ErrorAutomationSettings({
  projectId,
  projectSlug,
}: {
  projectId: number
  projectSlug?: string
}) {
  const path = { project_id: projectId }
  const autoResolve = useQuery(getErrorAutoResolveOptions({ path }))
  const template = useQuery(getErrorIssueTemplateOptions({ path }))
  const thresholds = useQuery(getPerformanceThresholdsOptions({ path }))
  return (
    <div className="space-y-4">
      <PageHeader title="Automation" />
      <Card id="setting-error-auto-resolve">
        <CardHeader>
          <CardTitle className="text-base">Auto-resolve</CardTitle>
        </CardHeader>
        <CardContent>
          {autoResolve.isPending && <FormSkeleton />}
          {autoResolve.isError && (
            <LoadFailure
              error={autoResolve.error}
              what="Auto-resolve"
              onRetry={() => void autoResolve.refetch()}
            />
          )}
          {autoResolve.data && (
            <AutoResolveForm
              key={projectId}
              projectId={projectId}
              saved={autoResolve.data}
            />
          )}
        </CardContent>
      </Card>
      <Card id="setting-error-issue-template">
        <CardHeader>
          <CardTitle className="text-base">Issue template</CardTitle>
        </CardHeader>
        <CardContent>
          {template.isPending && <FormSkeleton />}
          {template.isError && (
            <LoadFailure
              error={template.error}
              what="The issue template"
              onRetry={() => void template.refetch()}
            />
          )}
          {template.data && (
            <IssueTemplateForm
              key={projectId}
              projectId={projectId}
              saved={template.data}
            />
          )}
        </CardContent>
      </Card>
      <Card id="setting-error-n-plus-one">
        <CardHeader>
          <CardTitle className="text-base">N+1 queries</CardTitle>
        </CardHeader>
        <CardContent>
          {thresholds.isPending && <FormSkeleton />}
          {thresholds.isError && (
            <LoadFailure
              error={thresholds.error}
              what="N+1 thresholds"
              onRetry={() => void thresholds.refetch()}
            />
          )}
          {thresholds.data && (
            <ThresholdsForm
              key={projectId}
              projectId={projectId}
              saved={thresholds.data}
            />
          )}
        </CardContent>
      </Card>
      <Card id="setting-error-forwarding">
        <CardHeader>
          <CardTitle className="text-base">
            Forward to another tracker
          </CardTitle>
        </CardHeader>
        <CardContent>
          <DsnForwardingList projectId={projectId} projectSlug={projectSlug} />
        </CardContent>
      </Card>
    </div>
  )
}
