// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { MonitorResponse } from '@/api/client'
import { listMonitorsQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { updateMonitorFailureThreshold } from '@/api/monitors'
import { Button } from '@/components/ui/button'
import {
  Form,
  FormControl,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { useSavedFormValues } from '@/hooks/useSavedFormValues'
import { monitorSaveStarted, showSavedMonitor } from '@/lib/saved-monitor'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useForm } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'

export const MAX_FAILURE_THRESHOLD = 10

const schema = z.object({
  failure_threshold: z.coerce
    .number({ message: 'Enter a whole number from 1 to 10.' })
    .int('Enter a whole number from 1 to 10.')
    .min(1, 'Enter a whole number from 1 to 10.')
    .max(MAX_FAILURE_THRESHOLD, 'Enter a whole number from 1 to 10.'),
})

type Values = z.infer<typeof schema>

/** How many failed checks in a row open an outage for a monitor. */
export function MonitorFailureThresholdForm({
  monitor,
}: {
  monitor: MonitorResponse
}) {
  const queryClient = useQueryClient()
  const form = useForm<z.input<typeof schema>, unknown, Values>({
    resolver: zodResolver(schema),
    defaultValues: { failure_threshold: monitor.failure_threshold ?? 1 },
  })
  useSavedFormValues(form, {
    failure_threshold: monitor.failure_threshold ?? 1,
  })
  const mutation = useMutation({
    mutationFn: (values: Values) =>
      updateMonitorFailureThreshold(monitor, values.failure_threshold),
    onMutate: () => monitorSaveStarted(queryClient),
    onSuccess: async (updated, _values, started) => {
      // A server older than this setting ignores it and answers without the field.
      if (updated.failure_threshold == null) {
        form.setError('root', {
          message:
            'This Temps server does not support failure thresholds, so nothing was saved. Upgrade the server to use this setting.',
        })
        return
      }
      const shown = await showSavedMonitor(
        queryClient,
        updated,
        ['failure_threshold'],
        started
      )
      void queryClient.invalidateQueries({
        queryKey: listMonitorsQueryKey({
          path: { project_id: monitor.project_id },
        }),
      })
      form.reset({ failure_threshold: shown.failure_threshold })
      toast.success('Failure threshold updated')
    },
    onError: () => {
      form.setError('root', {
        message:
          'Could not save the failure threshold. Check your permissions and try again.',
      })
    },
  })

  return (
    <Form {...form}>
      <form
        noValidate
        className="max-w-xl space-y-3"
        onSubmit={form.handleSubmit((values) => mutation.mutate(values))}
      >
        <FormField
          control={form.control}
          name="failure_threshold"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Failed checks before an outage</FormLabel>
              <FormControl>
                <Input
                  {...field}
                  value={String(field.value ?? '')}
                  type="number"
                  inputMode="numeric"
                  min={1}
                  max={MAX_FAILURE_THRESHOLD}
                  step={1}
                  className="w-24"
                  disabled={mutation.isPending}
                />
              </FormControl>
              <FormMessage />
            </FormItem>
          )}
        />
        <p className="text-xs text-muted-foreground">
          1 alerts on the first failed check. With 3, a single network error is
          ignored and an outage opens after three failures in a row.
        </p>
        {form.formState.errors.root && (
          <p role="alert" className="text-sm text-destructive">
            {form.formState.errors.root.message}
          </p>
        )}
        <Button
          type="submit"
          size="sm"
          disabled={mutation.isPending || !form.formState.isDirty}
        >
          {mutation.isPending ? 'Saving…' : 'Save threshold'}
        </Button>
      </form>
    </Form>
  )
}
