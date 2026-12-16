// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  ExperimentResponse,
  ExperimentResultsResponse,
  FlagResponse,
} from '@/api/client/types.gen'

export function experiment(
  over: Partial<ExperimentResponse> = {}
): ExperimentResponse {
  return {
    id: 7,
    project_id: 4,
    name: 'Checkout copy',
    flag_id: 2,
    flag_key: 'checkout-button',
    control_variant: 'control',
    variants: ['control', 'new-layout'],
    primary_goal_id: 1,
    secondary_goal_ids: [],
    exposure_sample_rate: 1,
    previous_exposure_sample_rate: 0.1,
    planned_days: 14,
    status: 'running',
    stop_serve_control: false,
    started_at: '2026-12-01T10:00:00Z',
    ends_at: '2026-12-15T10:00:00Z',
    results_path: '/projects/4/experiments/7/results',
    created_at: '2026-12-01T09:00:00Z',
    updated_at: '2026-12-01T10:00:00Z',
    ...over,
  }
}

export function results(
  over: Partial<ExperimentResultsResponse> = {}
): ExperimentResultsResponse {
  return {
    experiment_id: 7,
    status: 'running',
    exposed_total: 2400,
    exposures_dropped: 0,
    findings: ['new-layout converts better than control, 97% likely.'],
    window_end: '2026-12-07T10:00:00Z',
    unavailable: [],
    safety: [],
    metrics: [
      {
        kind: 'goal',
        goal_id: 1,
        name: 'Signup',
        primary: true,
        enough_data: true,
        leader: 'new-layout',
        variants: [
          {
            variant: 'control',
            is_control: true,
            exposed: 1200,
            converted: 96,
            conversion_rate: 0.08,
            rate_lower: 0.065,
            rate_upper: 0.096,
            probability_best: 0.03,
          },
          {
            variant: 'new-layout',
            is_control: false,
            exposed: 1200,
            converted: 132,
            conversion_rate: 0.11,
            rate_lower: 0.092,
            rate_upper: 0.129,
            lift_vs_control: 0.375,
            probability_best: 0.97,
          },
        ],
      },
    ],
    ...over,
  }
}

export function flag(over: Partial<FlagResponse> = {}): FlagResponse {
  return {
    id: 2,
    key: 'checkout-button',
    value_type: 'string',
    default_value: 'control',
    client_visible: true,
    exposure_sample_rate: 0.1,
    environments: [],
    variants: [
      { key: 'control', value: 'control' },
      { key: 'new-layout', value: 'new-layout' },
    ],
    created_at: '2026-11-01T00:00:00Z',
    updated_at: '2026-11-01T00:00:00Z',
    ...over,
  }
}
