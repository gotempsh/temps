// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { InsightsFeature } from '@/api/client/types.gen'

/** One question the hub answers, where its report lives and what it needs. */
export interface HubQuestion {
  question: string
  feature: InsightsFeature
  /** Under `/projects/:slug/`. */
  path: string
}

export const HUB_QUESTIONS: HubQuestion[] = [
  {
    question: 'Why did a metric change?',
    feature: 'what_changed',
    path: 'analytics/insights/what-changed',
  },
  {
    question: 'Did a deploy move a metric?',
    feature: 'change_impact',
    path: 'analytics/insights/deploys',
  },
  {
    question: 'Who comes back?',
    feature: 'retention',
    path: 'analytics/insights/retention',
  },
  {
    question: 'Where do people drop off?',
    feature: 'funnel_drop_off',
    path: 'analytics/funnels',
  },
  {
    question: 'Which errors cost customers?',
    feature: 'error_impact',
    path: 'errors/impact',
  },
  {
    question: 'Is slow loading costing conversions?',
    feature: 'page_speed_conversion',
    path: 'speed',
  },
  {
    question: 'What did an outage cost?',
    feature: 'incident_impact',
    path: 'analytics/insights/incident-impact',
  },
  {
    question: 'What does AI cost per customer?',
    feature: 'ai_cost_per_customer',
    path: 'analytics/insights/ai-cost',
  },
  {
    question: 'Which variant wins?',
    feature: 'experiments',
    path: 'analytics/experiments',
  },
]
