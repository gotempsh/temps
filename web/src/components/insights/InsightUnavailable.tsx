// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReactNode } from 'react'
import { Lightbulb, type LucideIcon } from 'lucide-react'
import { Callout, PageState } from '@temps-sdk/ds'
import type { InsightsFeature } from '@/api/client/types.gen'
import { insightSetup } from '@/lib/insights-setup'

/**
 * An insight that cannot answer yet. Never hidden: it says what is missing,
 * shows what it would answer with a concrete example, and links to where it
 * is set up. A storage limit has nothing to set up, so it shows the server's
 * reason without a button.
 */
export function InsightUnavailable({
  feature,
  projectSlug,
  title,
  example,
  reason,
  supported = true,
  icon = Lightbulb,
  size = 'default',
}: {
  feature: InsightsFeature
  projectSlug: string
  title: string
  example: ReactNode
  reason: string | null
  /** False when this installation's storage cannot compute it at all. */
  supported?: boolean
  icon?: LucideIcon
  size?: 'default' | 'compact'
}) {
  const setup = insightSetup(feature, projectSlug, reason)
  if (!supported || !setup.action) {
    return (
      <Callout tone="info" title={title}>
        {reason ?? setup.line}
      </Callout>
    )
  }
  return (
    <PageState
      variant="not-set-up"
      size={size}
      icon={icon}
      title={title}
      requirement={setup.line}
      example={example}
      settingsHref={setup.action.href}
      settingsLabel={setup.action.label}
    />
  )
}
