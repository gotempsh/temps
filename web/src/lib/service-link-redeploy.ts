// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Linking or unlinking a managed service changes the environment variables a
 * project's app receives, but a running container keeps the variables it was
 * started with: the change only reaches the app on its next deployment. These
 * helpers find what is running and redeploy it unchanged, so the console can
 * offer "Redeploy now" right where the link was changed.
 */

import type {
  DeploymentResponse,
  EnvironmentResponse,
  SourceType,
} from '@/api/client'
import {
  deployFromImage,
  deployFromStatic,
  getDeployment,
  getEnvironments,
  rollbackToDeployment,
  triggerProjectPipeline,
} from '@/api/client/sdk.gen'
import {
  approvalRequestId,
  approvalRequiredToast,
  isApprovalRequired,
  type ApprovalRequiredToast,
} from '@/lib/approvals'
import { deploymentRedeployPlan } from '@/lib/deployment-source-summary'
import { historicalImageRuntime } from '@/lib/template-runtime-defaults'

export type ServiceLinkChange = {
  kind: 'linked' | 'unlinked'
  /** Display name of the service whose link changed. */
  serviceName: string
  /**
   * The app it was linked to or unlinked from, named where one page covers
   * several apps (a project's Databases page).
   */
  appName?: string
}

/**
 * Environments whose running deployment predates the link change. Preview
 * environments are left out: they are rebuilt from their branch on the next
 * push and are usually idle, so restarting every one of them is not what a
 * single link change asks for.
 */
export function environmentsToRedeploy(
  environments: EnvironmentResponse[] | undefined
): EnvironmentResponse[] {
  return (environments ?? []).filter(
    (environment) =>
      environment.current_deployment_id != null && !environment.is_preview
  )
}

/**
 * Whether the project takes an uploaded source archive, decided the way the
 * server decides it (`accepts_source_archive`): a project whose own source is
 * an upload always does, any other one only while its Other sources setting
 * is on. A deployment made from an archive outlives that setting, so turning
 * it off leaves a live archive that cannot be uploaded again until it is
 * turned back on.
 */
export function acceptsSourceArchive(project: {
  source_type: SourceType
  allow_alternate_sources?: boolean | null
}): boolean {
  return (
    project.source_type !== 'external' &&
    (project.source_type === 'uploaded_source' ||
      project.allow_alternate_sources === true)
  )
}

/**
 * The prompt shown after a link change, e.g. "Postgres was linked. …". When
 * the project cannot be redeployed in place, it says to upload the source
 * again instead of offering a redeploy that would be declined, and when the
 * project would refuse that upload too, that Other sources must be turned on
 * first.
 */
export function serviceLinkRedeployMessage(
  change: ServiceLinkChange,
  environments: Pick<EnvironmentResponse, 'name'>[],
  redeployable = true,
  uploadAccepted = true
): { title: string; description: string } {
  const verb = change.kind === 'linked' ? 'linked' : 'unlinked'
  const effect =
    change.kind === 'linked'
      ? 'Its connection variables reach your app on its next deployment.'
      : 'Its connection variables stay in the running app until its next deployment.'
  const names = environments.map((environment) => environment.name)
  const where =
    names.length === 0
      ? ''
      : !redeployable
        ? uploadAccepted
          ? ' Upload the source again to apply the change now.'
          : ' It runs an uploaded archive, which this service accepts only while Other sources is on in its settings. Turn it on (or ask an administrator to), then upload the source again to apply the change now.'
        : names.length === 1
          ? ` Redeploy ${names[0]} to apply the change now.`
          : ` Redeploy ${names.length} environments (${names.join(', ')}) to apply the change now.`
  return {
    title: change.appName
      ? `${change.serviceName} was ${verb} ${change.kind === 'linked' ? 'to' : 'from'} ${change.appName}`
      : `${change.serviceName} was ${verb}`,
    description: `${effect}${where}`,
  }
}

export type RedeployOutcome = {
  environment: string
  failed?: string
  /** Set when the deployment waits for a second person's approval. */
  held?: { requestId?: number; toast: ApprovalRequiredToast }
  /** Why this environment was not redeployed, when it was not. */
  skipped?: string
}

/** The API calls a redeploy makes; injectable so the routing can be tested. */
export type RedeployApi = {
  getDeployment: typeof getDeployment
  triggerProjectPipeline: typeof triggerProjectPipeline
  deployFromImage: typeof deployFromImage
  deployFromStatic: typeof deployFromStatic
  rollbackToDeployment: typeof rollbackToDeployment
}

export const sdkRedeployApi: RedeployApi = {
  getDeployment,
  triggerProjectPipeline,
  deployFromImage,
  deployFromStatic,
  rollbackToDeployment,
}

/** States whose image the server runs again as it is. */
const REUSABLE_STATES = ['completed', 'deployed', 'stopped']

/**
 * Redeploy one deployment with the same source it was built from. Resolves to
 * the reason it could not be redeployed, or `undefined` once it was started.
 */
export async function redeployDeployment(
  api: RedeployApi,
  projectId: number,
  projectSourceType: SourceType,
  deployment: DeploymentResponse
): Promise<string | undefined> {
  const plan = deploymentRedeployPlan(deployment, projectSourceType)
  const environmentId = deployment.environment_id
  switch (plan.kind) {
    case 'git':
      await api.triggerProjectPipeline({
        path: { id: projectId },
        body: {
          branch: deployment.branch,
          commit: deployment.commit_hash,
          tag: deployment.tag,
          environment_id: environmentId,
        },
        throwOnError: true,
      })
      return undefined
    case 'docker_image': {
      // An uploaded image is in no registry, so its name cannot be pulled:
      // the server runs the image it stored once more, with the variables of
      // today.
      if (deployment.metadata?.imageUploadedLocally) {
        if (!REUSABLE_STATES.includes(deployment.status)) {
          return 'it runs an uploaded image; upload it again'
        }
        await api.rollbackToDeployment({
          path: { project_id: projectId, deployment_id: deployment.id },
          throwOnError: true,
        })
        return undefined
      }
      const imageRef = deployment.metadata?.externalImageRef
      if (!imageRef) return 'its image reference is unknown'
      await api.deployFromImage({
        path: { project_id: projectId, environment_id: environmentId },
        body: {
          ...historicalImageRuntime(deployment.metadata),
          image_ref: imageRef,
        },
        throwOnError: true,
      })
      return undefined
    }
    case 'static_files':
      if (!plan.staticBundleId) return 'its static bundle is no longer stored'
      await api.deployFromStatic({
        path: { project_id: projectId, environment_id: environmentId },
        body: {
          static_bundle_id: plan.staticBundleId,
          health_check_path: deployment.metadata?.healthCheckPath,
        },
        throwOnError: true,
      })
      return undefined
    case 'unsupported':
      return plan.sourceType === 'uploaded_source'
        ? 'it was deployed from an uploaded archive; upload it again'
        : 'it has no reusable source to rebuild from'
  }
}

/** How long to wait for the live deployments before offering the action anyway. */
const REDEPLOYABILITY_DEADLINE_MS = 4000

/**
 * What the console can do for the live deployments of `environments`:
 *
 * - `redeploy`: at least one can be redeployed in place (or this cannot be
 *   told, see below).
 * - `upload`: every one was made from an uploaded archive, which the console
 *   cannot rebuild, so the source has to be uploaded again.
 * - `no-source`: none can be rebuilt in place and at least one is a manual or
 *   external deployment, which has nothing to rebuild from and nothing to
 *   upload. The redeploy itself says so, for each environment on its own
 *   (an uploaded archive among them is told to upload again); sending the user
 *   to an upload, or to a new-deployment dialog for the project's default
 *   source, would hide that.
 *
 * Decided from each environment's current deployment, the way the redeploy
 * itself decides ({@link deploymentRedeployPlan}), not from the project's
 * source type: a project's type is its primary source, not a restriction, so a
 * manual project can run an image or a Git ref, and a Git project can hold an
 * uploaded archive.
 *
 * It answers as soon as one environment is known to be redeployable, and gives
 * up waiting after a few seconds. When a deployment cannot be read, there is
 * nothing to decide, or the lookup is too slow, this says `redeploy`: the
 * redeploy itself reports why an environment was skipped, and withholding the
 * action on a failed read would regress working projects.
 */
export type RedeployAvailability = 'redeploy' | 'upload' | 'no-source'

export async function redeployAvailability(
  projectId: number,
  projectSourceType: SourceType,
  environments: EnvironmentResponse[],
  api: Pick<RedeployApi, 'getDeployment'> = sdkRedeployApi,
  deadlineMs = REDEPLOYABILITY_DEADLINE_MS
): Promise<RedeployAvailability> {
  if (environments.length === 0) return 'redeploy'
  const controller = new AbortController()
  return new Promise<RedeployAvailability>((resolve) => {
    let uploads = 0
    let withoutSource = 0
    const finish = (availability: RedeployAvailability) => {
      clearTimeout(timer)
      // Stop reads that are still waiting: the answer is known.
      controller.abort()
      resolve(availability)
    }
    // A lookup that never answers must not hold back the confirmation that
    // depends on it; without an answer the action is offered, as for a failed
    // read.
    const timer = setTimeout(() => finish('redeploy'), deadlineMs)
    for (const environment of environments) {
      void api
        .getDeployment({
          path: {
            project_id: projectId,
            deployment_id: environment.current_deployment_id as number,
          },
          signal: controller.signal,
          throwOnError: true,
        })
        .then(({ data: deployment }) => {
          const plan = deploymentRedeployPlan(deployment, projectSourceType)
          if (plan.kind !== 'unsupported') return finish('redeploy')
          if (plan.sourceType === 'uploaded_source') uploads += 1
          else withoutSource += 1
          if (uploads + withoutSource < environments.length) return
          finish(withoutSource === 0 ? 'upload' : 'no-source')
        })
        .catch(() => finish('redeploy'))
    }
  })
}

/**
 * Whether the console should offer to redeploy rather than send the user to
 * upload the source again: false only when every live deployment was made
 * from an uploaded archive. See {@link redeployAvailability}.
 */
export async function canRedeployAnyInPlace(
  projectId: number,
  projectSourceType: SourceType,
  environments: EnvironmentResponse[],
  api: Pick<RedeployApi, 'getDeployment'> = sdkRedeployApi,
  deadlineMs = REDEPLOYABILITY_DEADLINE_MS
): Promise<boolean> {
  return (
    (await redeployAvailability(
      projectId,
      projectSourceType,
      environments,
      api,
      deadlineMs
    )) !== 'upload'
  )
}

/**
 * Redeploy the current deployment of every environment returned by
 * {@link environmentsToRedeploy}, each from its own source (commit, image or
 * static bundle), so only the environment variables change. Reports each API failure without losing successful outcomes; environments that cannot be redeployed are reported as
 * skipped rather than failing the rest.
 */
export async function redeployCurrentDeployments(
  projectId: number,
  projectSourceType: SourceType,
  environments: EnvironmentResponse[],
  api: RedeployApi = sdkRedeployApi,
  completed: Set<number> = new Set()
): Promise<RedeployOutcome[]> {
  const outcomes: RedeployOutcome[] = []
  for (const environment of environmentsToRedeploy(environments)) {
    if (completed.has(environment.id)) continue
    try {
      const { data: deployment } = await api.getDeployment({
        path: {
          project_id: projectId,
          deployment_id: environment.current_deployment_id as number,
        },
        throwOnError: true,
      })
      const skipped = await redeployDeployment(
        api,
        projectId,
        projectSourceType,
        deployment
      )
      outcomes.push({
        environment: environment.name,
        skipped,
      })
      if (!skipped) completed.add(environment.id)
    } catch (error) {
      if (isApprovalRequired(error)) {
        // Recorded, and it runs once approved: asking again would only ask
        // for the same thing twice.
        outcomes.push({
          environment: environment.name,
          held: {
            requestId: approvalRequestId(error),
            toast: approvalRequiredToast(error),
          },
        })
        completed.add(environment.id)
        continue
      }
      const failed =
        (error as { detail?: string })?.detail ??
        (error instanceof Error ? error.message : 'Request failed')
      outcomes.push({
        environment: environment.name,
        failed,
      })
    }
  }
  return outcomes
}

/** Fetch a project's environments for {@link environmentsToRedeploy}. */
export async function fetchProjectEnvironments(
  projectId: number
): Promise<EnvironmentResponse[]> {
  const { data } = await getEnvironments({
    path: { project_id: projectId },
    throwOnError: true,
  })
  return data
}

/** One line summarising a redeploy for a toast. */
export function redeploySummary(outcomes: RedeployOutcome[]): {
  started: number
  message: string
} {
  const started = outcomes.filter(
    (outcome) => !outcome.skipped && !outcome.failed && !outcome.held
  )
  const skipped = outcomes.filter((outcome) => outcome.skipped)
  const parts: string[] = outcomes
    .filter((o) => o.failed)
    .map((o) => `${o.environment} redeploy failed: ${o.failed}`)
  if (started.length > 0) {
    parts.push(
      started.length === 1
        ? `Redeploying ${started[0].environment}`
        : `Redeploying ${started.length} environments`
    )
  }
  for (const { environment, held } of outcomes) {
    if (!held) continue
    const request =
      held.requestId === undefined ? '' : ` (request #${held.requestId})`
    parts.push(
      `${environment} is redeployed once another administrator approves it${request}`
    )
  }
  for (const outcome of skipped) {
    parts.push(`${outcome.environment} not redeployed: ${outcome.skipped}`)
  }
  return {
    started: started.length,
    message: parts.join('. ') || 'Nothing to redeploy',
  }
}

type RedeployNotify = {
  info: (
    title: string,
    options: {
      description: string
      duration: number
      action?: { label: string; onClick: () => void }
    }
  ) => void
  success: (message: string) => void
  warning: (message: string) => void
}

/**
 * Say how a redeploy went. One that waits for a second person's approval has
 * not failed: it is announced like any other held change, with the way to the
 * request, unless another environment did fail.
 */
export function notifyRedeploy(
  outcomes: RedeployOutcome[],
  notify: RedeployNotify
): void {
  const { started, message } = redeploySummary(outcomes)
  const held = outcomes.find((outcome) => outcome.held)?.held?.toast
  if (held && !outcomes.some((outcome) => outcome.failed)) {
    notify.info(held.title, {
      description: message,
      duration: 10_000,
      action: {
        label: held.actionLabel,
        onClick: () => window.location.assign(held.actionPath),
      },
    })
  } else if (started > 0) notify.success(message)
  else notify.warning(message)
}

/**
 * Toast variant of the redeploy prompt, for places where a link changes on
 * a page that is not the project's (the service's own page). Says nothing
 * extra when the project has nothing deployed yet.
 */
export async function toastRedeployAfterLinkChange(
  project: {
    id: number
    name: string
    source_type: SourceType
    allow_alternate_sources?: boolean | null
  },
  change: ServiceLinkChange,
  notify: RedeployNotify & { error: (message: string) => void }
): Promise<void> {
  let environments: EnvironmentResponse[]
  try {
    environments = await fetchProjectEnvironments(project.id)
  } catch {
    notify.warning(
      `${project.name}: the service was ${change.kind}. Running apps retain their old connection variables until redeployed. Open the project's deployments to apply the change.`
    )
    return
  }
  const targets = environmentsToRedeploy(environments)
  if (targets.length === 0) return
  const redeployable = await canRedeployAnyInPlace(
    project.id,
    project.source_type,
    targets
  )
  const uploadAccepted = acceptsSourceArchive(project)
  const { description } = serviceLinkRedeployMessage(
    change,
    targets,
    redeployable,
    uploadAccepted
  )
  if (!redeployable) {
    // Nothing the toast could start: the source has to be uploaded again from
    // the project (once Other sources is on, if it is off), so it only says so.
    const next = uploadAccepted
      ? 'upload the source to apply'
      : 'turn on Other sources to apply'
    notify.info(`${project.name}: ${next}`, {
      description,
      duration: 20_000,
    })
    return
  }
  const completed = new Set<number>()
  notify.info(`${project.name}: redeploy to apply`, {
    description,
    duration: 20_000,
    action: {
      label: 'Redeploy now',
      onClick: () => {
        redeployCurrentDeployments(
          project.id,
          project.source_type,
          environments,
          sdkRedeployApi,
          completed
        )
          .then((outcomes) => notifyRedeploy(outcomes, notify))
          .catch((error: unknown) =>
            notify.error(
              `Failed to start the redeploy of ${project.name}: ${
                (error as { detail?: string })?.detail ??
                (error instanceof Error ? error.message : 'unknown error')
              }`
            )
          )
      },
    },
  })
}
