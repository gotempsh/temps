// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Status } from '@temps-sdk/ds'
import { Network } from 'lucide-react'
import { Link } from 'react-router'
import { listPublicPortPoolsOptions } from '@/api/client/@tanstack/react-query.gen'
import type { PublicPortPool } from '@/api/client/types.gen'
import { QueryErrorAlert } from '@/components/nodes/mesh-ui'
import { PublicPortsSetting } from '@/components/project/settings/environments/PublicPortsNotConfigured'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { NODE_LIST_REFRESH_MS } from '@/lib/node-list-refresh'
import {
  formatPortRanges,
  poolStatus,
  publicPortsSettingsPath,
} from '@/lib/public-ports'
import { refetchUnlessRefused } from '@/lib/query-retry'

/**
 * Every server's public ports in one place, so an administrator finds out
 * that projects can have them without knowing where they are set.
 */
export function PublicPortPoolsCard() {
  const isAdmin = useIsInstanceAdmin()
  const query = useQuery({
    ...listPublicPortPoolsOptions(),
    enabled: isAdmin,
    refetchInterval: refetchUnlessRefused(NODE_LIST_REFRESH_MS),
    meta: { errorTitle: 'Could not load public ports' },
  })
  if (!isAdmin) return null
  const servers = query.data?.servers ?? []
  const allOff =
    servers.length > 0 &&
    servers.every((server) => server.capability.reason_code === 'turned_off')

  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <Network className="h-4 w-4" />
          Public ports
        </CardTitle>
        <CardDescription>
          TCP and UDP ports for game servers, MQTT and anything else that is not
          HTTP.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {query.isPending ? (
          <div className="space-y-2" aria-busy="true">
            <Skeleton className="h-12 w-full" />
            <Skeleton className="h-12 w-full" />
          </div>
        ) : null}
        {query.isError ? (
          <QueryErrorAlert
            title="Could not load public ports"
            error={query.error}
            onRetry={() => void query.refetch()}
            retrying={query.isFetching}
          />
        ) : null}
        {allOff ? (
          <div className="space-y-2 text-sm">
            <p>
              Off on every server. To let a project open one, for example{' '}
              <code>7777/udp</code> for a game server, set this where Temps
              starts on the control plane, and on each worker that should open
              ports, then restart it:
            </p>
            <PublicPortsSetting />
          </div>
        ) : null}
        {servers.length > 0 ? (
          <ul
            aria-label="Public ports by server"
            className="divide-y rounded-lg border"
          >
            {servers.map((server) => (
              <ServerRow key={server.node_id} server={server} />
            ))}
          </ul>
        ) : null}
      </CardContent>
    </Card>
  )
}

function ServerRow({ server }: { server: PublicPortPool }) {
  const status = poolStatus(server)
  const facts = [
    formatPortRanges(server.ranges),
    server.ports.length > 0 ? `${server.ports.length} in use` : '',
  ].filter(Boolean)
  return (
    <li className="flex flex-col gap-2 p-3 text-sm sm:flex-row sm:items-center sm:justify-between">
      <div className="min-w-0 space-y-1">
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-mono font-medium [overflow-wrap:anywhere]">
            {server.name}
          </span>
          <Status tone={status.tone} label={status.label} />
        </div>
        {facts.length > 0 ? (
          <p className="text-muted-foreground [overflow-wrap:anywhere]">
            {facts.join(' · ')}
          </p>
        ) : null}
      </div>
      <Button asChild size="sm" variant="outline" className="shrink-0">
        <Link
          to={publicPortsSettingsPath(server.node_id)}
          aria-label={`Manage public ports on ${server.name}`}
        >
          Manage
        </Link>
      </Button>
    </li>
  )
}
