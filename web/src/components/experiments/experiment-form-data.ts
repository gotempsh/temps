// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'
import type {
  CreateExperimentRequest,
  ExperimentResponse,
  FlagResponse,
  UpdateExperimentRequest,
} from '@/api/client/types.gen'

export const experimentSchema = z
  .object({
    name: z
      .string()
      .trim()
      .min(1, 'Name the experiment')
      .max(200, 'At most 200 characters'),
    hypothesis: z.string().trim().max(2000, 'At most 2,000 characters'),
    flagKey: z.string().min(1, 'Pick a flag'),
    control: z.string().min(1, 'Pick the control variant'),
    variants: z
      .array(z.string())
      .min(2, 'Compare at least two variants')
      .max(10, 'Compare at most ten variants'),
    metricKind: z.enum(['goal', 'funnel']),
    goalId: z.string(),
    funnelId: z.string(),
    secondaryGoalIds: z
      .array(z.string())
      .max(5, 'At most five secondary goals'),
    exposurePercent: z
      .number({ error: 'Enter a percentage' })
      .min(1, 'At least 1%')
      .max(100, 'At most 100%'),
    plannedDays: z
      .number({ error: 'Enter a number of days' })
      .int('Whole days')
      .min(1, 'At least 1 day')
      .max(90, 'At most 90 days'),
  })
  .superRefine((values, ctx) => {
    if (!values.variants.includes(values.control))
      ctx.addIssue({
        code: 'custom',
        path: ['variants'],
        message: 'The control must be one of the variants compared',
      })
    if (values.metricKind === 'goal' && !values.goalId)
      ctx.addIssue({ code: 'custom', path: ['goalId'], message: 'Pick a goal' })
    if (values.metricKind === 'funnel' && !values.funnelId)
      ctx.addIssue({
        code: 'custom',
        path: ['funnelId'],
        message: 'Pick a funnel',
      })
  })

export type ExperimentFormValues = z.infer<typeof experimentSchema>

/** Flags an experiment can run on: two or more variants. */
export function experimentFlags(flags: FlagResponse[]): FlagResponse[] {
  return flags.filter((flag) => !flag.archived_at && flag.variants.length >= 2)
}

/** A new form, or the draft being edited; `flagKey` from `?flag=`. */
export function experimentDefaults(
  experiment?: ExperimentResponse,
  flag?: FlagResponse
): ExperimentFormValues {
  if (experiment)
    return {
      name: experiment.name,
      hypothesis: experiment.hypothesis ?? '',
      flagKey: experiment.flag_key,
      control: experiment.control_variant,
      variants: experiment.variants,
      metricKind: experiment.primary_funnel_id ? 'funnel' : 'goal',
      goalId: experiment.primary_goal_id
        ? String(experiment.primary_goal_id)
        : '',
      funnelId: experiment.primary_funnel_id
        ? String(experiment.primary_funnel_id)
        : '',
      secondaryGoalIds: experiment.secondary_goal_ids.map(String),
      exposurePercent: Math.round(experiment.exposure_sample_rate * 100),
      plannedDays: experiment.planned_days,
    }
  const keys = flag?.variants.map((v) => v.key) ?? []
  return {
    name: '',
    hypothesis: '',
    flagKey: flag?.key ?? '',
    control: keys[0] ?? '',
    variants: keys,
    metricKind: 'goal',
    goalId: '',
    funnelId: '',
    secondaryGoalIds: [],
    exposurePercent: 100,
    plannedDays: 14,
  }
}

/** The create request for the form's values. */
export function toCreateRequest(
  values: ExperimentFormValues
): CreateExperimentRequest {
  return {
    name: values.name,
    hypothesis: values.hypothesis || null,
    flag_key: values.flagKey,
    control_variant: values.control,
    variants: values.variants,
    primary_goal_id:
      values.metricKind === 'goal' ? Number(values.goalId) : null,
    primary_funnel_id:
      values.metricKind === 'funnel' ? Number(values.funnelId) : null,
    secondary_goal_ids: values.secondaryGoalIds.map(Number),
    exposure_sample_rate: values.exposurePercent / 100,
    planned_days: values.plannedDays,
  }
}

/**
 * The update request for a draft; the flag cannot change. A cleared
 * hypothesis is sent as `""`, which clears it: `null` would keep the old one.
 */
export function toUpdateRequest(
  values: ExperimentFormValues
): UpdateExperimentRequest {
  const { flag_key: _flag, ...rest } = toCreateRequest(values)
  return { ...rest, hypothesis: values.hypothesis }
}

/**
 * The goals offered as secondary: every goal but the primary one, which is
 * already reported.
 */
export function secondaryGoalChoices<T extends { value: string }>(
  goals: readonly T[],
  metricKind: ExperimentFormValues['metricKind'],
  primaryGoalId: string
): T[] {
  return metricKind === 'goal'
    ? goals.filter((goal) => goal.value !== primaryGoalId)
    : [...goals]
}
