// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type {
  DeploymentJobResponse,
  DeploymentResponse,
  ProjectResponse,
} from '@/api/client'
import {
  getDeploymentJobsQueryKey,
  getLastDeploymentQueryKey,
  getProjectBySlugQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { SampleDeployTracker } from './SampleDeployTracker'

const project = {
  id: 42,
  name: 'hello-temps',
  slug: 'hello-temps',
  source_type: 'manual',
} as unknown as ProjectResponse

const JOBS = [
  {
    id: 1,
    job_id: 'pull',
    job_type: 'PullExternalImageJob',
    status: 'success',
  },
  { id: 2, job_id: 'run', job_type: 'DeployImageJob', status: 'running' },
] as unknown as DeploymentJobResponse[]

function deployment(
  overrides: Partial<DeploymentResponse> = {}
): DeploymentResponse {
  return {
    id: 9,
    project_id: project.id,
    environment_id: 3,
    status: 'running',
    is_current: false,
    created_at: 1_700_000_000_000,
    url: 'hello-temps-1.example.test',
    environment: {
      id: 3,
      name: 'Production',
      slug: 'production',
      domains: ['hello-temps-production.example.test'],
    },
    ...overrides,
  } as DeploymentResponse
}

function render(
  lastDeployment: DeploymentResponse | null,
  answers = 1
): string {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  client.setQueryData(
    getProjectBySlugQueryKey({ path: { slug: project.slug } }),
    project
  )
  // Each stored answer counts as one poll of the "wait for a first deployment"
  // budget, like a refetch would.
  for (let i = 0; i < answers; i++) {
    client.setQueryData(
      getLastDeploymentQueryKey({ path: { id: project.id } }),
      { deployment: lastDeployment }
    )
  }
  client.setQueryData(
    getDeploymentJobsQueryKey({
      path: { project_id: project.id, deployment_id: 9 },
    }),
    { jobs: JOBS, total: JOBS.length }
  )
  const markup = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <SampleDeployTracker projectSlug={project.slug} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  return markup
}

/** Render with the last-deployment read failed `errorCount` times. */
function renderFailedRead(errorCount: number): string {
  // `retryOnMount: false` keeps a cached failure from being reported as a
  // fresh pending fetch in the (non-fetching) server render.
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, retryOnMount: false } },
  })
  client.setQueryData(
    getProjectBySlugQueryKey({ path: { slug: project.slug } }),
    project
  )
  const queryKey = getLastDeploymentQueryKey({ path: { id: project.id } })
  client
    .getQueryCache()
    .build(client, {
      queryKey,
      queryFn: () => Promise.reject(new Error('unreachable')),
    })
    .setState({
      status: 'error',
      fetchStatus: 'idle',
      error: new Error('unreachable'),
      errorUpdateCount: errorCount,
      errorUpdatedAt: Date.now(),
    })
  const markup = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <SampleDeployTracker projectSlug={project.slug} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  return markup
}

describe('SampleDeployTracker', () => {
  test('a failed deployment read ends the wait with a visible error and a retry', () => {
    const markup = renderFailedRead(1)
    expect(markup).toContain('Could not read the deployment status')
    expect(markup).toContain('Check again')
    expect(markup).toContain('Deploy the sample image')
  })

  test('a paused app is not said to be deploying, and a resumed one is live', () => {
    const paused = render(deployment({ status: 'paused' }))
    expect(paused).toContain('Paused')
    expect(paused).toContain('Open deployment')
    expect(paused).not.toContain('Deploying')
    expect(render(deployment({ status: 'deployed' }))).toContain(
      'Your first app is live'
    )
  })

  test('keeps waiting while a just-started deployment is not visible yet', () => {
    const markup = render(null)
    expect(markup).not.toContain('No deployment has started yet')
    expect(markup).not.toContain('Deploy the sample image')
  })

  test('explains an empty project once the bounded wait is over', () => {
    const markup = render(null, 5)
    expect(markup).toContain('No deployment has started yet')
    expect(markup).toContain('Deploy the sample image')
  })

  test('shows a stopped deployment with a retry instead of indefinite progress', () => {
    const markup = render(deployment({ status: 'stopped' }))
    expect(markup).toContain('Stopped')
    expect(markup).toContain('Retry deployment')
    expect(markup).not.toContain('Loading deployment progress')
  })
  test('shows progress and a link to the logs while deploying', () => {
    const markup = render(deployment({ status: 'running' }))
    expect(markup).toContain('Deploying')
    expect(markup).toContain('Download the image<span class="sr-only"> (done)')
    expect(markup).toContain(
      'Start your app<span class="sr-only"> (in progress)'
    )
    expect(markup).toContain('href="/projects/hello-temps/deployments/9"')
    expect(markup).not.toContain('Your first app is live')
  })

  test('shows the live URL and next steps once completed', () => {
    const markup = render(deployment({ status: 'completed', is_current: true }))
    expect(markup).toContain('Your first app is live')
    expect(markup).toContain(
      'href="https://hello-temps-production.example.test"'
    )
    expect(markup).toContain('Add a custom domain')
    expect(markup).toContain('href="/projects/hello-temps/domains"')
    expect(markup).toContain('Add a database')
    expect(markup).toContain('Connect Git')
    expect(markup).toContain('href="/setup"')
  })

  test('explains an image pull failure and offers a retry', () => {
    const markup = render(
      deployment({
        status: 'failed',
        cancelled_reason:
          'Failed to pull image nginx:alpine: toomanyrequests: rate limit',
      })
    )
    expect(markup).toContain('The image could not be downloaded')
    expect(markup).toContain('toomanyrequests')
    expect(markup).toContain('Retry deployment')
    expect(markup).toContain('Open deployment logs')
  })

  test('explains Docker being unreachable', () => {
    const markup = render(
      deployment({
        status: 'failed',
        cancelled_reason:
          'Cannot connect to the Docker daemon at unix:///var/run/docker.sock',
      })
    )
    expect(markup).toContain('Docker is not reachable from Temps')
    expect(markup).toContain('Start Docker')
  })
})
