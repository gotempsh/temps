// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button as ActionButton, Disclosure, Status } from '@temps-sdk/ds'
import { RefreshCw, Trash2 } from 'lucide-react'
import type { PublicPort, PublicPortServer } from '@/api/client/types.gen'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import {
  couldNotClose,
  dnsRecordFor,
  portLabel,
  PROTOCOL_LABEL,
  publicPortStatus,
} from '@/lib/public-ports'

/** One claimed port: where clients connect, whether it is open, and why not. */
export function PublicPortRow({
  port,
  server,
  deployed,
  redeploying,
  disabled,
  onRedeploy,
  onRemove,
}: {
  port: PublicPort
  server: Pick<PublicPortServer, 'name' | 'public_address'>
  /** Whether the environment has a deployment to run again. */
  deployed: boolean
  redeploying: boolean
  disabled: boolean
  onRedeploy: () => void
  onRemove: () => void
}) {
  const status = publicPortStatus(port)
  const waits = port.state === 'pending' || port.state === 'failed'
  return (
    <li className="flex flex-col gap-3 p-3 sm:flex-row sm:items-start sm:justify-between">
      <div className="min-w-0 space-y-1">
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-mono text-sm font-medium [overflow-wrap:anywhere]">
            {port.name}
          </span>
          <Badge variant="outline">{PROTOCOL_LABEL[port.transport]}</Badge>
          {port.service_name ? (
            <Badge variant="outline">{port.service_name}</Badge>
          ) : null}
          <Status tone={status.tone} label={status.label} />
        </div>
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-sm">
          <span className="font-mono [overflow-wrap:anywhere]">
            {port.address}
          </span>
          <CopyButton
            minimal
            className="h-6 w-6 shrink-0"
            label="Copy address"
            value={port.address}
          />
          <span className="text-muted-foreground">
            → container port {port.container_port}
          </span>
        </div>
        <StateText port={port} server={server} deployed={deployed} />
        {port.state === 'active' ? (
          <Disclosure label="Use a domain">
            <p>
              {server.public_address ? (
                <>
                  Point{' '}
                  {dnsRecordFor(server.public_address) === 'CNAME' ? 'a' : 'an'}{' '}
                  {dnsRecordFor(server.public_address)} record at{' '}
                  <code>{server.public_address}</code>
                </>
              ) : (
                <>Point an A record at this server&apos;s public IPv4 address</>
              )}
              , DNS only, not proxied. Clients then use{' '}
              <code>your-domain:{port.public_port}</code>. If your cloud has a
              firewall, open {portLabel(port)} there.
            </p>
          </Disclosure>
        ) : null}
      </div>
      <div className="flex shrink-0 flex-wrap gap-2">
        {waits && deployed ? (
          <ActionButton
            type="button"
            variant="outline"
            size="sm"
            busy={redeploying}
            busyLabel="Starting…"
            aria-disabled={disabled}
            onClick={onRedeploy}
          >
            <RefreshCw className="h-4 w-4" />
            Redeploy
          </ActionButton>
        ) : null}
        {port.state !== 'releasing' || couldNotClose(port) ? (
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={disabled}
            onClick={onRemove}
            aria-label={`Remove ${port.name} (${portLabel(port)})`}
            className="text-destructive hover:text-destructive"
          >
            <Trash2 className="h-4 w-4" />
            <span className="max-sm:sr-only">Remove</span>
          </Button>
        ) : null}
      </div>
    </li>
  )
}

function StateText({
  port,
  server,
  deployed,
}: {
  port: PublicPort
  server: Pick<PublicPortServer, 'name'>
  deployed: boolean
}) {
  const text = stateText(port, server.name, deployed)
  return text ? (
    <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
      {text}
    </p>
  ) : null
}

function stateText(
  port: PublicPort,
  serverName: string,
  deployed: boolean
): string | null {
  switch (port.state) {
    case 'pending':
      if (port.state_reason) return port.state_reason
      return deployed
        ? 'Opens at the next deployment, which stops this environment for a moment.'
        : 'Opens when this environment is first deployed.'
    case 'active':
      // Nothing answers a datagram by itself, so nothing here claims one
      // arrived.
      return port.transport === 'udp'
        ? 'Temps cannot confirm UDP from outside. Test with your client.'
        : null
    case 'failed':
      return port.state_reason ?? 'The last deployment could not open it.'
    case 'releasing':
      return (
        port.state_reason ??
        `The port is free again once its container on ${serverName} is replaced.`
      )
  }
}
