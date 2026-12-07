// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Controller, useForm } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { Link } from 'react-router'
import { Field, Settings, notify } from '@temps-sdk/ds'
import {
  getExperimentSafetySettingsOptions,
  getExperimentSafetySettingsQueryKey,
  updateExperimentSafetySettingsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ExperimentSafetySettings as SafetySettings,
  ProjectResponse,
} from '@/api/client/types.gen'
import {
  MIN_VISITORS_PER_VARIANT,
  safetySchema,
  safetyValues,
  type SafetyValues,
} from './safety-settings-data'
import { Input } from '@/components/ui/input'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { useInsightsCapabilities } from '@/components/insights/useInsightsCapabilities'

function SafetyForm({
  project,
  settings,
}: {
  project: ProjectResponse
  settings: SafetySettings
}) {
  const queryClient = useQueryClient()
  const { capability } = useInsightsCapabilities(project.id)
  const latency = capability('experiment_latency_safety')
  const latencyOff = latency ? !latency.supported : false
  const form = useForm<SafetyValues>({
    resolver: zodResolver(safetySchema),
    defaultValues: safetyValues(settings),
  })
  const save = useMutation({
    ...updateExperimentSafetySettingsMutation(),
    meta: { errorTitle: 'Could not save the safety settings' },
    onSuccess: (saved) => {
      queryClient.setQueryData(
        getExperimentSafetySettingsQueryKey({
          path: { project_id: project.id },
        }),
        saved
      )
      form.reset(safetyValues(saved))
      notify.ok('Safety settings saved')
    },
  })
  const errors = form.formState.errors
  return (
    <div className="space-y-3">
      <Settings
        embedded
        title="Experiment safety"
        description={settings.is_default ? 'Using defaults.' : undefined}
        errors={{
          'Error rate limit': errors.errorPoints?.message,
          'Latency limit': errors.latencyPercent?.message,
          'Minimum visitors per variant': errors.minVisitors?.message,
        }}
        saving={save.isPending}
        dirty={form.formState.isDirty}
        saveLabel="Save settings"
        onSubmit={form.handleSubmit((values) =>
          save.mutate({
            path: { project_id: project.id },
            body: {
              auto_stop: values.autoStop,
              max_error_rate_increase: values.errorPoints / 100,
              max_p95_latency_increase: latencyOff
                ? undefined
                : values.latencyPercent / 100,
              min_exposed_per_variant: values.minVisitors,
            },
          })
        )}
      >
        <Controller
          control={form.control}
          name="autoStop"
          render={({ field }) => (
            <Field
              label="Automatic stop"
              description="On a breach, serve control everywhere and stop the experiment. When off, you are only notified."
            >
              {(props) => (
                <Switch
                  {...props}
                  checked={field.value}
                  onCheckedChange={field.onChange}
                />
              )}
            </Field>
          )}
        />
        <Field
          label="Error rate limit"
          description="Percentage points a variant's error rate may rise above control."
          error={errors.errorPoints?.message}
        >
          {(props) => (
            <Input
              type="number"
              step="0.1"
              {...props}
              {...form.register('errorPoints', { valueAsNumber: true })}
            />
          )}
        </Field>
        <Field
          label="Latency limit"
          description={
            latencyOff
              ? (latency?.reason ??
                'This installation cannot measure latency per variant.')
              : 'Percent a variant’s p95 latency may be slower than control.'
          }
          error={errors.latencyPercent?.message}
        >
          {(props) => (
            <Input
              type="number"
              step="1"
              disabled={latencyOff}
              {...props}
              {...form.register('latencyPercent', { valueAsNumber: true })}
            />
          )}
        </Field>
        <Field
          label="Minimum visitors per variant"
          description={`Exposed visitors each side needs before a breach is called, ${MIN_VISITORS_PER_VARIANT} or more.`}
          error={errors.minVisitors?.message}
        >
          {(props) => (
            <Input
              type="number"
              min={MIN_VISITORS_PER_VARIANT}
              {...props}
              {...form.register('minVisitors', { valueAsNumber: true })}
            />
          )}
        </Field>
      </Settings>
      <Link
        to={`/projects/${project.slug}/analytics/experiments?status=stopped`}
        className="inline-block text-sm text-primary underline-offset-4 hover:underline"
      >
        Stopped experiments
      </Link>
    </div>
  )
}

/** `analytics/settings/experiment-safety` */
export function ExperimentSafetySettings({
  project,
}: {
  project: ProjectResponse
}) {
  const settings = useQuery(
    getExperimentSafetySettingsOptions({ path: { project_id: project.id } })
  )
  if (settings.error)
    return (
      <ReadFailure
        resource="Experiment safety"
        error={settings.error}
        onRetry={() => void settings.refetch()}
        retrying={settings.isFetching}
      />
    )
  if (!settings.data)
    return (
      <div className="max-w-2xl space-y-4" aria-busy>
        <Skeleton className="h-8 w-48" />
        <Skeleton className="h-10 w-full" />
        <Skeleton className="h-10 w-full" />
      </div>
    )
  return (
    <SafetyForm
      key={settings.data.updated_at ?? 'defaults'}
      project={project}
      settings={settings.data}
    />
  )
}
