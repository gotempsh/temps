// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { KeyRound } from 'lucide-react'
import { getEncryptionKeyOptions } from '@/api/client/@tanstack/react-query.gen'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'

/**
 * App-wide notice while the server runs with an encryption key that does not
 * open the stored secrets. It cannot be dismissed: whatever needs those secrets
 * does not work until the right key is back.
 *
 * The key is judged when the server starts, so the answer changes only with a
 * restart.
 */
export function EncryptionKeyBanner() {
  const isAdmin = useIsInstanceAdmin()
  const { data } = useQuery({
    ...getEncryptionKeyOptions(),
    staleTime: 5 * 60 * 1000,
    enabled: isAdmin,
  })
  if (!isAdmin || data?.state !== 'does_not_fit') return null

  return (
    <div
      role="alert"
      className="flex items-start gap-2 border-b border-destructive/30 bg-destructive/10 px-4 py-2 text-sm"
    >
      <KeyRound className="mt-0.5 size-4 shrink-0 text-destructive" />
      <p className="min-w-0 flex-1 break-words">
        <span className="font-medium">
          The encryption key does not fit the stored secrets
        </span>
        {data.secrets_tried > 0 &&
          ` (it opened ${data.secrets_opened} of ${data.secrets_tried})`}
        . Nothing stored was changed. Put the original key back
        {data.source && (
          <>
            {' '}
            at <code className="break-all">{data.source}</code>
          </>
        )}{' '}
        and restart Temps.
        {data.secrets_tried > 0 && ' If it is lost, enter the secrets again.'}
      </p>
    </div>
  )
}
