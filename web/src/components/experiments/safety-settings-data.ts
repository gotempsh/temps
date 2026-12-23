// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'
import type { ExperimentSafetySettings as SafetySettings } from '@/api/client/types.gen'

/** The server refuses fewer: a breach is only called on this many per side. */
export const MIN_VISITORS_PER_VARIANT = 100

export const safetySchema = z.object({
  autoStop: z.boolean(),
  errorPoints: z
    .number({ error: 'Enter percentage points' })
    .min(0, '0 or more points')
    .max(100, 'At most 100 points'),
  latencyPercent: z
    .number({ error: 'Enter a percentage' })
    .min(0, '0% or more'),
  minVisitors: z
    .number({ error: 'Enter a number of visitors' })
    .int('Whole visitors')
    .min(MIN_VISITORS_PER_VARIANT, `${MIN_VISITORS_PER_VARIANT} or more`),
})
export type SafetyValues = z.infer<typeof safetySchema>

export function safetyValues(settings: SafetySettings): SafetyValues {
  return {
    autoStop: settings.auto_stop,
    errorPoints: Math.round(settings.max_error_rate_increase * 10_000) / 100,
    latencyPercent:
      Math.round(settings.max_p95_latency_increase * 10_000) / 100,
    minVisitors: settings.min_exposed_per_variant,
  }
}
