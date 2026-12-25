// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { EnvironmentResponse, ProjectResponse } from '@/api/client'
import {
  getEnvironmentsOptions,
  getProjectDeploymentsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import {
  acceptsSourceArchive,
  redeployAvailability,
  environmentsToRedeploy,
  redeployCurrentDeployments,
  notifyRedeploy,
  serviceLinkRedeployMessage,
  type ServiceLinkChange,
} from '@/lib/service-link-redeploy'
import { isApprovalsQuery } from '@/lib/approvals'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Info, Loader2, RefreshCw, Settings2, Upload, X } from 'lucide-react'
import { Link } from 'react-router'
import {
  defaultDeployEnvironment,
  projectUploadPath,
} from '@/lib/project-deploy-action'
import { useProjectDeploy } from './project-deploy-context'
import { useEffect, useRef, useState } from 'react'
import { toast } from 'sonner'

/**
 * Shown after a managed service is linked to or unlinked from a project:
 * the running app keeps its old environment variables until it is
 * redeployed. On a project page "Redeploy now" opens the project's deploy
 * dialog on the environment to redeploy, with that environment's branch,
 * so the user sees what will be deployed before it starts. Elsewhere it
 * redeploys each environment's current deployment unchanged. The prompt
 * stays out of the way when nothing is deployed yet (the first deployment
 * picks the variables up on its own).
 */
/**
 * An action that names an environment can be as long as the environment's
 * name. The shared button never wraps, so on a narrow screen a long name would
 * widen the page sideways; let the label wrap and the button grow instead.
 */
const WRAPPING_ACTION =
  'h-auto min-w-0 max-w-full whitespace-normal py-2 text-left [overflow-wrap:anywhere]'

export function ServiceLinkRedeployPrompt({
  project,
  change,
  onDismiss,
}: {
  project: Pick<
    ProjectResponse,
    'id' | 'slug' | 'source_type' | 'allow_alternate_sources'
  >
  change: ServiceLinkChange | null
  onDismiss: () => void
}) {
  const queryClient = useQueryClient()
  const deployDialog = useProjectDeploy()
  const completed = useRef(new Set<number>())
  const [started, setStarted] = useState<{
    change: ServiceLinkChange
    ids: number[]
  } | null>(null)
  const environments = useQuery({
    ...getEnvironmentsOptions({ path: { project_id: project.id } }),
    enabled: change != null,
  })
  const redeploy = useMutation({
    // Only the environments still waiting: one already started through the
    // deploy dialog must not be redeployed a second time from its old source.
    mutationFn: (waiting: EnvironmentResponse[]) =>
      redeployCurrentDeployments(
        project.id,
        project.source_type,
        waiting,
        undefined,
        completed.current
      ),
    meta: { errorTitle: 'Failed to start the redeploy' },
    onSuccess: (outcomes) => {
      notifyRedeploy(outcomes, toast)
      void queryClient.invalidateQueries({
        predicate: (query) => isApprovalsQuery(query.queryKey),
      })
      queryClient.invalidateQueries({
        queryKey: getProjectDeploymentsQueryKey({ path: { id: project.id } }),
      })
      if (!outcomes.some((o) => o.failed)) onDismiss()
    },
  })

  const resetRedeploy = redeploy.reset
  useEffect(() => {
    completed.current.clear()
    resetRedeploy()
  }, [change, project.id, resetRedeploy])

  // Starting a deploy leaves this page unless more environments still need
  // one, so each gets its own dialog in turn.
  const startedIds = started?.change === change ? started.ids : []
  const targets = environmentsToRedeploy(environments.data).filter(
    (environment) => !startedIds.includes(environment.id)
  )
  // Whether the deployments still to redeploy can be redeployed by the
  // console, from each one's own source. It follows `targets`, not every
  // running environment: once the redeployable one has been started, an
  // uploaded archive left behind must be offered the upload, not a redeploy
  // that would be declined. Unknown until read, and treated as yes if it
  // cannot be read, so the action is never withheld on a failed lookup.
  const redeployability = useQuery({
    queryKey: [
      'service-link-redeployability',
      project.id,
      project.source_type,
      targets.map((e) => `${e.id}:${e.current_deployment_id}`),
    ],
    queryFn: () =>
      redeployAvailability(project.id, project.source_type, targets),
    enabled: change != null && environments.isSuccess && targets.length > 0,
  })
  if (!change || (environments.isSuccess && targets.length === 0)) return null

  // An uploaded archive cannot be rebuilt by the console, so the action opens
  // the upload instead of promising a redeploy that would be declined.
  const availability = redeployability.data ?? 'redeploy'
  const redeployable = availability !== 'upload'
  // Held back while each environment's source is looked up; the spinner says
  // why the action is not available yet.
  const checking = environments.isSuccess && redeployability.isPending
  // Deployments with no source (manual, external) cannot be rebuilt or
  // uploaded. The deploy dialog would offer the project's default source
  // instead of saying so, so these go straight to the redeploy, which reports
  // that there is no reusable source to rebuild from.
  const useDeployDialog = deployDialog != null && availability !== 'no-source'
  // The upload page would be refused for a project that takes uploaded source
  // only while Other sources is on and has it off (a Git project whose
  // archive deployment outlived the setting): send the user to the setting.
  const uploadAccepted = acceptsSourceArchive(project)
  const { title, description } = serviceLinkRedeployMessage(
    change,
    targets,
    redeployable,
    uploadAccepted
  )
  const firstTarget = defaultDeployEnvironment(targets)
  const uploadAgainPath = (environmentId: number | undefined) =>
    projectUploadPath(
      project.slug,
      environmentId,
      targets.length > 1 ? targets.map(({ id }) => id) : undefined
    )
  const reviewRedeploy = (environmentId: number | undefined) => {
    deployDialog?.openDeploy({
      environmentId,
      // Uploading leaves this page, and this prompt with it, so the upload
      // page takes over the environments still to redeploy.
      pendingEnvironmentIds:
        targets.length > 1 ? targets.map(({ id }) => id) : undefined,
      onStarted:
        targets.length > 1
          ? (id) => setStarted({ change, ids: [...startedIds, id] })
          : undefined,
    })
  }

  return (
    <Alert role="status">
      <Info className="size-4" />
      <AlertTitle>{title}</AlertTitle>
      <AlertDescription>
        <p>{description}</p>
        {environments.isError && (
          <p>
            Could not load environments. Running apps keep their old connection
            variables until redeployed.
          </p>
        )}
        {environments.isError && (
          <Button
            size="sm"
            variant="outline"
            onClick={() => environments.refetch()}
          >
            Retry loading environments
          </Button>
        )}
        {redeploy.data
          ?.filter((o) => o.failed)
          .map((o) => (
            <p key={o.environment}>
              {o.environment}: {o.failed}
            </p>
          ))}
        <div className="mt-3 flex flex-wrap items-center gap-2">
          {!redeployable && !uploadAccepted ? (
            <Button size="sm" asChild>
              <Link
                to={`/projects/${project.slug}/settings/delivery?section=source#setting-alternate-sources`}
              >
                <Settings2 className="size-3.5" />
                Open Other sources settings
              </Link>
            </Button>
          ) : !redeployable ? (
            // Straight to the upload page, whatever the project's own source
            // type is: the deploy dialog follows the project, not the running
            // deployment, so for a Git project it would open the Git form.
            // The upload page takes over the environments still to redeploy.
            targets.length > 1 ? (
              targets.map((environment) => (
                <Button
                  key={environment.id}
                  size="sm"
                  variant={environment === firstTarget ? 'default' : 'outline'}
                  className={WRAPPING_ACTION}
                  asChild
                >
                  <Link to={uploadAgainPath(environment.id)}>
                    <Upload className="size-3.5" />
                    Upload source again for {environment.name}
                  </Link>
                </Button>
              ))
            ) : (
              <Button size="sm" asChild>
                <Link to={uploadAgainPath(firstTarget?.id)}>
                  <Upload className="size-3.5" />
                  Upload source again
                </Link>
              </Button>
            )
          ) : useDeployDialog && targets.length > 1 ? (
            targets.map((environment) => (
              <Button
                key={environment.id}
                size="sm"
                variant={environment === firstTarget ? 'default' : 'outline'}
                className={WRAPPING_ACTION}
                disabled={checking}
                aria-busy={checking}
                onClick={() => reviewRedeploy(environment.id)}
              >
                {checking ? (
                  <Loader2 className="size-3.5 animate-spin" />
                ) : (
                  <RefreshCw className="size-3.5" />
                )}
                Redeploy {environment.name}
              </Button>
            ))
          ) : (
            <Button
              size="sm"
              onClick={() =>
                useDeployDialog
                  ? reviewRedeploy(firstTarget?.id)
                  : redeploy.mutate(targets)
              }
              disabled={
                redeploy.isPending || !environments.isSuccess || checking
              }
              aria-busy={redeploy.isPending || checking}
            >
              {redeploy.isPending || checking ? (
                <Loader2 className="size-3.5 animate-spin" />
              ) : (
                <RefreshCw className="size-3.5" />
              )}
              Redeploy now
            </Button>
          )}
          <Button size="sm" variant="outline" asChild>
            <Link to={`/projects/${project.slug}/deployments`}>
              View deployments
            </Link>
          </Button>
          <Button
            size="sm"
            variant="ghost"
            onClick={onDismiss}
            disabled={redeploy.isPending}
          >
            <X className="size-3.5" />
            Later
          </Button>
        </div>
      </AlertDescription>
    </Alert>
  )
}
