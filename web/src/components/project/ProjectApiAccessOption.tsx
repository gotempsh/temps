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
 * is shown. Nothing is, until that default is known.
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
  const mode = value?.mode ?? capability.data?.default_deployment_api_access
  const features = value?.features ?? []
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
          mode={mode}
          features={features}
          available={FEATURES}
          onModeChange={(chosen) => onChange({ mode: chosen, features })}
          onFeaturesChange={(chosen) =>
            onChange({ mode: 'features', features: chosen })
          }
          disabled={disabled}
        />
        {mode === undefined && (
          <p role="status" className="text-sm text-muted-foreground">
            {capability.isError
              ? 'Could not load the default for new projects. It applies unless you choose.'
              : 'Loading the default for new projects. It applies unless you choose.'}
          </p>
        )}
        {noFeatureChosen(value) && (
          <p role="status" className="text-sm text-destructive">
            Choose at least one feature.
          </p>
        )}
      </div>
    </section>
  )
}
