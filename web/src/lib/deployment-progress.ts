// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentJobResponse, DeploymentResponse } from '@/api/client'

export type StepState = 'done' | 'active' | 'failed' | 'waiting'

export interface ProgressStep {
  id: string
  label: string
  state: StepState
  /** Said under the step while it runs, when it can take a while. */
  detail?: string
}

/**
 * What each job a deployment waits for does, in the words of someone who
 * has never deployed anything. Jobs that do not hold the app back (a
 * screenshot, a scan, cron jobs) are not steps of getting it live.
 */
const STEPS: Record<string, { label: string; detail?: string }> = {
  DownloadRepoJob: { label: 'Get your code' },
  PrepareSourceBundleJob: { label: 'Unpack your files' },
  BuildImageJob: {
    label: 'Build your app',
    detail:
      'The first build takes the longest: it downloads everything the app needs.',
  },
  PullExternalImageJob: {
    label: 'Download the image',
    detail: 'The first download can take a minute.',
  },
  VerifyLocalImageJob: { label: 'Check the image' },
  DeployStaticFromSourceJob: { label: 'Publish your files' },
  DeployStaticJob: { label: 'Publish your files' },
  DeployStaticBundleJob: { label: 'Publish your files' },
  DeployComposeJob: { label: 'Start your services' },
  DeployImageJob: {
    label: 'Start your app',
    detail: 'Temps waits until the app answers before sending visitors to it.',
  },
  MarkDeploymentCompleteJob: { label: 'Connect its address' },
}

function stepState(status: string): StepState {
  switch (status) {
    case 'success':
    case 'skipped':
      return 'done'
    case 'running':
      return 'active'
    case 'failure':
      return 'failed'
    // A cancelled job never ran: the step before it is what went wrong.
    default:
      return 'waiting'
  }
}

/**
 * The steps between "Deploy" and a live app, in the order they run. Between
 * two jobs nothing runs for a moment; the next one is shown as running then,
 * so there is always one thing going on.
 */
export function deploymentSteps(
  jobs: readonly Pick<
    DeploymentJobResponse,
    'job_id' | 'job_type' | 'status' | 'execution_order' | 'id'
  >[]
): ProgressStep[] {
  const steps = [...jobs]
    .sort(
      (a, b) =>
        (a.execution_order ?? a.id) - (b.execution_order ?? b.id) || a.id - b.id
    )
    .flatMap((job): ProgressStep[] => {
      const step = STEPS[job.job_type]
      return step
        ? [{ id: job.job_id, ...step, state: stepState(job.status) }]
        : []
    })
  if (steps.some((s) => s.state === 'active' || s.state === 'failed'))
    return steps
  const next = steps.findIndex((step) => step.state === 'waiting')
  return steps.map((step, index) =>
    index === next ? { ...step, state: 'active' } : step
  )
}

/**
 * Whether a deployment ended without the app ever being live. A `stopped` one
 * was live unless it never finished or a newer one overtook it, which leaves a
 * reason: Temps also stops a live deployment once the next one has replaced it.
 */
function neverLive(deployment: DeploymentResponse): boolean {
  switch (deployment.status) {
    case 'failed':
    case 'cancelled':
      return true
    case 'stopped':
      return !deployment.finished_at || !!deployment.cancelled_reason
    default:
      return false
  }
}

/** How long the page still introduces a new project's live app. */
const INTRODUCE_LIVE_MS = 24 * 60 * 60 * 1000

/**
 * The deployment a new project's page should be about: its newest one, while
 * nothing of the project has been live before. Once it is live, that stays
 * so for a day or until the next deployment, whichever comes first.
 */
export function firstDeployment(
  page: { deployments: DeploymentResponse[]; total: number } | undefined,
  now: number = Date.now()
): DeploymentResponse | undefined {
  if (!page || page.deployments.length === 0) return undefined
  // Older ones exist that this page does not hold: not a new project.
  if (page.total > page.deployments.length) return undefined
  const [newest, ...older] = [...page.deployments].sort((a, b) => b.id - a.id)
  if (!older.every(neverLive)) return undefined
  // Someone took it offline on purpose, after it was live: the project's own
  // status says so, and there is nothing to introduce.
  if (newest.status === 'paused') return undefined
  if (newest.status === 'completed' || newest.status === 'deployed') {
    const finished = newest.finished_at ?? newest.created_at
    if (now - new Date(finished).getTime() > INTRODUCE_LIVE_MS) return undefined
  }
  return newest
}
