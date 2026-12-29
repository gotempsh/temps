// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentApiFeature } from '@/api/client'
import { Checkbox } from '@/components/ui/checkbox'
import { Label } from '@/components/ui/label'
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import {
  API_ACCESS_MODES,
  API_FEATURES,
  type ApiAccessForm,
} from '@/lib/deployment-api-access'

/** The choice of what a project's apps may do in the Temps API. */
export function DeploymentApiAccessFields({
  mode,
  features,
  available,
  used = [],
  onModeChange,
  onFeaturesChange,
  disabled = false,
}: {
  /** `undefined` while it is not known what applies: none is selected. */
  mode: ApiAccessForm['mode'] | undefined
  features: readonly DeploymentApiFeature[]
  available: readonly DeploymentApiFeature[]
  /** The features Temps has seen the project use. */
  used?: readonly DeploymentApiFeature[]
  onModeChange: (mode: ApiAccessForm['mode']) => void
  onFeaturesChange: (features: DeploymentApiFeature[]) => void
  disabled?: boolean
}) {
  return (
    <>
      <RadioGroup
        aria-label="Access to the Temps API"
        value={mode ?? ''}
        onValueChange={(value) => onModeChange(value as ApiAccessForm['mode'])}
        disabled={disabled}
        className="gap-3"
      >
        {API_ACCESS_MODES.map((option) => (
          <div key={option.value} className="flex items-start gap-3">
            <RadioGroupItem
              id={`api-access-${option.value}`}
              value={option.value}
              className="mt-0.5"
            />
            <div className="min-w-0 space-y-0.5">
              <Label htmlFor={`api-access-${option.value}`}>
                {option.label}
              </Label>
              <p className="text-sm text-muted-foreground">
                {option.description}
              </p>
            </div>
          </div>
        ))}
      </RadioGroup>

      {mode === 'features' && (
        <fieldset
          className="grid gap-3 pl-7 @lg:grid-cols-2"
          disabled={disabled}
        >
          <legend className="sr-only">Features</legend>
          {available.map((feature) => (
            <div key={feature} className="flex items-start gap-2">
              <Checkbox
                id={`api-feature-${feature}`}
                checked={features.includes(feature)}
                onCheckedChange={(checked) =>
                  onFeaturesChange(
                    checked === true
                      ? [...features, feature]
                      : features.filter((name) => name !== feature)
                  )
                }
              />
              <div className="min-w-0">
                <Label htmlFor={`api-feature-${feature}`}>
                  {API_FEATURES[feature].label}
                  {used.includes(feature) && (
                    <span className="ml-2 text-xs font-normal text-muted-foreground">
                      In use
                    </span>
                  )}
                </Label>
                <p className="text-xs text-muted-foreground">
                  {API_FEATURES[feature].description}
                </p>
              </div>
            </div>
          ))}
        </fieldset>
      )}
    </>
  )
}
