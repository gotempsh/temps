// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { useCallback } from 'react'
import { useLocation } from 'react-router'
import { listUploadedImageNamesOptions } from '@/api/client/@tanstack/react-query.gen'
import type { ServerImageNamesResponse } from '@/api/client/types.gen'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import {
  UPLOADED_IMAGE_NAMES_ANCHOR,
  countNames,
  serverLabel,
  serversToShow,
  whyKept,
} from '@/lib/uploaded-image-names'

const LIST_CLASS =
  'max-h-64 space-y-1 overflow-y-auto text-xs [overflow-wrap:anywhere]'

function MoreNames({ count, shown }: { count: number; shown: number }) {
  if (count <= shown) return null
  return (
    <p className="text-xs text-muted-foreground">
      {countNames(count - shown)} more in the server log.
    </p>
  )
}

function ServerNames({ server }: { server: ServerImageNamesResponse }) {
  return (
    <section className="space-y-2" aria-label={serverLabel(server)}>
      <h3 className="text-sm font-medium [overflow-wrap:anywhere]">
        {serverLabel(server)}
      </h3>
      {server.last_error && (
        <p className="text-xs text-amber-700 [overflow-wrap:anywhere] dark:text-amber-500">
          Not finished, tried again later: {server.last_error}
        </p>
      )}
      {server.removed_count > 0 && (
        <div className="space-y-1">
          <p className="text-xs text-muted-foreground">
            Removed {countNames(server.removed_count)}
          </p>
          <ul className={LIST_CLASS}>
            {server.removed.map((name) => (
              <li key={`${name.name} ${name.image_id}`}>
                <span className="font-mono">{name.name}</span>{' '}
                <span className="font-mono text-muted-foreground">
                  {name.image_id}
                </span>
              </li>
            ))}
          </ul>
          <MoreNames
            count={server.removed_count}
            shown={server.removed.length}
          />
        </div>
      )}
      {server.kept_count > 0 && (
        <div className="space-y-1">
          <p className="text-xs text-muted-foreground">
            Kept {countNames(server.kept_count)}
          </p>
          <ul className={LIST_CLASS}>
            {server.kept.map((name) => (
              <li key={`${name.name} ${name.image_id}`}>
                <span className="font-mono">{name.name}</span>
                <span className="text-muted-foreground">: {whyKept(name)}</span>
              </li>
            ))}
          </ul>
          <MoreNames count={server.kept_count} shown={server.kept.length} />
        </div>
      )}
    </section>
  )
}

/**
 * Names Temps removed from uploaded images or kept, per server. For instance
 * administrators, and only when there is something to tell: an instance
 * without such names needs no card.
 */
export function UploadedImageNamesCard() {
  const isAdmin = useIsInstanceAdmin()
  const { hash } = useLocation()
  const { data } = useQuery({
    ...listUploadedImageNamesOptions(),
    enabled: isAdmin,
    staleTime: 60_000,
  })
  const linked = hash === `#${UPLOADED_IMAGE_NAMES_ANCHOR}`
  // The card appears after the page: bring it into view for its own link.
  const show = useCallback(
    (card: HTMLDivElement | null) => {
      if (linked) card?.scrollIntoView?.({ block: 'start' })
    },
    [linked]
  )
  const servers = serversToShow(data?.servers)
  if (!isAdmin || servers.length === 0) return null

  return (
    <Card
      id={UPLOADED_IMAGE_NAMES_ANCHOR}
      ref={show}
      className="scroll-mt-20 shadow-none"
    >
      <CardHeader className="pb-2">
        <CardTitle className="text-xs font-medium uppercase tracking-wide text-muted-foreground">
          Uploaded image names
        </CardTitle>
        <CardDescription>
          Uploaded images keep only the name Temps gives them, and names that
          may be in use
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {servers.map((server) => (
          <ServerNames key={server.node_id} server={server} />
        ))}
      </CardContent>
    </Card>
  )
}
