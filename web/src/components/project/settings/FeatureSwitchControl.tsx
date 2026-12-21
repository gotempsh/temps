// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { SegmentedControl } from '@/components/ui/segmented-control'
import {
  isFeatureSwitch,
  type FeatureSwitch,
  type RateLimitState,
} from '@/lib/security-features'

interface FeatureSwitchControlProps {
  /** The feature's name on the page, which also names the control. */
  label: string
  description: string
  /** 'instance' and 'custom' match none of the choices: none is shown chosen. */
  value: RateLimitState
  onChange: (value: FeatureSwitch) => void
  /** Who decides while nothing is set here, e.g. "Inherit from global". */
  inheritLabel: string
}

/**
 * Turns one feature on or off, or leaves it to the level above, in one click.
 * A two-state switch would show "not set" as off where the level above is on,
 * and could not go back to it.
 */
export function FeatureSwitchControl({
  label,
  description,
  value,
  onChange,
  inheritLabel,
}: FeatureSwitchControlProps) {
  return (
    <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
      <div className="min-w-0 space-y-0.5">
        <p className="text-sm font-medium">{label}</p>
        <p className="text-sm text-muted-foreground">{description}</p>
      </div>
      <SegmentedControl<RateLimitState>
        label={label}
        value={value}
        onValueChange={(next) => isFeatureSwitch(next) && onChange(next)}
        options={[
          { value: 'inherit', label: inheritLabel },
          { value: 'off', label: 'Off' },
          { value: 'on', label: 'On' },
        ]}
        className="shrink-0"
      />
    </div>
  )
}
