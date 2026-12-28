// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentApiFeature } from '@/api/client'
import { useDeliveryProjectCapability } from '@/components/domains/delivery-capability'
import {
  API_FEATURES,
  noFeatureChosen,
  type ApiAccessForm,
} from '@/lib/deployment-api-access'
import { DeploymentApiAccessFields } from './DeploymentApiAccessFields'

const FEATURES = Object.keys(API_FEATURES) as DeploymentApiFeature[]

/**
 * What a new project's apps may do in the Temps API. `undefined` until somebody
 * chooses: the server then applies its default for new projects, which is what
 * is shown.
 */
export function ProjectApiAccessOption({
  value,
  onChange,
  disabled,
}: {
  value: ApiAccessForm | undefined
  onChange: (value: ApiAccessForm) => void
  disabled?: boolean
}) {
  const capability = useDeliveryProjectCapability()
  const shown = value ?? {
    mode: capability.data?.default_deployment_api_access ?? 'none',
    features: [],
  }
  return (
    <section aria-labelledby="new-project-api-access" className="@container">
      <h3 id="new-project-api-access" className="font-medium">
        Access to the Temps API
      </h3>
      <p className="mb-3 text-sm text-muted-foreground">
        Needed for feature flags, KV, Blob, email and other Temps features. You
        can change it later in Settings, under Deployment tokens.
      </p>
      <div className="space-y-4">
        <DeploymentApiAccessFields
          mode={shown.mode}
          features={shown.features}
          available={FEATURES}
          onModeChange={(mode) => onChange({ ...shown, mode })}
          onFeaturesChange={(features) => onChange({ ...shown, features })}
          disabled={disabled}
        />
        {noFeatureChosen(value) && (
          <p role="status" className="text-sm text-destructive">
            Choose at least one feature.
          </p>
        )}
      </div>
    </section>
  )
}
