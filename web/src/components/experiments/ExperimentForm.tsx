// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { useMutation, useQuery } from '@tanstack/react-query'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { Link, useNavigate, useParams, useSearchParams } from 'react-router'
import { Callout, Field, FormErrors, PageHeader, notify } from '@temps-sdk/ds'
import {
  createExperimentMutation,
  getExperimentOptions,
  listAnalyticsGoalsOptions,
  listFunnelsOptions,
  startExperimentMutation,
  updateExperimentMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ExperimentResponse,
  FlagResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { ChoiceList } from '@/components/ui/choice-list'
import { Input } from '@/components/ui/input'
import { ReadFailure } from '@/components/ui/read-failure'
import { SearchableSelect } from '@/components/ui/searchable-select'
import { SegmentedControl } from '@/components/ui/segmented-control'
import { Skeleton } from '@/components/ui/skeleton'
import { Textarea } from '@/components/ui/textarea'
import { settingsSectionHref } from '@/lib/project-settings-sections'
import { problemDetail } from './problem-detail'
import { useExperimentFlags } from './use-experiment-flags'
import { useInvalidateExperiment } from './use-invalidate-experiment'
import { experimentHref } from './experiment-data'
import { CookielessExperimentsNotice } from './CookielessExperimentsNotice'
import { useInsightsCapabilities } from '@/components/insights/useInsightsCapabilities'
import {
  experimentDefaults,
  experimentFlags,
  experimentSchema,
  secondaryGoalChoices,
  toCreateRequest,
  toUpdateRequest,
  type ExperimentFormValues,
} from './experiment-form-data'

const METRIC_KINDS = [
  { value: 'goal', label: 'Goal' },
  { value: 'funnel', label: 'Funnel' },
] as const

function ExperimentFormBody({
  project,
  flags,
  experiment,
}: {
  project: ProjectResponse
  flags: FlagResponse[]
  experiment?: ExperimentResponse
}) {
  const navigate = useNavigate()
  const [params] = useSearchParams()
  const invalidate = useInvalidateExperiment(project.id)
  const [formError, setFormError] = useState<string | null>(null)
  const preset = flags.find((f) => f.key === params.get('flag'))
  const form = useForm<ExperimentFormValues>({
    resolver: zodResolver(experimentSchema),
    defaultValues: experimentDefaults(experiment, preset),
  })
  const goals = useQuery(
    listAnalyticsGoalsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    })
  )
  const funnels = useQuery(
    listFunnelsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    })
  )
  const flagKey = useWatch({ control: form.control, name: 'flagKey' })
  const metricKind = useWatch({ control: form.control, name: 'metricKind' })
  const primaryGoalId = useWatch({ control: form.control, name: 'goalId' })
  const variants = useWatch({ control: form.control, name: 'variants' })
  const exposure = useWatch({ control: form.control, name: 'exposurePercent' })
  const flag = flags.find((f) => f.key === flagKey)
  // A draft keeps its flag even once it no longer qualifies (archived, or
  // down to one variant), so the picker still names it.
  const flagOptions = flags.map((f) => ({ value: f.key, label: f.key }))
  if (experiment && !flag)
    flagOptions.unshift({
      value: experiment.flag_key,
      label: experiment.flag_key,
    })
  const flagVariants =
    flag?.variants.map((v) => v.key) ?? experiment?.variants ?? []

  const create = useMutation({
    ...createExperimentMutation(),
    meta: { errorTitle: 'Could not create the experiment' },
  })
  const update = useMutation({
    ...updateExperimentMutation(),
    meta: { errorTitle: 'Could not save the experiment' },
  })
  const start = useMutation({ ...startExperimentMutation() })
  const busy = create.isPending || update.isPending || start.isPending

  const save = async (values: ExperimentFormValues, andStart: boolean) => {
    setFormError(null)
    let saved: ExperimentResponse
    try {
      saved = experiment
        ? await update.mutateAsync({
            path: { project_id: project.id, experiment_id: experiment.id },
            body: toUpdateRequest(values, experiment),
          })
        : await create.mutateAsync({
            path: { project_id: project.id },
            body: toCreateRequest(values),
          })
    } catch (error) {
      setFormError(problemDetail(error))
      return
    }
    invalidate()
    if (andStart) {
      try {
        await start.mutateAsync({
          path: { project_id: project.id, experiment_id: saved.id },
        })
        notify.ok(`Started ${saved.name}`)
      } catch (error) {
        // The draft exists: land on it with the reason it did not start.
        void navigate(experimentHref(project.slug, saved.id), {
          state: { startError: problemDetail(error) },
        })
        return
      }
    } else {
      notify.ok(`Saved ${saved.name} as a draft`)
    }
    invalidate()
    void navigate(experimentHref(project.slug, saved.id))
  }

  const errors = form.formState.errors
  const goalOptions = (goals.data?.items ?? []).map((g) => ({
    value: String(g.id),
    label: g.name,
  }))
  const secondaryOptions = secondaryGoalChoices(
    goalOptions,
    metricKind,
    primaryGoalId
  )
  const funnelOptions = (funnels.data?.items ?? []).map((f) => ({
    value: String(f.id),
    label: f.name,
  }))
  return (
    <form
      onSubmit={form.handleSubmit((values) => save(values, true))}
      className="space-y-6"
    >
      <Field label="Name" error={errors.name?.message}>
        {(props) => (
          <Input
            {...props}
            placeholder="Checkout button copy"
            {...form.register('name')}
          />
        )}
      </Field>
      <Field label="Hypothesis" optional error={errors.hypothesis?.message}>
        {(props) => (
          <Textarea
            rows={2}
            placeholder="A shorter label gets more people to sign up."
            {...props}
            {...form.register('hypothesis')}
          />
        )}
      </Field>
      <Controller
        control={form.control}
        name="flagKey"
        render={({ field }) => (
          <Field
            label="Flag"
            description={
              experiment
                ? 'A draft keeps its flag.'
                : 'Only flags with two or more variants.'
            }
            error={errors.flagKey?.message}
          >
            {() => (
              <SearchableSelect
                label="Flag"
                value={field.value}
                disabled={!!experiment}
                onValueChange={(key) => {
                  field.onChange(key)
                  const picked = flags.find((f) => f.key === key)
                  const keys = picked?.variants.map((v) => v.key) ?? []
                  form.setValue('variants', keys)
                  form.setValue('control', keys[0] ?? '')
                }}
                options={flagOptions}
                placeholder="Pick a flag"
                searchPlaceholder="Search flags"
                emptyText="No flag matches"
              />
            )}
          </Field>
        )}
      />
      {flagVariants.length > 0 ? (
        <>
          <Controller
            control={form.control}
            name="control"
            render={({ field }) => (
              <Field label="Control variant" error={errors.control?.message}>
                {() => (
                  <ChoiceList
                    label="Control variant"
                    value={field.value}
                    onValueChange={field.onChange}
                    choices={flagVariants.map((key) => ({
                      value: key,
                      label: key,
                      description:
                        flag?.variants.find((v) => v.key === key)
                          ?.description ??
                        'The others are compared with this one.',
                    }))}
                  />
                )}
              </Field>
            )}
          />
          <Field label="Variants compared" error={errors.variants?.message}>
            {() => (
              <div className="space-y-2">
                {flagVariants.map((key) => (
                  <label key={key} className="flex items-center gap-2 text-sm">
                    <Checkbox
                      checked={variants.includes(key)}
                      onCheckedChange={(checked) =>
                        form.setValue(
                          'variants',
                          checked
                            ? [...variants, key]
                            : variants.filter((v) => v !== key),
                          { shouldValidate: form.formState.isSubmitted }
                        )
                      }
                    />
                    <span className="font-mono">{key}</span>
                  </label>
                ))}
              </div>
            )}
          </Field>
        </>
      ) : null}
      <Controller
        control={form.control}
        name="metricKind"
        render={({ field }) => (
          <Field label="Primary metric">
            {() => (
              <div className="space-y-3">
                <SegmentedControl
                  label="Primary metric"
                  value={field.value}
                  onValueChange={field.onChange}
                  options={METRIC_KINDS}
                />
                {metricKind === 'goal' ? (
                  <Controller
                    control={form.control}
                    name="goalId"
                    render={({ field: goal }) => (
                      <SearchableSelect
                        label="Goal"
                        value={goal.value}
                        onValueChange={(picked) => {
                          goal.onChange(picked)
                          // The primary goal is not also a secondary one.
                          form.setValue(
                            'secondaryGoalIds',
                            form
                              .getValues('secondaryGoalIds')
                              .filter((id) => id !== picked)
                          )
                        }}
                        options={goalOptions}
                        placeholder="Pick a goal"
                        emptyText="No goal yet. Add one under Conversions."
                      />
                    )}
                  />
                ) : (
                  <Controller
                    control={form.control}
                    name="funnelId"
                    render={({ field: funnel }) => (
                      <SearchableSelect
                        label="Funnel"
                        value={funnel.value}
                        onValueChange={funnel.onChange}
                        options={funnelOptions}
                        placeholder="Pick a funnel"
                        emptyText="No funnel yet. Add one under Funnels."
                      />
                    )}
                  />
                )}
                {errors.goalId?.message || errors.funnelId?.message ? (
                  <p className="text-sm text-destructive">
                    {errors.goalId?.message ?? errors.funnelId?.message}
                  </p>
                ) : null}
              </div>
            )}
          </Field>
        )}
      />
      {secondaryOptions.length > 0 ? (
        <Controller
          control={form.control}
          name="secondaryGoalIds"
          render={({ field }) => (
            <Field
              label="Secondary goals"
              optional
              description="Reported beside the primary metric, at most five."
              error={errors.secondaryGoalIds?.message}
            >
              {() => (
                <div className="space-y-2">
                  {secondaryOptions.map((goal) => (
                    <label
                      key={goal.value}
                      className="flex items-center gap-2 text-sm"
                    >
                      <Checkbox
                        checked={field.value.includes(goal.value)}
                        onCheckedChange={(checked) =>
                          field.onChange(
                            checked
                              ? [...field.value, goal.value]
                              : field.value.filter((v) => v !== goal.value)
                          )
                        }
                      />
                      {goal.label}
                    </label>
                  ))}
                </div>
              )}
            </Field>
          )}
        />
      ) : null}
      <div className="grid gap-4 sm:grid-cols-2">
        <Field
          label="Record exposure for"
          description="Percent of visitors whose exposure is recorded."
          error={errors.exposurePercent?.message}
        >
          {(props) => (
            <Input
              type="number"
              min={0}
              max={100}
              step="any"
              {...props}
              {...form.register('exposurePercent', { valueAsNumber: true })}
            />
          )}
        </Field>
        <Field
          label="Run for"
          description="Days, 1 to 90."
          error={errors.plannedDays?.message}
        >
          {(props) => (
            <Input
              type="number"
              min={1}
              max={90}
              {...props}
              {...form.register('plannedDays', { valueAsNumber: true })}
            />
          )}
        </Field>
      </div>
      <FormErrors
        errors={{
          Name: errors.name?.message,
          Flag: errors.flagKey?.message,
          Variants: errors.variants?.message,
          'Primary metric': errors.goalId?.message ?? errors.funnelId?.message,
          'Record exposure for': errors.exposurePercent?.message,
          'Run for': errors.plannedDays?.message,
        }}
      />
      {formError ? <Callout tone="error">{formError}</Callout> : null}
      <div className="space-y-2">
        <div className="flex flex-wrap gap-2">
          <Button type="submit" disabled={busy}>
            {start.isPending ? 'Starting…' : 'Start experiment'}
          </Button>
          <Button
            type="button"
            variant="outline"
            disabled={busy}
            onClick={form.handleSubmit((values) => save(values, false))}
          >
            Save draft
          </Button>
        </div>
        <p className="text-xs text-muted-foreground">
          Starting raises this flag’s exposure recording to{' '}
          {Number.isFinite(exposure) ? `${exposure}%` : 'the share above'} until
          the experiment ends.
        </p>
      </div>
    </form>
  )
}

/** `analytics/experiments/new` and `analytics/experiments/:id/edit` (drafts). */
export function ExperimentForm({ project }: { project: ProjectResponse }) {
  const { experimentId } = useParams<{ experimentId?: string }>()
  const editing = experimentId !== undefined
  const flags = useExperimentFlags(project.id)
  const experiment = useQuery({
    ...getExperimentOptions({
      path: { project_id: project.id, experiment_id: Number(experimentId) },
    }),
    enabled: editing,
  })
  const { cookieless } = useInsightsCapabilities(project.id)
  const title = editing ? 'Edit experiment' : 'New experiment'
  const error = flags.error ?? experiment.error
  let body
  if (error) {
    body = (
      <ReadFailure
        resource={flags.error ? 'Flags' : 'Experiment'}
        error={error}
        onRetry={() =>
          void (flags.error ? flags.refetch() : experiment.refetch())
        }
      />
    )
  } else if (!flags.data || (editing && !experiment.data)) {
    body = (
      <div className="space-y-4" aria-busy>
        <Skeleton className="h-10 w-full" />
        <Skeleton className="h-10 w-full" />
        <Skeleton className="h-32 w-full" />
      </div>
    )
  } else if (editing && experiment.data && experiment.data.status !== 'draft') {
    body = (
      <Callout tone="info" title="Only a draft can be edited">
        <Link
          className="underline"
          to={experimentHref(project.slug, experiment.data.id)}
        >
          Back to the experiment
        </Link>
      </Callout>
    )
  } else {
    const usable = experimentFlags(flags.data)
    body =
      usable.length === 0 && !editing ? (
        <Callout tone="info" title="No flag has variants yet.">
          An experiment compares a flag’s variants.{' '}
          <Link
            className="underline"
            to={settingsSectionHref(project.slug, 'delivery', 'feature-flags')}
          >
            Open feature flags
          </Link>
        </Callout>
      ) : (
        <ExperimentFormBody
          project={project}
          flags={usable}
          experiment={experiment.data}
        />
      )
  }
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader headingLevel="h2" title={title} />
      {cookieless ? (
        <CookielessExperimentsNotice projectSlug={project.slug} />
      ) : null}
      {body}
    </div>
  )
}
