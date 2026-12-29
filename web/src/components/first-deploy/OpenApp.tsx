// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentResponse } from '@/api/client'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import { useOpensFromHere } from '@/hooks/useOpensFromHere'
import {
  displayUrl,
  normalizeUrl,
  opensOnServerOnly,
  resolvePrimaryUrl,
} from '@/lib/deployment-url'
import { hostsFileLine, wildcardDnsName } from '@/lib/app-network-address'
import { extentLabel } from '@/lib/reach-summary'
import { ExternalLink } from 'lucide-react'
import { Link } from 'react-router'
import { NetworkAddressOffer } from './NetworkAddressOffer'

/**
 * The one way out of a finished deployment: a link that opens the app from
 * where the user sits, or exactly what to do to get one.
 */
export function OpenApp({
  deployment,
  projectSlug,
}: {
  deployment: DeploymentResponse
  projectSlug: string
}) {
  // Set only when no address opens for anyone. The deployment's own address is
  // under the same names, so it is no way around it.
  const url = deployment.environment.no_address_reason
    ? null
    : resolvePrimaryUrl(deployment)
  const opens = useOpensFromHere(url, {
    projectId: deployment.project_id,
    environmentId: deployment.environment_id,
  })

  if (!url) {
    const environment = deployment.environment
    if (opensOnServerOnly(deployment)) {
      const local = environment.primary_url ?? environment.domains?.[0]
      return (
        <NetworkAddressOffer
          localUrl={(local && normalizeUrl(local)) || undefined}
        />
      )
    }
    return (
      <p className="text-sm text-muted-foreground">
        {environment.no_address_reason ??
          'This environment has no address to open yet.'}{' '}
        <Link
          className="underline underline-offset-4"
          to={`/projects/${projectSlug}/domains`}
        >
          Add domain
        </Link>
      </p>
    )
  }

  // What is known is about the environment's own address, which is not the
  // link while that one opens on the server only.
  const extent = opensOnServerOnly(deployment)
    ? null
    : extentLabel(deployment.environment.primary_extent)
  return (
    <div className="space-y-2">
      <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2">
        <Button asChild>
          <a href={url} target="_blank" rel="noopener noreferrer">
            Open app
            <ExternalLink className="size-4" aria-hidden />
          </a>
        </Button>
        <span className="flex min-w-0 items-center gap-1">
          <a
            href={url}
            target="_blank"
            rel="noopener noreferrer"
            className="min-w-0 font-mono text-sm underline-offset-4 [overflow-wrap:anywhere] hover:underline"
          >
            {displayUrl(url)}
          </a>
          <CopyButton value={url} minimal label="Copy app URL" />
        </span>
      </div>
      {opens === false ? (
        <DoesNotOpenHere url={url} />
      ) : (
        extent && <p className="text-xs text-muted-foreground">{extent}</p>
      )}
    </div>
  )
}

/** Temps published the address, but this browser cannot get to it. */
function DoesNotOpenHere({ url }: { url: string }) {
  const name = wildcardDnsName(url)
  const line = name ? hostsFileLine(url, name.ip) : null
  return (
    <div role="status" className="space-y-2 text-sm">
      <p className="font-medium">This browser could not open it yet.</p>
      {name && line ? (
        <>
          <p className="text-muted-foreground">
            Some routers drop names that point inside your network. Allow{' '}
            {name.service} in the router&apos;s DNS rebinding protection, or add
            this line to this computer&apos;s hosts file:
          </p>
          <div className="flex items-center gap-1 rounded-md border bg-muted/40 px-3 py-2">
            <code className="min-w-0 flex-1 text-xs [overflow-wrap:anywhere]">
              {line}
            </code>
            <CopyButton value={line} minimal label="Copy hosts line" />
          </div>
        </>
      ) : (
        <p className="text-muted-foreground">
          {url.startsWith('https:')
            ? 'Its DNS or certificate may not be ready yet, or a firewall may be in the way.'
            : 'Its DNS may still be spreading, or a firewall may be in the way.'}{' '}
          The app itself is running.
        </p>
      )}
    </div>
  )
}
