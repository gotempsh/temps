// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import type { StepKey } from '@/components/welcome/onboarding'
import { useOnboarding } from '@/components/welcome/useOnboarding'
import { useActivationSignals } from './useActivationSignals'
import { useManualHarnessCompletion } from './useManualHarnessCompletion'
import { TEMPS_ADDRESS_SETTINGS_PATH } from '@/lib/control-plane-reach'

const DISMISSED_KEY = 'temps_getting_started_dismissed'

export type GettingStartedKey =
  | 'deploy'
  | 'ai'
  | 'git'
  | 'domain'
  | 'temps-address'
  | 'notifications'
  | 'dns'
  | 'database'
  | 'backups'
  | 'team'

/** One step; its words are `step.<key>.*` in the `setup` texts. */
export interface GettingStartedItem {
  key: GettingStartedKey
  done: boolean
  href: string
  /** Why the welcome flow's matching step was left for later, if it was. */
  laterReason?: string
}

/** The welcome flow's step each checklist item continues. */
const WELCOME_STEP: Partial<Record<string, StepKey>> = {
  deploy: 'app',
  ai: 'agents',
  domain: 'reach',
}

export function useGettingStarted() {
  const [dismissed, setDismissed] = useState(
    () => localStorage.getItem(DISMISSED_KEY) === 'true'
  )

  const signals = useActivationSignals()
  const manualHarness = useManualHarnessCompletion()
  const onboarding = useOnboarding()
  const laterReason = (key: string) => {
    const step = WELCOME_STEP[key]
    return step
      ? onboarding.data?.later?.find((l) => l.step === step)?.reason
      : undefined
  }

  const allItems: GettingStartedItem[] = [
    // Reuse project creation: template configuration and deployment progress
    // remain in their existing feature pages.
    {
      key: 'deploy',
      done: signals.firstDeploySucceeded,
      href: '/projects/new?source=templates',
    },
    {
      key: 'ai',
      done: signals.aiHarnessConfigured || manualHarness.completed,
      href: '/setup/ai',
    },
    {
      key: 'git',
      done: signals.gitConnected,
      // Navigate to the full page rather than a modal — the in-modal
      // GitProviderFlow overflows on smaller viewports (horizontal scroll).
      href: '/git-providers/add',
    },
    // Ordered by importance: foundational platform setup that affects every
    // deployment (HTTPS routing, failure alerts, the DNS automation that backs
    // them) comes before per-app extras (databases and their backups), with
    // team collaboration last.
    {
      key: 'domain',
      done: signals.appsReachable,
      href: '/settings#preview-domain',
    },
    // What every deployed app is told to call: without a usable address its
    // calls to Temps, its telemetry and its error reports go nowhere.
    {
      key: 'temps-address',
      done: signals.appsReachTemps,
      href: TEMPS_ADDRESS_SETTINGS_PATH,
    },
    {
      key: 'notifications',
      done: signals.notificationsConfigured,
      href: '/settings/notifications',
    },
    {
      key: 'dns',
      done: signals.dnsProviderConnected,
      href: '/dns-providers/add',
    },
    {
      key: 'database',
      done: signals.hasDatabase,
      href: '/storage/create',
    },
    {
      key: 'backups',
      done: signals.backupsConfigured,
      href: '/backups',
    },
    {
      key: 'team',
      done: signals.teamInvited,
      href: '/settings/users',
    },
  ]

  // A step this role cannot read is left out rather than shown as "to do":
  // nothing was checked, so neither answer would be true.
  const items = allItems
    .filter(
      (item) =>
        // Only an administrator can set the address, so nobody else is
        // given a step that ends on a page they cannot open.
        !(
          item.key === 'temps-address' &&
          (signals.unreadable.controlPlaneReach ||
            signals.unreadable.externalUrl)
        ) &&
        !(item.key === 'dns' && signals.unreadable.dnsProviders) &&
        !(item.key === 'team' && signals.unreadable.team)
    )
    .map((item) => {
      const reason = item.done ? undefined : laterReason(item.key)
      return reason ? { ...item, laterReason: reason } : item
    })

  const completedCount = items.filter((i) => i.done).length
  const totalCount = items.length
  const allDone = completedCount === totalCount
  // Only allow dismissing once at least one item is done — prevents new
  // users from instantly hiding the checklist before engaging with it.
  const canDismiss = completedCount >= 1
  const visible = signals.isLoaded && !allDone && !dismissed

  function dismiss() {
    localStorage.setItem(DISMISSED_KEY, 'true')
    setDismissed(true)
  }

  return {
    items,
    completedCount,
    totalCount,
    allDone,
    canDismiss,
    dismissed,
    dismiss,
    visible,
    isLoaded: signals.isLoaded,
    markHarnessCompleted: manualHarness.markCompleted,
    /** The welcome flow has not been finished or skipped. */
    welcomeOpen: onboarding.isSuccess && !onboarding.data.completed_at,
  }
}
