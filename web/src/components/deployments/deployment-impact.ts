// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentResponse } from '@/api/client/types.gen'

/** Deployments that served traffic, so their impact can be measured. */
export function servedTraffic(deployment: DeploymentResponse): boolean {
  return deployment.status === 'completed' || deployment.status === 'paused'
}

/**
 * When a deployment has an hour of traffic to compare: an hour after it
 * finished. `null` when it never finished.
 */
export function impactReadyAt(deployment: DeploymentResponse): Date | null {
  const live = deployment.finished_at ?? null
  if (!live) return null
  return new Date(new Date(live).getTime() + 60 * 60 * 1000)
}

/**
 * The goal a conversion comparison measured: the one asked for, else the
 * server's default, which the response names.
 */
export function measuredGoalId(
  chosen: number | undefined,
  comparisons: { metric: string; goal_id?: number | null }[] | undefined
): number | undefined {
  return (
    chosen ??
    comparisons?.find((c) => c.metric === 'conversion')?.goal_id ??
    undefined
  )
}
