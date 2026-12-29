// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  DeploymentApiAccess,
  DeploymentApiAccessResponse,
  DeploymentApiFeature,
} from '@/api/client'

export const API_ACCESS_MODES: readonly {
  value: DeploymentApiAccess
  label: string
  description: string
}[] = [
  {
    value: 'none',
    label: 'No access',
    description:
      'Deploys get no TEMPS_API_TOKEN. Telemetry, web analytics and error events still arrive.',
  },
  {
    value: 'features',
    label: 'Chosen features',
    description: 'The token works only for the features below.',
  },
  {
    value: 'full',
    label: 'Full access',
    description: 'The token can do everything a deployment token can.',
  },
]

export const API_FEATURES: Record<
  DeploymentApiFeature,
  { label: string; description: string }
> = {
  visitors: {
    label: 'Visitors',
    description: 'Identify visitors and record events from the server',
  },
  analytics: { label: 'Analytics', description: 'Read analytics' },
  email: { label: 'Email', description: 'Send email' },
  ai: { label: 'AI Gateway', description: 'Call models' },
  flags: { label: 'Feature flags', description: 'Read flag values' },
  kv: { label: 'KV', description: 'Read, write and delete entries' },
  blob: { label: 'Blob storage', description: 'Read, write and delete files' },
  source_maps: {
    label: 'Source maps',
    description: 'Upload source maps during a build',
  },
}

export interface ApiAccessForm {
  mode: DeploymentApiAccess
  features: DeploymentApiFeature[]
}

/**
 * What the form starts with. A project that has not chosen features yet starts
 * from the ones Temps has seen it use, so picking "Chosen features" shows them
 * ticked; nothing is stored until the person saves.
 */
export function apiAccessForm(
  access: Pick<
    DeploymentApiAccessResponse,
    'mode' | 'features' | 'used_features'
  >
): ApiAccessForm {
  return {
    mode: access.mode,
    features:
      access.features.length > 0 ? access.features : access.used_features,
  }
}

/** What the form sends: the features only where they mean something. */
export function apiAccessRequest(form: ApiAccessForm): ApiAccessForm {
  return {
    mode: form.mode,
    features: form.mode === 'features' ? form.features : [],
  }
}

/** Whether "Chosen features" is picked without a feature, which nothing accepts. */
export function noFeatureChosen(form: ApiAccessForm | undefined): boolean {
  return form?.mode === 'features' && form.features.length === 0
}

/** Features the project was seen using that the form would cut off. */
export function featuresCutOff(
  form: ApiAccessForm,
  used: readonly DeploymentApiFeature[]
): DeploymentApiFeature[] {
  if (form.mode === 'full') return []
  if (form.mode === 'none') return [...used]
  return used.filter((feature) => !form.features.includes(feature))
}
