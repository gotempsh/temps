// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ArrowLeftRight, Loader2, Lock } from 'lucide-react'

import type { FencedMemberStatus, SwitchoverStatus } from '@/api/client'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import {
  describeFencedMembers,
  describeSwitchover,
} from '@/lib/cluster-switchover'

const VARIANT = {
  progress: 'default',
  success: 'default',
  warning: 'warning',
  danger: 'destructive',
} as const

/**
 * The last switchover Temps ran on the cluster (the Promote action) and the
 * members it made read-only, so a stopped or refused switchover is never
 * silent.
 */
export function SwitchoverBanner({
  switchover,
  fencedMembers,
}: {
  switchover?: SwitchoverStatus | null
  fencedMembers?: FencedMemberStatus[]
}) {
  const fenced = describeFencedMembers(fencedMembers ?? [])
  if (!switchover && fenced.length === 0) return null
  const shown = switchover ? describeSwitchover(switchover) : null
  return (
    <div className="space-y-2">
      {shown && (
        <Alert variant={VARIANT[shown.tone]}>
          {shown.tone === 'progress' ? (
            <Loader2 className="h-4 w-4 animate-spin" aria-hidden="true" />
          ) : (
            <ArrowLeftRight className="h-4 w-4" aria-hidden="true" />
          )}
          <AlertTitle className="[overflow-wrap:anywhere]">
            {shown.title}
          </AlertTitle>
          <AlertDescription className="[overflow-wrap:anywhere]">
            {shown.body}
          </AlertDescription>
        </Alert>
      )}
      {fenced.length > 0 && (
        <Alert variant="warning">
          <Lock className="h-4 w-4" aria-hidden="true" />
          <AlertTitle>Read-only members</AlertTitle>
          <AlertDescription>
            <ul className="space-y-1 [overflow-wrap:anywhere]">
              {fenced.map((line) => (
                <li key={line}>{line}</li>
              ))}
            </ul>
          </AlertDescription>
        </Alert>
      )}
    </div>
  )
}
