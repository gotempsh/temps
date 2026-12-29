// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { SampleDeployCard } from '@/components/first-deploy/SampleDeployCard'
import { OnboardingChoices } from '@/components/onboarding/OnboardingChoices'

/**
 * An empty install: one click to a running app first, then the goals that
 * use a feature's existing setup flow.
 */
export function FirstProjectOnboarding() {
  return (
    <div className="space-y-8">
      <SampleDeployCard />
      <OnboardingChoices />
    </div>
  )
}
