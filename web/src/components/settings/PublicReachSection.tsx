// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertTriangle, CheckCircle2, CircleHelp, Loader2 } from 'lucide-react'
import { useRef } from 'react'
import { useForm } from 'react-hook-form'
import { toast } from 'sonner'
import { Button, Field } from '@temps-sdk/ds'
import type { PortReach, PublicReachStatus } from '@/api/client'
import {
  getPublicReachOptions,
  getPublicReachQueryKey,
  measurePublicReachMutation,
  setPublicReachObserverMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Input } from '@/components/ui/input'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { problemDetail } from '@/lib/api-problem'
import { httpStatusOf } from '@/lib/http-error-status'
import { isForbiddenRead } from '@/lib/read-failure'
import { ROUTE_FAILURE_IGNORE } from '@/lib/route-query-failures'
import {
  measurementVerdict,
  observerBody,
  observerUrlSchema,
  portHeadline,
  type ObserverUrlForm,
} from './public-reach'

function PortIcon({ state }: { state: PortReach['state'] }) {
  if (state === 'reachable')
    return (
      <CheckCircle2
        className="mt-0.5 size-4 shrink-0 text-emerald-600"
        aria-hidden
      />
    )
  if (state === 'not_reachable')
    return (
      <AlertTriangle
        className="mt-0.5 size-4 shrink-0 text-amber-600"
        aria-hidden
      />
    )
  return (
    <CircleHelp
      className="mt-0.5 size-4 shrink-0 text-muted-foreground"
      aria-hidden
    />
  )
}

function Measurement({ status }: { status: PublicReachStatus }) {
  const last = status.last_measurement
  if (!last) {
    return (
      <p className="text-sm text-muted-foreground">
        Not measured since this server started.
      </p>
    )
  }
  return (
    <div className="space-y-2">
      {!last.measured && last.reason && (
        <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
          {last.reason}
        </p>
      )}
      <ul className="space-y-2">
        {last.ports.map((port) => (
          <li key={port.port} className="flex items-start gap-1.5 text-sm">
            <PortIcon state={port.state} />
            <span className="[overflow-wrap:anywhere]">
              <span className="font-medium">
                {portHeadline(port.port, port.state)}
              </span>
              {last.measured && (
                <span className="text-muted-foreground"> · {port.detail}</span>
              )}
            </span>
          </li>
        ))}
      </ul>
      <p className="text-xs text-muted-foreground">
        Measured <TimeAgo date={last.measured_at} />
      </p>
    </div>
  )
}

function ObserverForm({ status }: { status: PublicReachStatus }) {
  const queryClient = useQueryClient()
  const form = useForm<ObserverUrlForm>({
    resolver: zodResolver(observerUrlSchema),
    values: { observer_url: status.observer_url ?? '' },
    // Follows the saved observer without overwriting an unsaved edit.
    resetOptions: { keepDirtyValues: true },
  })
  // `keepDirtyValues` keeps only the fields it sees as dirty, and sees them
  // only through this subscription. Save follows `isDirty`, which compares
  // with the saved value (a `values` reset leaves `dirtyFields` as it was).
  const { dirtyFields, isDirty } = form.formState
  void dirtyFields
  // Set by any edit made after Save was pressed. Tracked apart from the dirty
  // state: changing the field back to the old observer while saving another
  // is an edit, yet it matches the old value and is not dirty.
  const editedDuringSave = useRef(false)
  // From the press of Save until the save settles; validation runs first, so
  // `save.isPending` starts later than the user can type.
  const saving = useRef(false)
  const save = useMutation({
    ...setPublicReachObserverMutation(),
    onSuccess: async (next) => {
      const queryKey = getPublicReachQueryKey()
      // A status read that started before the save would otherwise land
      // after it and put the previous observer back.
      await queryClient.cancelQueries({ queryKey })
      queryClient.setQueryData(queryKey, next)
      // What was typed while the save ran is newer than what was sent: keep
      // it, as an edit of the saved observer.
      const typed = form.getValues('observer_url')
      form.reset({ observer_url: next.observer_url ?? '' })
      if (editedDuringSave.current) {
        form.setValue('observer_url', typed, { shouldDirty: true })
      }
      void queryClient.invalidateQueries({ queryKey })
      toast.success(
        next.observer_url
          ? 'Reachability observer saved'
          : 'Reachability observer removed'
      )
    },
    onError: (error) =>
      toast.error(problemDetail(error, 'Could not save the observer')),
    onSettled: () => {
      saving.current = false
    },
  })
  return (
    <form
      onSubmit={(event) => {
        saving.current = true
        editedDuringSave.current = false
        return form.handleSubmit(
          (values) => save.mutate({ body: observerBody(values) }),
          () => {
            saving.current = false
          }
        )(event)
      }}
      className="space-y-2"
    >
      <div className="flex flex-col gap-2 sm:flex-row sm:items-start">
        <div className="min-w-0 flex-1">
          <Field
            label="Observer URL"
            optional
            error={form.formState.errors.observer_url?.message}
          >
            {(fieldProps) => (
              <Input
                {...fieldProps}
                type="url"
                placeholder="https://observer.example.com"
                {...form.register('observer_url', {
                  // A save error describes what was sent, not the edit.
                  onChange: () => {
                    if (saving.current) editedDuringSave.current = true
                    if (save.isError) save.reset()
                  },
                })}
              />
            )}
          </Field>
        </div>
        <Button
          type="submit"
          variant="outline"
          className="sm:mt-6"
          disabled={save.isPending || !isDirty}
        >
          {save.isPending && <Loader2 className="size-4 animate-spin" />}
          Save
        </Button>
      </div>
      {save.isError && (
        <p
          role="alert"
          className="text-sm text-destructive [overflow-wrap:anywhere]"
        >
          {problemDetail(save.error, 'Could not save the observer')}
        </p>
      )}
    </form>
  )
}

/**
 * Whether the internet reaches this server on ports 80 and 443, measured by
 * a reachability observer that connects back. Without an observer it says
 * what is missing and takes the URL inline.
 */
export function PublicReachSection() {
  const queryClient = useQueryClient()
  const {
    data: status,
    isPending,
    error,
    refetch,
    isFetching,
  } = useQuery({
    ...getPublicReachOptions(),
    retry: false,
    meta: { routeFailure: ROUTE_FAILURE_IGNORE },
  })
  const measure = useMutation({
    ...measurePublicReachMutation(),
    onSuccess: (measurement) => {
      void queryClient.invalidateQueries({ queryKey: getPublicReachQueryKey() })
      switch (measurementVerdict(measurement)) {
        case 'unmeasured':
          toast.warning('Reachability could not be measured', {
            description: measurement.reason ?? undefined,
          })
          break
        case 'reachable':
          toast.success('The internet reaches ports 80 and 443')
          break
        case 'not_reachable':
          toast.warning('Not every port is reachable')
          break
        case 'incomplete':
          toast.warning('The measurement is incomplete', {
            description: 'At least one port could not be measured.',
          })
          break
      }
    },
    onError: (failure) =>
      toast.error(problemDetail(failure, 'Could not measure reachability')),
  })

  return (
    <section
      id="public-reach"
      aria-labelledby="public-reach-heading"
      className="grid min-w-0 scroll-mt-24 gap-5 md:grid-cols-[minmax(0,1fr)_minmax(0,2fr)] md:gap-10"
    >
      <h2 id="public-reach-heading" className="text-base font-semibold">
        Public reachability
      </h2>
      <div className="min-w-0 space-y-4">
        <PublicReachBody
          status={status}
          isPending={isPending}
          error={error}
          retrying={isFetching}
          onRetry={() => void refetch()}
        />
        {status && (
          <>
            {status.configured && <Measurement status={status} />}
            <div className="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                onClick={() => measure.mutate({})}
                disabled={!status.configured || measure.isPending}
                title={
                  status.configured
                    ? 'Ask the observer to connect back on ports 80 and 443'
                    : (status.reason ?? undefined)
                }
              >
                {measure.isPending && (
                  <Loader2 className="size-4 animate-spin" />
                )}
                Measure now
              </Button>
            </div>
            <ObserverForm status={status} />
          </>
        )}
      </div>
    </section>
  )
}

function PublicReachBody({
  status,
  isPending,
  error,
  retrying,
  onRetry,
}: {
  status: PublicReachStatus | undefined
  isPending: boolean
  error: unknown
  retrying: boolean
  onRetry: () => void
}) {
  if (isPending) return <Skeleton className="h-16 w-full" />
  if (status && error) {
    // A refresh failed: keep the last result and the form, and say so.
    return (
      <>
        <ReadFailure
          resource="Public reachability"
          error={error}
          cached
          onRetry={isForbiddenRead(error) ? undefined : onRetry}
          retrying={retrying}
        />
        <StatusNotice status={status} />
      </>
    )
  }
  return (
    <StatusNotice
      status={status}
      error={error}
      onRetry={onRetry}
      retrying={retrying}
    />
  )
}

function StatusNotice({
  status,
  error,
  onRetry,
  retrying = false,
}: {
  status: PublicReachStatus | undefined
  error?: unknown
  onRetry?: () => void
  retrying?: boolean
}) {
  if (!status) {
    // An older server has no such route.
    if (!error || httpStatusOf(error) === 404) return null
    return (
      <ReadFailure
        resource="Public reachability"
        error={error}
        onRetry={isForbiddenRead(error) ? undefined : onRetry}
        retrying={retrying}
      />
    )
  }
  if (status.configured) return null
  return (
    <Alert>
      <CircleHelp className="h-4 w-4" />
      <AlertTitle>
        {status.observer_url
          ? 'Reachability cannot be measured here'
          : 'No reachability observer is configured'}
      </AlertTitle>
      <AlertDescription>
        <p className="[overflow-wrap:anywhere]">
          {status.observer_url
            ? status.reason
            : 'An observer connects back to this server on ports 80 and 443 and tells you which ones visitors and Let’s Encrypt can reach, for example “port 80 reachable, port 443 refused”. Add its URL below.'}
        </p>
      </AlertDescription>
    </Alert>
  )
}
