// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getContainerTerminalCapability } from '@/api/client'
import { getContainerTerminalCapabilityOptions } from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { EmptyState } from '@/components/ui/empty-state'
import { Skeleton } from '@/components/ui/skeleton'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { problemDetail } from '@/lib/api-problem'
import { httpStatusOf } from '@/lib/http-error-status'
import { queryOptions, useQuery } from '@tanstack/react-query'
import { SquareTerminal } from 'lucide-react'
import { lazy, Suspense, type ReactNode } from 'react'
import { Link } from 'react-router'
import { containerRuntimeLabel } from './container-runtime'
import {
  containerTerminalUrl,
  foreignApiHost,
  refusalAnswer,
} from './container-terminal'

// xterm.js is large and only needed once a terminal is actually opened.
const ContainerTerminalSession = lazy(() =>
  import('./ContainerTerminalSession').then((module) => ({
    default: module.ContainerTerminalSession,
  }))
)

const PURPOSE =
  'A terminal runs commands in the live container, such as "env" to check its variables or "ls" to inspect its files.'

/** How soon an open shell notices that its access was taken away. */
const ACCESS_CHECK_INTERVAL_MS = 30_000

/**
 * The capability check, with a refusal kept as its answer. It then stays in
 * force until a check succeeds: a later one that merely fails must not bring
 * the terminal back.
 */
function terminalAccessOptions(path: {
  project_id: number
  environment_id: number
  container_id: string
}) {
  const { queryKey } = getContainerTerminalCapabilityOptions({ path })
  return queryOptions({
    queryKey,
    queryFn: async ({ client, signal }) => {
      try {
        const { data } = await getContainerTerminalCapability({
          path,
          signal,
          throwOnError: true,
        })
        return data
      } catch (error) {
        const refusal = refusalAnswer(error)
        if (!refusal) throw error
        client.setQueryData(queryKey, refusal)
        // The app takes the operator to sign in when a query fails with it.
        if (httpStatusOf(error) === 401) throw error
        return refusal
      }
    },
    refetchInterval: ACCESS_CHECK_INTERVAL_MS,
    // A shell stays open in a tab nobody is looking at.
    refetchIntervalInBackground: true,
  })
}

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
  const { data, error, isPending, isFetching, refetch } = useQuery({
    ...terminalAccessOptions({
      project_id: parseInt(projectId),
      environment_id: parseInt(environmentId),
      container_id: containerId,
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

  // Also while a failed first check is tried again.
  if (isPending) return <TerminalSkeleton />

  // Without an answer yet. A check that fails later leaves the last answer in
  // force, so it does not take down a shell that is in use.
  if (!data) {
    return (
      <div className="px-4 py-6 sm:px-6 lg:px-8">
        <ErrorAlert
          title="Could not check terminal access"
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
        action={
          data.setup_path ? (
            <Button asChild size="sm">
              <Link to={data.setup_path}>Open settings</Link>
            </Button>
          ) : (
            <Button
              size="sm"
              variant="outline"
              aria-disabled={isFetching}
              onClick={() => {
                if (!isFetching) refetch()
              }}
            >
              {isFetching ? 'Checking…' : 'Check again'}
            </Button>
          )
        }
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
  action,
}: {
  title: string
  reason: string
  action?: ReactNode
}) {
  return (
    <div className="px-4 py-6 sm:px-6 lg:px-8">
      <div className="rounded-lg border bg-card text-card-foreground">
        <EmptyState
          size="compact"
          icon={SquareTerminal}
          title={title}
          description={`${reason} ${PURPOSE}`}
          action={action}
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
