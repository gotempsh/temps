// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What an insight needs when it is not set up, worded for the console, and
 * where it is set up. Keyed by feature: the console owns its own routes and
 * copy, and never parses the server's `setup_path`.
 */

import type { InsightsFeature } from '@/api/client/types.gen'
import { analyticsSettingsHref, conversionsHref } from './analytics-links'

export type InsightRequirement =
  'goal' | 'revenue' | 'ai' | 'identity' | 'storage' | 'none'

export interface InsightSetup {
  requirement: InsightRequirement
  /** What is missing, in one line. */
  line: string
  /** The button that fixes it; absent when nothing can be set up. */
  action?: { label: string; href: string }
}

const REQUIREMENT: Record<InsightsFeature, InsightRequirement> = {
  persons: 'identity',
  person_conversions: 'goal',
  person_revenue: 'revenue',
  person_deletion: 'none',
  change_impact: 'none',
  conversion_impact: 'goal',
  revenue_impact: 'revenue',
  analytics_alerts: 'none',
  funnel_drop_off: 'none',
  funnel_drop_off_latency: 'storage',
  error_impact: 'none',
  error_revenue_impact: 'revenue',
  page_speed_conversion: 'goal',
  experiments: 'goal',
  experiment_latency_safety: 'storage',
  ai_cost_per_customer: 'ai',
  incident_impact: 'none',
  what_changed: 'none',
  retention: 'identity',
  retention_error_split: 'storage',
  saved_insights: 'none',
  csv_export: 'none',
}

export function insightRequirement(
  feature: InsightsFeature
): InsightRequirement {
  return REQUIREMENT[feature]
}

/**
 * The line and button for a feature that is not ready. `reason` is the
 * server's, shown verbatim where the console has nothing better to say.
 */
export function insightSetup(
  feature: InsightsFeature,
  projectSlug: string,
  reason: string | null
): InsightSetup {
  const project = `/projects/${projectSlug}`
  switch (REQUIREMENT[feature]) {
    case 'goal':
      return {
        requirement: 'goal',
        line:
          feature === 'experiments'
            ? 'No goal or funnel to measure.'
            : 'No conversion goal is defined.',
        action: { label: 'Add a goal', href: conversionsHref(projectSlug) },
      }
    case 'revenue':
      return {
        requirement: 'revenue',
        line: 'No payment provider is connected.',
        action: { label: 'Connect provider', href: `${project}/revenue` },
      }
    case 'ai':
      return {
        requirement: 'ai',
        line: 'No AI gateway request in the last 30 days.',
        action: { label: 'Open AI gateway', href: '/ai-gateway' },
      }
    case 'identity':
      return {
        requirement: 'identity',
        line:
          feature === 'retention'
            ? 'This project uses cookieless tracking, where a visitor lasts one day.'
            : (reason ??
              'This project uses cookieless tracking, where a visitor lasts one day.'),
        action: {
          label: 'Identity settings',
          href: analyticsSettingsHref(projectSlug, 'visitor-identity'),
        },
      }
    case 'storage':
    case 'none':
      return {
        requirement: REQUIREMENT[feature],
        line: reason ?? 'Not available on this installation.',
      }
  }
}
