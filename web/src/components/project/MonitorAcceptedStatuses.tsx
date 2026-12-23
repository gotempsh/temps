// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { MonitorResponse } from '@/api/client'
import {
  getCurrentMonitorStatusQueryKey,
  getMonitorOptions,
  listMonitorsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { updateMonitorAcceptedStatuses } from '@/api/monitors'
import { Button } from '@/components/ui/button'
import { ChoiceList } from '@/components/ui/choice-list'
import {
  Form,
  FormControl,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import {
  ACCEPTED_PRESETS,
  acceptableCode,
  acceptedStatusesProblem,
  acceptsServerErrors,
  patternsOf,
  presetOf,
  splitAcceptedStatuses,
} from '@/lib/accepted-statuses'
import { queryKeyPrefix } from '@/lib/refresh'
import { useSavedFormValues } from '@/hooks/useSavedFormValues'
import { monitorSaveStarted, showSavedMonitor } from '@/lib/saved-monitor'
import { zodResolver } from '@hookform/resolvers/zod'
import {
  useIsFetching,
  useIsMutating,
  useMutation,
  useQueryClient,
} from '@tanstack/react-query'
import { Callout } from '@temps-sdk/ds'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'

const CHOICES = [
  {
    value: 'default' as const,
    label: 'Any response below 500 (default)',
    description: 'A redirect, a login or a 404 still means it is running.',
  },
  {
    value: 'success' as const,
    label: '2xx and 3xx',
    description: 'A 4xx counts as degraded.',
  },
  {
    value: 'only200' as const,
    label: 'Only 200',
    description: 'Anything else counts as failing, redirects included.',
  },
  {
    value: 'custom' as const,
    label: 'Custom',
    description: 'The codes, classes and ranges you list.',
  },
]

const schema = z
  .object({ preset: z.enum(ACCEPTED_PRESETS), custom: z.string() })
  .superRefine((values, ctx) => {
    if (values.preset !== 'custom') return
    const problem = acceptedStatusesProblem(
      splitAcceptedStatuses(values.custom)
    )
    if (problem)
      ctx.addIssue({ code: 'custom', path: ['custom'], message: problem })
  })

type Values = z.infer<typeof schema>

function formValues(patterns: string[]): Values {
  const preset = presetOf(patterns)
  return { preset, custom: preset === 'custom' ? patterns.join(', ') : '' }
}

/**
 * Saves a monitor's healthy status codes. The form and "Treat as healthy"
 * each replace the whole list, built from the one shown, so only one of them
 * saves at a time: `saving` is true while either does. A save answers with
 * the monitor as it is shown afterwards.
 *
 * `checking` is true while the page reads the monitor again because a late
 * answer kept the list shown over its own (`showSavedMonitor`): until that
 * read answers, the list shown may be older than one saved in another tab,
 * and a save built from it would undo that one.
 */
function useAcceptedStatusesMutation(monitor: MonitorResponse) {
  const queryClient = useQueryClient()
  const mutationKey = ['monitor-accepted-statuses', monitor.id]
  const saving = useIsMutating({ mutationKey }) > 0
  const checking =
    useIsFetching({
      queryKey: getMonitorOptions({ path: { monitor_id: monitor.id } })
        .queryKey,
      // Not a poll: only a read asked for because what is shown is in doubt.
      predicate: (query) => query.state.isInvalidated,
    }) > 0
  const mutation = useMutation({
    mutationKey,
    mutationFn: async (patterns: string[]) => {
      const started = monitorSaveStarted(queryClient)
      const updated = await updateMonitorAcceptedStatuses(monitor.id, patterns)
      return showSavedMonitor(
        queryClient,
        updated,
        ['accepted_statuses', 'next_check_at'],
        started
      )
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({
        queryKey: listMonitorsQueryKey({
          path: { project_id: monitor.project_id },
        }),
      })
      void queryClient.invalidateQueries({
        queryKey: queryKeyPrefix(getCurrentMonitorStatusQueryKey, {
          path: { monitor_id: monitor.id },
        }),
      })
    },
  })
  return { mutation, saving, checking }
}

/** Which status codes count as healthy, for an environment's monitor. */
export function MonitorAcceptedStatusesForm({
  monitor,
}: {
  monitor: MonitorResponse
}) {
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    defaultValues: formValues(monitor.accepted_statuses ?? []),
  })
  // Follows the saved list, which "Treat as healthy" changes as well.
  useSavedFormValues(form, formValues(monitor.accepted_statuses ?? []))
  const { mutation, saving, checking } = useAcceptedStatusesMutation(monitor)
  const [preset, custom] = useWatch({
    control: form.control,
    name: ['preset', 'custom'],
  })
  const acceptsErrors =
    preset === 'custom' && acceptsServerErrors(splitAcceptedStatuses(custom))

  return (
    <Form {...form}>
      <form
        className="max-w-xl space-y-3"
        onSubmit={form.handleSubmit((values) =>
          mutation.mutate(patternsOf(values.preset, values.custom), {
            onSuccess: (shown) => {
              form.reset(formValues(shown.accepted_statuses ?? []))
              toast.success('Healthy status codes updated')
            },
            onError: () =>
              form.setError('root', {
                message:
                  'Could not save the status codes. Check your permissions and try again.',
              }),
          })
        )}
      >
        <FormField
          control={form.control}
          name="preset"
          render={({ field }) => (
            <FormItem>
              <p className="text-sm font-medium">Healthy status codes</p>
              <ChoiceList
                label="Healthy status codes"
                value={field.value}
                onValueChange={field.onChange}
                choices={CHOICES}
                disabled={saving}
              />
            </FormItem>
          )}
        />
        {preset === 'custom' ? (
          <FormField
            control={form.control}
            name="custom"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Status codes</FormLabel>
                <FormControl>
                  <Input
                    {...field}
                    placeholder="200-299, 401"
                    className="font-mono"
                    disabled={saving}
                  />
                </FormControl>
                <FormMessage />
              </FormItem>
            )}
          />
        ) : null}
        {acceptsErrors ? (
          <Callout tone="warning" title="This list accepts server errors">
            The monitor stays healthy while the application answers them, so an
            outage that shows up as one of these codes is not reported.
          </Callout>
        ) : null}
        {form.formState.errors.root && (
          <p role="alert" className="text-sm text-destructive">
            {form.formState.errors.root.message}
          </p>
        )}
        <Button
          type="submit"
          size="sm"
          disabled={saving || checking || !form.formState.isDirty}
        >
          {mutation.isPending ? 'Saving…' : 'Save status codes'}
        </Button>
      </form>
    </Form>
  )
}

/**
 * "Treat as healthy", when the latest check failed only because of the code
 * the application answered with.
 */
export function TreatAsHealthy({
  monitor,
  status,
  httpStatus,
}: {
  monitor: MonitorResponse
  status: string
  httpStatus: number | null | undefined
}) {
  const { mutation, saving, checking } = useAcceptedStatusesMutation(monitor)
  const code =
    monitor.check == null
      ? acceptableCode(monitor.accepted_statuses ?? [], status, httpStatus)
      : null
  if (code === null) return null
  return (
    <Button
      variant="outline"
      size="sm"
      className="mt-2"
      disabled={saving || checking}
      title={`Adds ${code} to this monitor's healthy status codes`}
      onClick={() =>
        mutation.mutate([...(monitor.accepted_statuses ?? []), String(code)], {
          onSuccess: () =>
            toast.success(`HTTP ${code} is healthy from the next check on`),
          onError: () =>
            toast.error(
              'Could not save the status codes. Check your permissions and try again.'
            ),
        })
      }
    >
      {mutation.isPending ? 'Saving…' : `Accept HTTP ${code}`}
    </Button>
  )
}
