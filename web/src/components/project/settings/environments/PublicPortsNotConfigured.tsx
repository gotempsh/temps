// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Callout } from '@temps-sdk/ds'
import { Link } from 'react-router'
import type {
  PublicPortsCapability,
  PublicPortServer,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import { PUBLIC_PORTS_SETTING } from '@/lib/public-ports'

/** The line to set where Temps starts, ready to copy. */
export function PublicPortsSetting() {
  return (
    <div className="flex items-center gap-2 rounded-md border bg-muted/40 px-2 py-1">
      <code className="min-w-0 flex-1 font-mono text-xs [overflow-wrap:anywhere]">
        {PUBLIC_PORTS_SETTING}
      </code>
      <CopyButton
        minimal
        className="h-6 w-6 shrink-0"
        label="Copy setting"
        value={PUBLIC_PORTS_SETTING}
      />
    </div>
  )
}

function title(reasonCode: string | null | undefined): string {
  switch (reasonCode) {
    case 'turned_off':
      return 'Public ports are off on this server'
    case 'denied_by_host_policy':
      return 'This server refuses public ports'
    case 'no_pool':
      return 'No ports are open for projects on this server'
    case 'no_address':
      return 'This server has no address to open ports on'
    case 'no_workloads':
      return 'This server does not run projects'
    default:
      return 'Public ports are unavailable'
  }
}

/**
 * Why no port can be added yet, what one would do, and the way to fix it,
 * when the viewer has one.
 */
export function PublicPortsNotConfigured({
  capability,
  server,
  isAdmin,
  hasPorts,
}: {
  capability: PublicPortsCapability
  server: Pick<PublicPortServer, 'name'>
  isAdmin: boolean
  /** Ports from before it was turned off, which stay open until removed. */
  hasPorts: boolean
}) {
  const code = capability.reason_code
  return (
    <Callout
      tone={code === 'denied_by_host_policy' ? 'warning' : 'info'}
      title={title(code)}
    >
      <div className="space-y-2">
        {capability.reason ? <p>{capability.reason}</p> : null}
        <p>
          Example: a game server listening on <code>7777/udp</code>, reached at{' '}
          <code>play.example.com:7777</code>.
        </p>
        {code === 'turned_off' ? <PublicPortsSetting /> : null}
        {code === 'denied_by_host_policy' && isAdmin ? (
          <p>
            <Link to="/settings/nodes#host-policy" className="underline">
              Host policy
            </Link>
          </p>
        ) : null}
        {hasPorts ? (
          <p>Ports that are already open stay open until you remove them.</p>
        ) : null}
        {capability.setup_path ? (
          <Button asChild size="sm" variant="outline">
            <Link to={capability.setup_path}>Open ports</Link>
          </Button>
        ) : code === 'no_pool' || code === 'no_address' ? (
          <p>Ask an administrator to set it up on {server.name}.</p>
        ) : null}
      </div>
    </Callout>
  )
}
