// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { fakeVolumes, type FakeVolumesOptions } from '@/test/fake-volumes'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import {
  PluginImageError,
  addPluginFromImage,
  imagePinnedByDigest,
  imageWithContent,
  pluginImageCommand,
  pluginImageSteps,
  pluginServiceName,
  shortImageId,
  type PluginImageProgress,
  type PluginImageStep,
  type PluginImageWait,
} from './plugin-image'

afterEach(restoreAllMockApis)

const IMAGE = 'registry.example.com/acme/reports:1.2.0'
const DIGEST = `registry.example.com/acme/reports@sha256:${'a'.repeat(64)}`
// Without a volume, so most tests read as the steps every run has.
const VALUES = { image: IMAGE, name: 'reports', port: 8080, keepData: false }
const KEPT = { ...VALUES, keepData: true }

test('an image names its service, and only a digest names exact content', () => {
  expect(pluginServiceName(IMAGE)).toBe('reports')
  expect(pluginServiceName(DIGEST)).toBe('reports')
  expect(pluginServiceName(' localhost:5000/Audit_Export ')).toBe(
    'audit-export'
  )
  expect(pluginServiceName('registry.example.com/___:1')).toBe('')
  expect(pluginServiceName('')).toBe('')
  expect(imagePinnedByDigest(DIGEST)).toBe(true)
  expect(imagePinnedByDigest(IMAGE)).toBe(false)
  expect(imagePinnedByDigest('reports@sha256:abc')).toBe(false)
})

test('the terminal command names the image once one is given', () => {
  expect(pluginImageCommand()).toBe('temps plugin add --image <image>')
  expect(pluginImageCommand('  ')).toBe('temps plugin add --image <image>')
  expect(pluginImageCommand(` ${IMAGE} `)).toBe(
    `temps plugin add --image ${IMAGE}`
  )
})

test('the terminal command carries a name or port it would not choose itself', () => {
  // What the command chooses on its own is not repeated.
  expect(pluginImageCommand(IMAGE, { name: 'reports', port: 8080 })).toBe(
    `temps plugin add --image ${IMAGE}`
  )
  expect(pluginImageCommand(IMAGE, { name: 'audit-reports', port: 3000 })).toBe(
    `temps plugin add --image ${IMAGE} --name audit-reports --port 3000`
  )
  expect(pluginImageCommand(IMAGE, { name: 'reports', port: 3000 })).toBe(
    `temps plugin add --image ${IMAGE} --port 3000`
  )
  // A choice that is not valid yet is not put into a command.
  expect(
    pluginImageCommand(IMAGE, { name: 'Not A Name; rm', port: Number.NaN })
  ).toBe(`temps plugin add --image ${IMAGE}`)
  expect(pluginImageCommand(IMAGE, { name: '', port: 70000 })).toBe(
    `temps plugin add --image ${IMAGE}`
  )
  // A name as long as a service's can be is passed on; one character more
  // is a name the form refuses, so the command does not carry it either.
  expect(pluginImageCommand(IMAGE, { name: 'a'.repeat(63) })).toBe(
    `temps plugin add --image ${IMAGE} --name ${'a'.repeat(63)}`
  )
  expect(pluginImageCommand(IMAGE, { name: 'a'.repeat(64) })).toBe(
    `temps plugin add --image ${IMAGE}`
  )
})

test('the terminal command says when the plugin is given no volume', () => {
  // The command gives the plugin a volume on its own, as the form does.
  expect(pluginImageCommand(IMAGE, { keepData: true })).toBe(
    `temps plugin add --image ${IMAGE}`
  )
  expect(pluginImageCommand(IMAGE, { port: 3000, keepData: false })).toBe(
    `temps plugin add --image ${IMAGE} --port 3000 --no-data-volume`
  )
})

test('the volume is a step only of a run that makes one', () => {
  const steps = (keepData: boolean) =>
    pluginImageSteps(keepData).map(({ step }) => step)
  expect(steps(true)).toEqual(['service', 'data', 'deploy', 'live', 'add'])
  expect(steps(false)).toEqual(['service', 'deploy', 'live', 'add'])
})

test('an image is shown with the content it resolved to', () => {
  const id = `sha256:${'0123456789abcdef'.repeat(4)}`
  expect(shortImageId(id)).toBe('0123456789ab')
  expect(imageWithContent(IMAGE, id)).toBe(
    `the image ${IMAGE} (content 0123456789ab)`
  )
  expect(imageWithContent(IMAGE, null)).toBe(`the image ${IMAGE}`)
  // Uploaded from a client: no reference, only what it is.
  expect(imageWithContent(undefined, id)).toBe(
    'an uploaded image (content 0123456789ab)'
  )
  expect(imageWithContent(null, undefined)).toBe('')
})

/** No waiting between looks at a deployment, and a clock that can run out. */
const wait = (timeoutMs = 60_000): PluginImageWait => ({
  pollMs: 0,
  timeoutMs,
  sleep: async () => {},
})

interface Fake {
  /** A service of the chosen name already exists. */
  taken?: boolean
  /** The status each look at a deployment answers; the last one repeats. */
  statuses?: string[]
  /** Refusals of the add, one per attempt, before it is accepted. */
  refuseAdd?: Response[]
  /** Refusals to set the service aside, one per attempt. */
  refuseReserve?: Response[]
  /** The volumes and settings of the service's environment. */
  volumes?: FakeVolumesOptions
}

function temps(fake: Fake) {
  const bodies: Record<string, unknown> = {}
  let looks = 0
  let deployment = 41
  const refusals = [...(fake.refuseAdd ?? [])]
  const reserveRefusals = [...(fake.refuseReserve ?? [])]
  const environment = fakeVolumes(9, fake.volumes)
  const api = mockApi({
    ...environment.routes,
    'GET /projects/by-slug/reports': () =>
      fake.taken
        ? jsonResponse({ id: 3, name: 'reports', slug: 'reports' })
        : jsonResponse({ title: 'Not found' }, 404),
    'POST /projects': async (request) => {
      bodies.project = await request.json()
      return jsonResponse({ id: 7, name: 'reports', slug: 'reports' }, 201)
    },
    'PATCH /projects/7/deployment-config': async (request) => {
      bodies.config = await request.json()
      return jsonResponse({ id: 7, name: 'reports', slug: 'reports' })
    },
    'GET /projects/7/environments': () =>
      jsonResponse([
        { id: 10, name: 'staging' },
        { id: 9, name: 'production' },
      ]),
    'POST /projects/7/environments/9/deploy/image': async (request) => {
      bodies.deploy = await request.json()
      deployment += 1
      looks = 0
      return jsonResponse(
        { id: deployment, slug: `deploy-${deployment}`, project_id: 7 },
        202
      )
    },
    'GET /projects/7/deployments/42': () => look(42),
    'GET /projects/7/deployments/43': () => look(43),
    'POST /x/plugins/services/reserve': async (request) => {
      bodies.reserve = await request.json()
      return (
        reserveRefusals.shift() ??
        jsonResponse({ project_id: 7, message: 'Set aside.' })
      )
    },
    'POST /x/plugins/services': async (request) => {
      bodies.add = await request.json()
      return (
        refusals.shift() ??
        jsonResponse(
          {
            name: 'reports',
            version: '1.2.0',
            project_id: 7,
            environment_id: 9,
          },
          201
        )
      )
    },
  })
  function look(id: number) {
    const statuses = fake.statuses ?? ['completed']
    const status = statuses[Math.min(looks++, statuses.length - 1)]
    return jsonResponse({ id, status, cancelled_reason: null })
  }
  const posts = () =>
    api.calls.filter(({ method }) => method === 'POST').map(({ path }) => path)
  const writes = () =>
    api.calls
      .filter(({ method }) => method !== 'GET')
      .map(({ method, path }) => `${method} ${path}`)
  return { api, bodies, posts, writes, environment }
}

function run(progress: PluginImageProgress, values = VALUES, waiting = wait()) {
  const steps: PluginImageStep[] = []
  const result = addPluginFromImage(
    values,
    progress,
    (step) => {
      if (steps[steps.length - 1] !== step) steps.push(step)
    },
    waiting
  )
  return { steps, result }
}

test('an image becomes a service, is deployed, waited for and added, in that order', async () => {
  const server = temps({ statuses: ['pending', 'running', 'completed'] })
  const { steps, result } = run({})
  const { added, projectSlug, deploymentId } = await result

  expect(added.name).toBe('reports')
  expect(projectSlug).toBe('reports')
  expect(deploymentId).toBe(42)
  expect(steps).toEqual(['service', 'deploy', 'live', 'add'])
  // Set aside for a plugin before the image first runs in it, so the
  // service's deployment token never works for the plugin's code.
  expect(server.posts()).toEqual([
    '/projects',
    '/x/plugins/services/reserve',
    '/projects/7/environments/9/deploy/image',
    '/x/plugins/services',
  ])
  expect(server.bodies.reserve).toEqual({ project_id: 7 })
  expect(server.bodies.project).toMatchObject({
    name: 'reports',
    source_type: 'docker_image',
    project_type: 'docker',
    exposed_port: 8080,
    automatic_deploy: false,
  })
  // A plugin answers its health check on /health, not on "/".
  expect(server.bodies.deploy).toEqual({
    image_ref: IMAGE,
    health_check_path: '/health',
  })
  // The production environment, wherever it is listed.
  // The deployment that was waited for is the one that is added.
  expect(server.bodies.add).toEqual({
    project_id: 7,
    environment_id: 9,
    deployment_id: 42,
  })
})

test('an image is never deployed over a service that only shares its name', async () => {
  const server = temps({ taken: true })
  const failure = await run({}).result.catch((error: unknown) => error)
  expect(failure).toBeInstanceOf(PluginImageError)
  expect((failure as PluginImageError).title).toBe(
    'A service with this name exists'
  )
  expect((failure as PluginImageError).detail).toContain('From a service')
  expect(server.posts()).toEqual([])
})

test('a port corrected after a failed deployment is given to the service before it is deployed again', async () => {
  const server = temps({ statuses: ['failed'] })
  const progress: PluginImageProgress = {}
  await run(progress).result.catch(() => {})
  expect(server.bodies.config).toBeUndefined()

  await run(progress, { ...VALUES, port: 9090 }).result.catch(() => {})
  expect(server.bodies.config).toEqual({ exposedPort: 9090 })
  const writes = () =>
    server.api.calls
      .filter(({ method }) => method !== 'GET')
      .map(({ method, path }) => `${method} ${path}`)
  expect(writes()).toEqual([
    'POST /projects',
    'POST /x/plugins/services/reserve',
    'POST /projects/7/environments/9/deploy/image',
    'PATCH /projects/7/deployment-config',
    'POST /x/plugins/services/reserve',
    'POST /projects/7/environments/9/deploy/image',
  ])

  // The same port again changes nothing on the service.
  await run(progress, { ...VALUES, port: 9090 }).result.catch(() => {})
  expect(writes().filter((write) => write.startsWith('PATCH'))).toHaveLength(1)
})

test('a deployment that fails adds nothing, and trying again deploys to the same service', async () => {
  const server = temps({ statuses: ['running', 'failed'] })
  const progress: PluginImageProgress = {}
  const failure = await run(progress).result.catch((error: unknown) => error)
  expect((failure as PluginImageError).title).toBe(
    'The deployment did not become live'
  )
  expect((failure as PluginImageError).detail).toContain(
    'Deployment 42 of reports ended as failed'
  )
  expect(server.posts()).not.toContain('/x/plugins/services')
  // What was made is kept for the next try.
  expect(progress).toMatchObject({ projectId: 7, projectSlug: 'reports' })
  expect(progress.deploymentId).toBeUndefined()

  // The second deployment starts over; it fails the same way here, which is
  // enough to see what a retry sends. The service is set aside again before
  // the image runs again: it may have been given back since the first try,
  // and a plugin's code must never start with a deployment token that works.
  await run(progress).result.catch(() => {})
  expect(server.posts()).toEqual([
    '/projects',
    '/x/plugins/services/reserve',
    '/projects/7/environments/9/deploy/image',
    '/x/plugins/services/reserve',
    '/projects/7/environments/9/deploy/image',
  ])
})

test('a service that cannot be set aside for a plugin gets no image, and trying again asks for the same service', async () => {
  const server = temps({
    refuseReserve: [
      jsonResponse({ title: 'Plugin Service Reservation Not Saved' }, 503),
    ],
  })
  const progress: PluginImageProgress = {}
  const first = run(progress)
  const refused = await first.result.catch((error: unknown) => error)
  expect(refused).toMatchObject({
    title: 'Plugin Service Reservation Not Saved',
  })
  // It failed while the service was being set up: no image was deployed,
  // so the deployment is not the step shown as failed.
  expect(first.steps).toEqual(['service'])
  // Nothing ran in the service: its token still works, and that is safe
  // only while no plugin's code has started there.
  expect(server.posts()).toEqual(['/projects', '/x/plugins/services/reserve'])
  expect(progress.deploymentId).toBeUndefined()

  const { added } = await run(progress).result
  expect(added.name).toBe('reports')
  expect(server.posts()).toEqual([
    '/projects',
    '/x/plugins/services/reserve',
    '/x/plugins/services/reserve',
    '/projects/7/environments/9/deploy/image',
    '/x/plugins/services',
  ])
})

test('an add refused because another deployment took over deploys the image again on retry', async () => {
  const server = temps({
    refuseAdd: [
      jsonResponse({ title: 'Service Runs Another Deployment' }, 409),
    ],
  })
  const progress: PluginImageProgress = {}
  const refused = await run(progress).result.catch((error: unknown) => error)
  expect(refused).toMatchObject({ title: 'Service Runs Another Deployment' })
  // The deployment that was waited for is given up on.
  expect(progress.deploymentId).toBeUndefined()
  expect(progress.live).toBeUndefined()

  const again = run(progress)
  const { added, deploymentId } = await again.result
  expect(added.name).toBe('reports')
  expect(deploymentId).toBe(43)
  expect(again.steps).toEqual(['service', 'deploy', 'live', 'add'])
  expect(server.bodies.add).toEqual({
    project_id: 7,
    environment_id: 9,
    deployment_id: 43,
  })
})

test('a refused add is tried again without creating or deploying anything twice', async () => {
  const server = temps({
    refuseAdd: [
      jsonResponse(
        { title: 'Verification required', code: 'STEP_UP_REQUIRED' },
        403
      ),
    ],
  })
  const progress: PluginImageProgress = {}
  const refused = await run(progress).result.catch((error: unknown) => error)
  // The server's own problem is passed on untouched, so a verification
  // request is recognised.
  expect(refused).toMatchObject({ code: 'STEP_UP_REQUIRED' })
  expect(progress).toMatchObject({ deploymentId: 42, live: true })

  const again = run(progress)
  const { added } = await again.result
  expect(added.name).toBe('reports')
  expect(again.steps).toEqual(['add'])
  expect(server.posts()).toEqual([
    '/projects',
    '/x/plugins/services/reserve',
    '/projects/7/environments/9/deploy/image',
    '/x/plugins/services',
    '/x/plugins/services',
  ])
})

test('a deployment that is still not live is not given up on: trying again keeps waiting for it', async () => {
  const server = temps({ statuses: ['running'] })
  const progress: PluginImageProgress = {}
  const failure = await run(progress, VALUES, wait(0)).result.catch(
    (error: unknown) => error
  )
  expect((failure as PluginImageError).title).toBe(
    'The deployment is not live yet'
  )
  expect(progress.deploymentId).toBe(42)
  expect(server.posts()).toEqual([
    '/projects',
    '/x/plugins/services/reserve',
    '/projects/7/environments/9/deploy/image',
  ])
})

test('another image is deployed to the service that was made; another name starts over', async () => {
  const server = temps({})
  const progress: PluginImageProgress = {}
  await run(progress).result
  expect(progress.deploymentId).toBe(42)

  await run(progress, { ...VALUES, image: DIGEST }).result
  expect(progress.deploymentId).toBe(43)
  expect(server.posts().filter((path) => path === '/projects')).toHaveLength(1)
  expect(server.bodies.deploy).toMatchObject({ image_ref: DIGEST })

  const renamed: PluginImageProgress = { ...progress }
  await run(renamed, { ...VALUES, name: 'audit' }).result.catch(() => {})
  // Nothing made for the other name is reused: the service is looked up by
  // its new name first.
  expect(server.api.called('GET', '/projects/by-slug/audit')).toBe(true)
  expect(renamed.name).toBe('audit')
})

test('a plugin is given a volume for its files before its image first runs', async () => {
  const server = temps({})
  const { steps, result } = run({}, KEPT)
  await result

  expect(steps).toEqual(['service', 'data', 'deploy', 'live', 'add'])
  // The volume is attached before the first deployment, which mounts it: a
  // plugin never writes a file that its first update then discards.
  expect(server.writes()).toEqual([
    'POST /projects',
    'POST /x/plugins/services/reserve',
    'POST /internal/environments/9/volumes',
    'PUT /internal/environments/9/workload-mode',
    'PUT /internal/environments/9/volumes/1/attachment',
    'POST /projects/7/environments/9/deploy/image',
    'POST /x/plugins/services',
  ])
  expect(server.environment.volumes).toMatchObject([
    {
      name: 'data',
      retain_on_delete: true,
      attachment: { mount_path: '/data', read_only: false },
    },
  ])
  expect(server.environment.mode()).toBe('enforce')
})

test('without the volume nothing about volumes is asked or changed', async () => {
  const server = temps({})
  await run({}).result
  expect(
    server.api.calls.filter(({ path }) => path.startsWith('/internal/'))
  ).toEqual([])
})

test('a volume that cannot be set up deploys nothing, and the plugin can be added without one', async () => {
  const server = temps({ volumes: { replicas: 2 } })
  const progress: PluginImageProgress = {}
  const first = run(progress, KEPT)
  const failure = await first.result.catch((error: unknown) => error)

  expect(failure).toBeInstanceOf(PluginImageError)
  expect((failure as PluginImageError).title).toBe(
    'The volume for its files was not set up'
  )
  expect((failure as PluginImageError).detail).toContain('runs 2 replicas')
  expect((failure as PluginImageError).detail).toContain(
    'untick "Keep its files"'
  )
  expect(first.steps).toEqual(['service', 'data'])
  expect(server.posts()).not.toContain(
    '/projects/7/environments/9/deploy/image'
  )
  // Nothing is left attached that the deployment that follows cannot mount.
  expect(server.environment.volumes).toEqual([])
  expect(server.environment.mode()).toBe('legacy')

  const second = run(progress, VALUES)
  const { added } = await second.result
  expect(added.name).toBe('reports')
  expect(second.steps).toEqual(['service', 'deploy', 'live', 'add'])
  expect(server.environment.volumes).toEqual([])
})

test('trying again after a failed deployment does not set the volume up twice', async () => {
  const server = temps({ statuses: ['failed'] })
  const progress: PluginImageProgress = {}
  await run(progress, KEPT).result.catch(() => {})
  const before = server.api.calls.length
  const again = run(progress, KEPT)
  await again.result.catch(() => {})

  expect(again.steps).toEqual(['service', 'deploy', 'live'])
  expect(
    server.api.calls
      .slice(before)
      .filter(({ path }) => path.startsWith('/internal/'))
  ).toEqual([])
  expect(server.environment.volumes).toHaveLength(1)
})

test('a volume asked for after the image was deployed has the image deployed again', async () => {
  // Still starting when the wait runs out: the deployment is kept.
  const server = temps({ statuses: ['running'] })
  const progress: PluginImageProgress = {}
  await run(progress, VALUES, wait(-1)).result.catch(() => {})
  expect(progress.deploymentId).toBe(42)

  const again = run(progress, KEPT, wait(-1))
  await again.result.catch(() => {})
  // The deployment that runs without the volume would never mount it.
  expect(again.steps).toEqual(['service', 'data', 'deploy', 'live'])
  expect(progress.deploymentId).toBe(43)
  expect(server.environment.volumes).toHaveLength(1)
})
