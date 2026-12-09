// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect } from 'react'
import { useLocation } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { AnalyticsTrafficSettings } from '@/components/analytics/AnalyticsTrafficSettings'
import { IdentifyUsersCard } from '@/components/analytics/IdentifyUsersCard'
import { VisitorIdentityCard } from '@/components/analytics/VisitorIdentityCard'
import { scrollToElementId } from '@/lib/scroll-to-element'

/** `analytics/settings`; `#visitor-identity` or `#identify-users` scrolls to that card. */
export function AnalyticsSettingsPage({
  project,
}: {
  project: ProjectResponse
}) {
  const { hash } = useLocation()
  useEffect(() => {
    if (hash === '#visitor-identity' || hash === '#identify-users')
      scrollToElementId(hash.slice(1))
  }, [hash])
  return (
    <div className="space-y-6">
      <AnalyticsTrafficSettings project={project} />
      <VisitorIdentityCard project={project} />
      <IdentifyUsersCard project={project} />
    </div>
  )
}
