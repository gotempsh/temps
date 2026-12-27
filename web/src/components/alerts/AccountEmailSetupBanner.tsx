// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { MailWarning, RotateCw, X } from 'lucide-react'
import { useState } from 'react'
import { Link, useLocation } from 'react-router'
import { emailStatusOptions } from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { accountEmailCheckFailed } from '@/lib/account-email-status'

/** localStorage key set once an administrator hides the banner. */
export const ACCOUNT_EMAIL_BANNER_DISMISSED_KEY =
  'temps-account-email-banner-dismissed'

/** Where the provider is chosen when the server does not say. */
const DEFAULT_SETUP_PATH = '/settings/notifications'

function readDismissed(): boolean {
  try {
    return localStorage.getItem(ACCOUNT_EMAIL_BANNER_DISMISSED_KEY) === '1'
  } catch {
    // Storage can be unavailable (private mode, disabled): show the banner.
    return false
  }
}

/**
 * App-wide notice for administrators while no email provider is marked for
 * account emails, so password reset and email verification are not sent.
 * After an upgrade nothing is marked until an administrator picks a provider,
 * so this is where they learn about it.
 *
 * Dismissible, because an instance may run without password reset on
 * purpose (SSO only). The notifications settings page keeps its own notice,
 * so the banner is not shown there.
 */
export function AccountEmailSetupBanner() {
  const { pathname } = useLocation()
  const isAdmin = useIsInstanceAdmin()
  const [dismissed, setDismissed] = useState(readDismissed)
  const { data, refetch, isFetching, isError } = useQuery({
    ...emailStatusOptions(),
    enabled: isAdmin,
  })

  if (!isAdmin || dismissed) return null
  const capability = data?.account_email
  // A failed read leaves only an older answer, if any: "reset is off" may
  // already be fixed and "configured" may no longer hold. Treat it as
  // unknown and offer a retry, whatever the cached data says.
  const refreshFailed = isError
  // A failed check on the server likewise says nothing about the setup.
  const checkFailed = !refreshFailed && accountEmailCheckFailed(data)
  const unknown = refreshFailed || checkFailed
  if (!unknown && (!capability || capability.configured)) return null
  const setupPath = capability?.setup_path || DEFAULT_SETUP_PATH
  if (!unknown && pathname.startsWith(setupPath)) return null

  const dismiss = () => {
    setDismissed(true)
    try {
      localStorage.setItem(ACCOUNT_EMAIL_BANNER_DISMISSED_KEY, '1')
    } catch {
      // Best-effort persistence; the banner stays hidden for this session.
    }
  }

  return (
    <div
      role="alert"
      className="flex items-center gap-2 border-b border-amber-200 bg-amber-50/70 px-4 py-2 text-sm text-amber-950 dark:border-amber-900/60 dark:bg-amber-950/20 dark:text-amber-100"
    >
      <MailWarning className="size-4 shrink-0 text-amber-700 dark:text-amber-300" />
      {refreshFailed ? (
        <p className="min-w-0 flex-1 [overflow-wrap:anywhere]">
          <span className="font-medium">
            {"Couldn't refresh the account email status"}
          </span>
        </p>
      ) : checkFailed ? (
        <p className="min-w-0 flex-1 [overflow-wrap:anywhere]">
          <span className="font-medium">
            Could not check the account email setup
          </span>
          <span className="text-amber-900/90 dark:text-amber-100/90">
            {' '}
            — password reset may be unavailable until it can be read.
          </span>
        </p>
      ) : (
        <p className="min-w-0 flex-1 [overflow-wrap:anywhere]">
          <span className="font-medium">
            Password reset and email verification are off
          </span>
          <span className="text-amber-900/90 dark:text-amber-100/90">
            {' '}
            — no email provider is set for account emails.{' '}
            <Link
              to={setupPath}
              className="font-medium underline-offset-2 hover:underline"
            >
              Choose provider
            </Link>
          </span>
        </p>
      )}
      {unknown && (
        <Button
          variant="outline"
          size="sm"
          className="h-7 shrink-0"
          onClick={() => void refetch()}
          disabled={isFetching}
        >
          <RotateCw className="size-3.5" />
          Retry
        </Button>
      )}
      <Button
        variant="ghost"
        size="icon"
        className="size-7 shrink-0"
        onClick={dismiss}
        aria-label="Dismiss account email notice"
      >
        <X className="size-4" />
      </Button>
    </div>
  )
}
