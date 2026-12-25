// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getProjectsQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { Button, Callout } from '@temps-sdk/ds'
import { Skeleton } from '@/components/ui/skeleton'
import { Button as LinkButton } from '@/components/ui/button'
import { useNodeCapability } from '@/hooks/useNodeCapability'
import { useNetworkAddress } from '@/hooks/useNetworkAddress'
import { networkScopeNote } from '@/lib/app-network-address'
import { problemDetail } from '@/lib/api-problem'
import {
  SAMPLE_APP,
  firstDeployTrackingPath,
  sampleStartError,
  type SampleDeployResult,
} from '@/lib/first-deploy'
import {
  WORKER_NODES_URL,
  WORKER_NODE_ASK_ADMIN_MESSAGE,
  canAddWorkerNode,
  shouldShowWorkerNodeBanner,
} from '@/lib/worker-nodes'
import { cn } from '@/lib/utils'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Network, Rocket } from 'lucide-react'
import { useLayoutEffect, useRef } from 'react'
import { Link, useNavigate } from 'react-router'
import { toast } from 'sonner'
import { createAndDeploySample } from './sample-deploy-api'

/** Router state handed to the tracking page when the deploy did not start. */
export interface SampleDeployNavigationState {
  startError?: string
}

/**
 * One-click sample deployment: creates a small project from a public image,
 * deploys it to production and opens the guide that waits for the live URL.
 *
 * The fastest way for a new install to prove Docker, image pulls and routing
 * work before the operator brings their own code.
 *
 * With `onStarted`, the caller follows the deployment itself (the first-run
 * welcome tracks it in place) instead of opening the tracking page.
 */
export function SampleDeployCard({
  className,
  onStarted,
}: {
  className?: string
  onStarted?: (result: SampleDeployResult) => void
}) {
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const capability = useNodeCapability()
  const cannotSchedule = shouldShowWorkerNodeBanner(capability.data)
  // The request outlives the card: its result arrives even after the user
  // went elsewhere, and following it then would pull them back here. A
  // layout effect, so the flag drops in the commit that removes the card:
  // a passive cleanup runs in a later task, and a result landing between
  // the two would still be followed.
  const mounted = useRef(false)
  useLayoutEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])

  // On a fresh instance apps are named for the server's own computer. The
  // card says where the sample will open, and the same click sees to it. A
  // refused save is reported and does not hold the sample back: the page
  // that follows it offers the address again.
  const network = useNetworkAddress()

  const deploy = useMutation({
    mutationFn: async () => {
      await network.apply().catch(() => undefined)
      return createAndDeploySample()
    },
    meta: { errorTitle: 'Could not create the sample app' },
    onSuccess: async (result) => {
      await queryClient.invalidateQueries({ queryKey: getProjectsQueryKey() })
      // Left meanwhile: the sample is listed with the projects, not followed.
      if (!mounted.current) return
      if (onStarted) {
        onStarted(result)
        return
      }
      const path = firstDeployTrackingPath(result.projectSlug)
      if (result.status === 'started') {
        toast.success(`Deploying the sample app to ${result.environmentName}`)
        navigate(path)
        return
      }
      const startError = sampleStartError(result) ?? ''
      toast.error(
        `Sample project created, but it did not deploy: ${startError}`
      )
      navigate(path, {
        state: { startError } satisfies SampleDeployNavigationState,
      })
    },
  })

  return (
    <section
      aria-labelledby="sample-deploy-title"
      className={cn(
        'rounded-lg border bg-card p-5 text-card-foreground',
        className
      )}
    >
      <div className="flex flex-col gap-4 sm:flex-row sm:items-center sm:justify-between">
        <div className="flex min-w-0 items-start gap-3">
          <div className="flex size-9 shrink-0 items-center justify-center rounded-md border bg-muted/50 text-primary">
            <Rocket className="size-4" aria-hidden />
          </div>
          <div className="min-w-0">
            <h2 id="sample-deploy-title" className="text-base font-semibold">
              Deploy a sample app in one click
            </h2>
            <p className="mt-1 max-w-2xl text-sm text-muted-foreground">
              No code needed. Temps creates a project named{' '}
              <span className="font-medium text-foreground">
                {SAMPLE_APP.baseName}
              </span>
              , runs the public{' '}
              <code className="rounded bg-muted px-1 py-0.5 font-mono text-xs">
                {SAMPLE_APP.image}
              </code>{' '}
              image and gives you a link that opens it, usually within a minute.
              Delete it whenever you like.
            </p>
            {network.address && (
              <p className="mt-1 max-w-2xl text-sm text-muted-foreground [overflow-wrap:anywhere]">
                Your apps will open under{' '}
                <span className="font-mono text-foreground">
                  {network.address.domain}
                </span>
                , {networkScopeNote(network.address)}.
              </p>
            )}
          </div>
        </div>
        {capability.isPending || network.isPending ? (
          <div role="status" aria-label="Checking deployment availability">
            <Skeleton className="h-9 w-40" />
          </div>
        ) : cannotSchedule && !canAddWorkerNode(capability.data) ? (
          <p className="text-sm text-muted-foreground">
            {WORKER_NODE_ASK_ADMIN_MESSAGE}
          </p>
        ) : cannotSchedule ? (
          <LinkButton asChild variant="outline" className="shrink-0">
            <Link to={capability.data?.setup_path ?? WORKER_NODES_URL}>
              <Network className="size-4" aria-hidden />
              Add a worker node first
            </Link>
          </LinkButton>
        ) : (
          <Button
            className="shrink-0"
            busy={deploy.isPending}
            busyLabel="Starting deployment…"
            onClick={() => deploy.mutate()}
          >
            <Rocket className="size-4" aria-hidden />
            Deploy sample app
          </Button>
        )}
      </div>
      {deploy.isError && (
        <Callout
          tone="error"
          title="The sample project could not be created"
          className="mt-4"
        >
          {problemDetail(deploy.error, 'Unknown error. Try again.')}
        </Callout>
      )}
    </section>
  )
}
