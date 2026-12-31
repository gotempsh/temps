// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { listApprovalRequestsOptions } from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { approvalsForProjectPath, pendingApprovalsLine } from '@/lib/approvals'
import { useQuery } from '@tanstack/react-query'
import { UserCheck } from 'lucide-react'
import { Link } from 'react-router'

/**
 * Changes to this service that wait for a second person (ADR-136): shown on
 * the service, where they were asked for, with a link to the requests. The
 * caller sees what they may see: their own requests, or every request when
 * they can decide them. Nothing is shown when nothing waits.
 */
export function PendingApprovalsBanner({
  projectId,
  className,
}: {
  projectId: number
  className?: string
}) {
  const pending = useQuery({
    ...listApprovalRequestsOptions({
      query: { status: 'pending', project_id: projectId, page_size: 1 },
    }),
    // A badge, not the page's content: a failed read shows nothing.
    retry: false,
  })
  const line = pendingApprovalsLine(pending.data?.total ?? 0)
  if (!line) return null
  return (
    <Alert className={className}>
      <UserCheck className="h-4 w-4" />
      <AlertDescription className="flex flex-wrap items-center justify-between gap-3">
        <span className="text-foreground">{line}</span>
        <Button asChild variant="outline" size="sm" className="h-7 px-2">
          <Link to={approvalsForProjectPath(projectId)}>Review</Link>
        </Button>
      </AlertDescription>
    </Alert>
  )
}
