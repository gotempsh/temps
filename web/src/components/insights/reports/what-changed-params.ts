// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ImpactMetric } from '@/api/client/types.gen'

export const WHAT_CHANGED_METRICS: { value: ImpactMetric; label: string }[] = [
  { value: 'visitors', label: 'Visitors' },
  { value: 'conversion', label: 'Conversion' },
  { value: 'bounce_rate', label: 'Bounce rate' },
  { value: 'error_rate', label: 'Error rate' },
  { value: 'p95_latency', label: 'p95 latency' },
  { value: 'revenue', label: 'Revenue' },
]

export const WHAT_CHANGED_WINDOWS = [
  { value: '1', label: '1h' },
  { value: '6', label: '6h' },
  { value: '24', label: '24h' },
  { value: '168', label: '7d' },
] as const

export type WhatChangedWindow = (typeof WHAT_CHANGED_WINDOWS)[number]['value']

/** The report's settings from the URL, defaulting what is missing or wrong. */
export function whatChangedParams(state: {
  metric?: string
  window?: string
  goal?: string
  limit?: string
}): {
  metric: ImpactMetric
  window: WhatChangedWindow
  goalId?: number
  /** Causes asked for, 1 to 50; the server's default when absent. */
  limit?: number
} {
  const metric =
    WHAT_CHANGED_METRICS.find((m) => m.value === state.metric)?.value ??
    'visitors'
  const window =
    WHAT_CHANGED_WINDOWS.find((w) => w.value === state.window)?.value ?? '24'
  const goal = Number(state.goal)
  const limit = Number(state.limit)
  return {
    metric,
    window,
    limit:
      Number.isInteger(limit) && limit >= 1 && limit <= 50 ? limit : undefined,
    goalId:
      metric === 'conversion' && Number.isSafeInteger(goal) && goal > 0
        ? goal
        : undefined,
  }
}
