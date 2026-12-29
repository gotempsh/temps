// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentResponse, ProjectResponse } from '@/api/client'
import { ElapsedTime } from '@/components/global/ElapsedTime'
import { ProjectFailureBanner } from '@/components/project/ProjectFailureBanner'
import { Button } from '@/components/ui/button'
import { useFirstDeployment } from '@/hooks/useFirstDeployment'
import { opensOnServerOnly } from '@/lib/deployment-url'
import { firstDeployPhase } from '@/lib/first-deploy'
import { Status } from '@temps-sdk/ds'
import { Link } from 'react-router'
import { DeploymentProgress } from './DeploymentProgress'
import { NetworkAddressOffer } from './NetworkAddressOffer'
import { OpenApp } from './OpenApp'

/**
 * What a project that has never been live shows first: what its first
 * deployment is doing, then one link that opens the app, or what went wrong
 * and what to do. Renders nothing for any other project.
 */
export function FirstDeployment({
  project,
  environmentId,
  showFailure = true,
}: {
  project: ProjectResponse
  /** The environment the page is about; every one when unset. */
  environmentId?: number
  /** Off where the page already says what failed. */
  showFailure?: boolean
}) {
  const { deployment } = useFirstDeployment(project)
  if (!deployment) return null
  if (
    environmentId !== undefined &&
    deployment.environment_id !== environmentId
  )
    return null
  switch (firstDeployPhase(deployment.status)) {
    case 'in_progress':
      return (
        <Panel title="Deploying your app" status="running">
          <DeploymentProgress deployment={deployment} />
          {/* Fixed while waiting, so the link works when it is done. */}
          {opensOnServerOnly(deployment) && <NetworkAddressOffer />}
          <Footer project={project} deployment={deployment} />
        </Panel>
      )
    case 'succeeded':
      return (
        <Panel title="Your app is live" status="ok">
          <OpenApp deployment={deployment} projectSlug={project.slug} />
          <Footer project={project} deployment={deployment} />
        </Panel>
      )
    case 'failed':
      return showFailure ? (
        <ProjectFailureBanner project={project} lastDeployment={deployment} />
      ) : null
    // The project's own status says it, where it is resumed too.
    case 'paused':
      return null
  }
}

function Panel({
  title,
  status,
  children,
}: {
  title: string
  status: 'running' | 'ok'
  children: React.ReactNode
}) {
  return (
    <section
      aria-labelledby="first-deployment-title"
      className="mb-4 space-y-4 rounded-lg border bg-card p-4 text-card-foreground sm:p-5"
    >
      <div className="flex flex-wrap items-center gap-3">
        <h2 id="first-deployment-title" className="text-base font-semibold">
          {title}
        </h2>
        <Status tone={status} label={status === 'ok' ? 'Live' : 'Deploying'} />
      </div>
      {children}
    </section>
  )
}

function Footer({
  project,
  deployment,
}: {
  project: ProjectResponse
  deployment: DeploymentResponse
}) {
  const live = firstDeployPhase(deployment.status) === 'succeeded'
  return (
    <div className="flex flex-wrap items-center gap-2 border-t pt-3">
      {live && (
        <>
          <Button variant="outline" size="sm" asChild>
            <Link to={`/projects/${project.slug}/domains`}>Add domain</Link>
          </Button>
          <Button variant="outline" size="sm" asChild>
            <Link to={`/projects/${project.slug}/environment-variables`}>
              Add variables
            </Link>
          </Button>
        </>
      )}
      <Button variant="ghost" size="sm" asChild>
        <Link to={`/projects/${project.slug}/deployments/${deployment.id}`}>
          View logs
        </Link>
      </Button>
      <span className="ml-auto text-xs text-muted-foreground">
        <ElapsedTime
          startedAt={deployment.started_at ?? deployment.created_at}
          endedAt={deployment.finished_at ?? undefined}
        />
      </span>
    </div>
  )
}
