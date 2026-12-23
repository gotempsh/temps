// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ImpactMetric } from '@/api/client/types.gen'

/** The metrics of impact and what-changed reports, worded for the console. */
export const IMPACT_METRIC_LABEL: Record<ImpactMetric, string> = {
  visitors: 'Visitors',
  conversion: 'Conversion',
  bounce_rate: 'Bounce rate',
  error_rate: 'Error rate',
  p95_latency: 'p95 latency',
  revenue: 'Revenue',
}
