// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@temps-sdk/ds'
import { useNetworkAddress } from '@/hooks/useNetworkAddress'
import { networkScopeNote } from '@/lib/app-network-address'
import { displayUrl } from '@/lib/deployment-url'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { Link } from 'react-router'
import { toast } from 'sonner'

/**
 * For an app whose only address opens on the server's own computer, read
 * from another one. An administrator gives every app an address that opens
 * from here in one click; anyone else is told who can, and a server whose
 * address is not known gets the exact thing to do.
 */
export function NetworkAddressOffer({
  localUrl,
  onlyFix = false,
}: {
  /**
   * The app's own URL, which opens on the server only. It stays a link: a
   * browser on the server that opened the console at the server's IP address
   * looks like one on another computer.
   */
  localUrl?: string
  /** Render nothing when there is no address to offer in one click. */
  onlyFix?: boolean
}) {
  const {
    isPending,
    isAdmin,
    address,
    readError,
    retryRead,
    isRetryingRead,
    apply,
    isApplying,
  } = useNetworkAddress()
  if (onlyFix && !address) return null
  if (isPending) return <Skeleton className="h-9 w-64 max-w-full" />
  const problem = localUrl ? (
    <>
      {displayUrl(localUrl)} opens only on the computer Temps runs on. If you
      are on it,{' '}
      <a
        href={localUrl}
        target="_blank"
        rel="noopener noreferrer"
        className="underline underline-offset-4"
      >
        open it here
      </a>
      .
    </>
  ) : (
    'Your apps open only on the computer Temps runs on.'
  )

  if (!address && readError)
    return (
      <div className="space-y-2">
        <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
          {problem}
        </p>
        <ReadFailure
          resource="Platform settings"
          error={readError}
          onRetry={retryRead}
          retrying={isRetryingRead}
          embedded
        />
      </div>
    )

  if (!address)
    return (
      <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
        {problem}{' '}
        {isAdmin ? (
          <>
            Open this console at the server&apos;s IP address and come back
            here, or{' '}
            <Link className="underline underline-offset-4" to="/settings">
              set a preview domain
            </Link>
            .
          </>
        ) : (
          'Ask an administrator to give apps an address on your network.'
        )}
      </p>
    )

  return (
    <div className="space-y-2">
      <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
        {problem} Name your apps under{' '}
        <span className="font-mono text-foreground">{address.domain}</span> and
        they open {networkScopeNote(address)}.
      </p>
      <Button
        size="sm"
        busy={isApplying}
        busyLabel="Saving…"
        title={`Name every app under ${address.domain}`}
        onClick={() => {
          apply().then(
            () => toast.success(`Apps now open under ${address.domain}`),
            // `useUpdateSettings` said why it was not saved.
            () => undefined
          )
        }}
      >
        Use network address
      </Button>
    </div>
  )
}
