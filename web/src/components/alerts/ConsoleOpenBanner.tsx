// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Globe, X } from 'lucide-react'
import { useState } from 'react'
import { Link, useLocation } from 'react-router'
import { getAdminGateOptions } from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'

const SECURITY_SETTINGS_PATH = '/settings/security'

/** localStorage key set once an administrator dismissed the notice here. */
const DISMISSED_KEY = 'temps-console-open-banner-dismissed'

function readDismissed(): boolean {
  try {
    return localStorage.getItem(DISMISSED_KEY) === 'true'
  } catch {
    // Storage can be unavailable (private mode, disabled).
    return false
  }
}

/**
 * App-wide notice while no allowlist limits who can open the console. It can
 * be dismissed, because an instance on a private network is fine without one;
 * the card in the security settings keeps saying it.
 *
 * Only instance administrators see it: nobody else may read the gate, so for
 * them the request is never sent.
 */
export function ConsoleOpenBanner() {
  const { pathname } = useLocation()
  const isAdmin = useIsInstanceAdmin()
  const [dismissed, setDismissed] = useState(readDismissed)
  const { data } = useQuery({
    ...getAdminGateOptions(),
    staleTime: 5 * 60 * 1000,
    retry: false,
    enabled: isAdmin && !dismissed,
  })

  // The security page has its own notice, next to the lists.
  if (
    !isAdmin ||
    dismissed ||
    !data?.open ||
    pathname === SECURITY_SETTINGS_PATH
  ) {
    return null
  }

  const dismiss = () => {
    setDismissed(true)
    try {
      localStorage.setItem(DISMISSED_KEY, 'true')
    } catch {
      // Best effort: the state above still hides it for this session.
    }
  }

  return (
    <div
      role="status"
      className="flex items-start gap-2 border-b border-amber-200 bg-amber-50/70 px-4 py-2 text-sm text-amber-950 dark:border-amber-900/60 dark:bg-amber-950/20 dark:text-amber-100"
    >
      <Globe className="mt-0.5 size-4 shrink-0 text-amber-700 dark:text-amber-300" />
      <p className="min-w-0 flex-1">
        <span className="font-medium">The console is open to everyone</span> —
        anyone who reaches this server gets its sign-in page.{' '}
        <Link
          to={SECURITY_SETTINGS_PATH}
          className="font-medium underline underline-offset-2"
        >
          Limit access
        </Link>
      </p>
      <Button
        size="sm"
        variant="ghost"
        onClick={dismiss}
        aria-label="Dismiss open console notice"
        className="-mr-1 h-6 w-6 shrink-0 p-0"
      >
        <X className="h-3.5 w-3.5" />
      </Button>
    </div>
  )
}
