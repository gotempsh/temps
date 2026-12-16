// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Callout } from '@temps-sdk/ds'
import { Link } from 'react-router'
import type { ProjectIngestStatus } from '@/api/client'
import { getProjectIngestStatusOptions } from '@/api/client/@tanstack/react-query.gen'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { bannerMessage, rateLimitedLine } from './ingest-status'

/** A 429 older than this no longer interrupts the page. */
const RECENT_RATE_LIMIT_MS = 60 * 60_000

/**
 * Says, above a project's errors, when the server is refusing or holding its
 * events, or recently refused some for the project's rate limit. Renders
 * nothing while ingest is healthy or when the status cannot be read: it is a
 * warning, never a reason for the page to fail.
 */
export function IngestHealthBanner({ projectId }: { projectId: number }) {
  const status = useQuery({
    ...getProjectIngestStatusOptions({ path: { project_id: projectId } }),
    retry: false,
    refetchInterval: (query) => (query.state.data?.reason ? 15_000 : 60_000),
  })
  const admin = useIsInstanceAdmin()
  if (!status.data) return null
  // "Recent" is judged at the time of the reading, which keeps render pure.
  return (
    <IngestHealthNotice
      status={status.data}
      admin={admin}
      now={status.dataUpdatedAt}
    />
  )
}

/** The banner's body, for a status already read. */
export function IngestHealthNotice({
  status,
  admin,
  now,
}: {
  status: ProjectIngestStatus
  admin: boolean
  /** When the status was read. */
  now: number
}) {
  const message = bannerMessage(status.reason)
  const serverLink = admin ? (
    <Link className="font-medium underline" to="/settings/error-ingest">
      Server status
    </Link>
  ) : null
  if (message) {
    return (
      <Callout tone={message.tone}>
        <p>{message.text}</p>
        {serverLink}
      </Callout>
    )
  }
  const lastRefused = status.last_rate_limited_at
    ? Date.parse(status.last_rate_limited_at)
    : NaN
  const line = rateLimitedLine(status)
  if (!line || !(now - lastRefused < RECENT_RATE_LIMIT_MS)) return null
  return (
    <Callout tone="warning">
      <p>{line} SDKs drop what is refused.</p>
      {serverLink}
    </Callout>
  )
}
