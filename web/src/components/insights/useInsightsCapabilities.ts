// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { getInsightsCapabilitiesOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  FeatureCapability,
  InsightsCapabilities,
  InsightsFeature,
} from '@/api/client/types.gen'

/** What the console needs from the capabilities of one feature. */
export interface InsightCapability {
  feature: InsightsFeature
  /** Answers with data now. */
  ready: boolean
  /** This installation's storage can compute it at all. */
  supported: boolean
  /** Why it is not ready, in the server's words. */
  reason: string | null
}

export function capabilityOf(
  data: InsightsCapabilities | undefined,
  feature: InsightsFeature
): InsightCapability | undefined {
  const found: FeatureCapability | undefined = data?.features.find(
    (item) => item.feature === feature
  )
  if (!found) return undefined
  return {
    feature,
    ready: found.configured,
    supported: found.supported_on_backend,
    reason: found.reason ?? null,
  }
}

/**
 * The project's insight capabilities, read once a minute: which questions it
 * can answer now, and what is missing for the rest.
 */
export function useInsightsCapabilities(projectId: number) {
  const query = useQuery({
    ...getInsightsCapabilitiesOptions({ path: { project_id: projectId } }),
    staleTime: 60_000,
  })
  return {
    query,
    capability: (feature: InsightsFeature) => capabilityOf(query.data, feature),
    cookieless: query.data?.identity_mode === 'cookieless',
  }
}
