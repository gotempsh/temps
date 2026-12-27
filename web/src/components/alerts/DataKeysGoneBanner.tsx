// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { KeyRound } from 'lucide-react'
import { getEncryptionStatusOptions } from '@/api/client/@tanstack/react-query.gen'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { ROUTE_FAILURE_IGNORE } from '@/lib/route-query-failures'

/**
 * App-wide alert while the server saves no secret, because its database was
 * restored or replaced under it and no longer has the keys, or because a key was
 * deleted in it. It cannot be dismissed: it goes when that is put right.
 */
export function DataKeysGoneBanner() {
  const isAdmin = useIsInstanceAdmin()
  const { data } = useQuery({
    ...getEncryptionStatusOptions(),
    retry: false,
    staleTime: 30_000,
    // It happens while a console is open.
    refetchInterval: 60_000,
    enabled: isAdmin,
    // An older server has no such route.
    meta: { routeFailure: ROUTE_FAILURE_IGNORE },
  })
  if (!isAdmin) return null
  if (data?.state !== 'keys_gone' && data?.state !== 'keys_damaged') return null
  return (
    <div
      role="alert"
      className="flex items-start gap-2 border-b border-red-200 bg-red-50/70 px-4 py-2 text-sm text-red-950 dark:border-red-900/60 dark:bg-red-950/20 dark:text-red-100"
    >
      <KeyRound className="mt-0.5 size-4 shrink-0 text-red-700 dark:text-red-300" />
      <p className="min-w-0 flex-1">
        <span className="font-medium">Secrets cannot be saved</span> —{' '}
        {data.state === 'keys_gone' ? (
          'the database was restored or replaced while Temps was running, and no longer has the keys that encrypt them. Finish the restore, then restart Temps.'
        ) : (
          <>
            a key that encrypts them was deleted or changed in the database.
            Restore its rows from a backup.{' '}
            <span className="font-medium">
              Do not restart Temps before that
            </span>
            : it still has the keys.
          </>
        )}
      </p>
    </div>
  )
}
