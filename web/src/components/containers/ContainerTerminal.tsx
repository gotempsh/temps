// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getContainerTerminalCapabilityOptions } from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { EmptyState } from '@/components/ui/empty-state'
import { Skeleton } from '@/components/ui/skeleton'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { problemDetail } from '@/lib/api-problem'
import { httpStatusOf } from '@/lib/http-error-status'
import { useQuery } from '@tanstack/react-query'
import { SquareTerminal } from 'lucide-react'
import { lazy, Suspense } from 'react'
import { Link } from 'react-router'
import { containerRuntimeLabel } from './container-runtime'
import { containerTerminalUrl, foreignApiHost } from './container-terminal'

// xterm.js is large and only needed once a terminal is actually opened.
const ContainerTerminalSession = lazy(() =>
  import('./ContainerTerminalSession').then((module) => ({
    default: module.ContainerTerminalSession,
  }))
)

const PURPOSE =
  'A terminal runs commands in the live container, such as "env" to check its variables or "ls" to inspect its files.'

/** Answers that end access, unlike a failure to get an answer. */
const REFUSED_STATUSES = [401, 403, 404]

interface ContainerTerminalProps {
  projectId: string
  environmentId: string
  containerId: string
  isRunning: boolean
  /** What runs the container. Only Docker containers can be entered. */
  runtime: string
}

export function ContainerTerminal({
  projectId,
  environmentId,
  containerId,
  isRunning,
  runtime,
}: ContainerTerminalProps) {
  const supported = runtime === 'docker'
  const apiHost = foreignApiHost(
    containerTerminalUrl(
      { projectId, environmentId, containerId },
      document.baseURI
    ),
    window.location.host
  )
  const { data, error, isPending, isLoadingError, refetch } = useQuery({
    ...getContainerTerminalCapabilityOptions({
      path: {
        project_id: parseInt(projectId),
        environment_id: parseInt(environmentId),
        container_id: containerId,
      },
    }),
    enabled: supported && isRunning && !apiHost,
  })

  if (!supported) {
    return (
      <TerminalUnavailable
        title="Terminals need a Docker container"
        reason={`This one runs in a ${containerRuntimeLabel(runtime)}, which cannot be entered from here.`}
      />
    )
  }

  if (!isRunning) {
    return (
      <TerminalUnavailable
        title="Container is not running"
        reason="Start the container to open a terminal in it."
      />
    )
  }

  if (apiHost) {
    return (
      <TerminalUnavailable
        title="Terminals need the console on the API's address"
        reason={`This page is on ${window.location.host} and its API is on ${apiHost}, which only accepts terminals from its own pages. Open the console on ${apiHost}, or serve the API under ${window.location.host}.`}
      />
    )
  }

  if (isPending) return <TerminalSkeleton />

  // A failed background refresh must not take down a shell that is in use, but
  // one that says access is gone must.
  const refused = REFUSED_STATUSES.includes(httpStatusOf(error) ?? 0)
  if (isLoadingError || refused) {
    return (
      <div className="px-4 py-6 sm:px-6 lg:px-8">
        <ErrorAlert
          title={
            refused
              ? 'Terminal not available'
              : 'Could not check terminal access'
          }
          description={problemDetail(
            error,
            error?.message ?? 'The server gave no reason.'
          )}
          retry={() => refetch()}
        />
      </div>
    )
  }

  if (!data.available) {
    return (
      <TerminalUnavailable
        title={
          data.blocker === 'disabled_for_environment'
            ? 'Container exec is off'
            : 'You cannot open a terminal here'
        }
        reason={data.reason ?? ''}
        setupPath={data.setup_path}
      />
    )
  }

  return (
    <Suspense fallback={<TerminalSkeleton />}>
      <ContainerTerminalSession
        key={containerId}
        projectId={projectId}
        environmentId={environmentId}
        containerId={containerId}
        onRefused={refetch}
      />
    </Suspense>
  )
}

function TerminalUnavailable({
  title,
  reason,
  setupPath,
}: {
  title: string
  reason: string
  setupPath?: string | null
}) {
  return (
    <div className="px-4 py-6 sm:px-6 lg:px-8">
      <div className="rounded-lg border bg-card text-card-foreground">
        <EmptyState
          size="compact"
          icon={SquareTerminal}
          title={title}
          description={`${reason} ${PURPOSE}`}
          action={
            setupPath ? (
              <Button asChild size="sm">
                <Link to={setupPath}>Open container exec settings</Link>
              </Button>
            ) : undefined
          }
        />
      </div>
    </div>
  )
}

function TerminalSkeleton() {
  return (
    <div className="flex h-full min-h-96 flex-col">
      <div className="flex min-h-11 items-center border-b px-4 sm:px-6 lg:px-8">
        <Skeleton className="h-4 w-24" />
      </div>
      <Skeleton className="min-h-0 flex-1 rounded-none" />
    </div>
  )
}
