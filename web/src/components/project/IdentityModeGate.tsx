// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReactNode } from 'react'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'

import type { CookielessTracker } from './use-cookieless-tracker'

/**
 * Renders `children` only once the project's identity mode is read.
 *
 * Setup instructions differ by mode: a cookieless project's tracker stores
 * nothing and replay is off, a persistent project's tracker stores and sends
 * ids. Built from the fallback instead, a persistent project would be handed
 * code that sends no ids (every event a new session, no visitor) and a
 * prompt saying replay is unavailable. So nothing mode-dependent is shown
 * while the mode loads, and a failed read says so with a Retry.
 */
export function IdentityModeGate({
  identity,
  children,
}: {
  identity: Pick<CookielessTracker, 'known' | 'failed' | 'retry'>
  children: ReactNode
}) {
  if (identity.known) return <>{children}</>
  if (identity.failed) {
    return (
      <Alert variant="destructive" data-testid="identity-mode-failed">
        <AlertTitle>
          Could not load the project&apos;s visitor identity
        </AlertTitle>
        <AlertDescription className="flex flex-wrap items-center gap-2">
          <span>The setup depends on whether visitors keep a stored id.</span>
          <Button size="sm" variant="outline" onClick={identity.retry}>
            Retry
          </Button>
        </AlertDescription>
      </Alert>
    )
  }
  return (
    <div className="space-y-3" data-testid="identity-mode-loading">
      <Skeleton className="h-5 w-48" />
      <Skeleton className="h-16 w-full" />
      <Skeleton className="h-24 w-full" />
    </div>
  )
}
