// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Link } from 'react-router'
import { Callout } from '@temps-sdk/ds'
import { analyticsSettingsHref } from '@/lib/analytics-links'

/**
 * Said wherever an experiment would be created or started on a project that
 * tracks visitors cookieless: the server refuses both, so the console says
 * why before the user fills a form for nothing.
 */
export function CookielessExperimentsNotice({
  projectSlug,
}: {
  projectSlug: string
}) {
  return (
    <Callout tone="warning" title="Experiments cannot start in cookieless mode">
      A cookieless visitor lasts one day, so a returning visitor cannot be kept
      on the variant they saw. Existing experiments stay readable.{' '}
      <Link
        className="underline"
        to={analyticsSettingsHref(projectSlug, 'visitor-identity')}
      >
        Identity settings
      </Link>
    </Callout>
  )
}
