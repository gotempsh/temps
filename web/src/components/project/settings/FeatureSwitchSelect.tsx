// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import type { FeatureSwitch } from '@/lib/security-features'

interface FeatureSwitchSelectProps {
  id: string
  value: FeatureSwitch
  onChange: (value: FeatureSwitch) => void
  /** Who decides while nothing is set here, e.g. "Inherit from global". */
  inheritLabel: string
}

/**
 * On, off, or not set. A two-state switch has no way to show or go back to
 * "not set", and reads as off where the level above is on.
 */
export function FeatureSwitchSelect({
  id,
  value,
  onChange,
  inheritLabel,
}: FeatureSwitchSelectProps) {
  return (
    <Select
      value={value}
      onValueChange={(next) => onChange(next as FeatureSwitch)}
    >
      <SelectTrigger id={id} className="w-full shrink-0 sm:w-[200px]">
        <SelectValue />
      </SelectTrigger>
      <SelectContent>
        <SelectItem value="inherit">{inheritLabel}</SelectItem>
        <SelectItem value="on">On</SelectItem>
        <SelectItem value="off">Off</SelectItem>
      </SelectContent>
    </Select>
  )
}
