// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  addServicePlugin,
  createProject,
  deployFromImage,
  getDeployment,
  getEnvironments,
  getProjectBySlug,
  reservePluginService,
  updateProjectDeploymentConfig,
} from '@/api/client/sdk.gen'
import type { AddedServicePluginResponse } from '@/api/client/types.gen'
import { firstDeployPhase } from './first-deploy'

/** The most characters a service's name can have. */
export const PLUGIN_SERVICE_NAME_MAX = 63

/** The port a plugin listens on unless another one is given. */
export const PLUGIN_DEFAULT_PORT = 8080

/**
 * The engines a plugin can be given a database of. A plugin keeps its data
 * there, not in its container: every update replaces the container.
 */
export const PLUGIN_DATABASE_ENGINES = [
  'postgres',
  'mariadb',
  'mongodb',
  'redis',
] as const

export type PluginDatabaseEngine = (typeof PLUGIN_DATABASE_ENGINES)[number]

/** An engine's name as it is written. */
export const PLUGIN_DATABASE_ENGINE_NAMES: Record<
  PluginDatabaseEngine,
  string
> = {
  postgres: 'PostgreSQL',
  mariadb: 'MariaDB',
  mongodb: 'MongoDB',
  redis: 'Redis',
}

export function isPluginDatabaseEngine(
  value: unknown
): value is PluginDatabaseEngine {
  return (PLUGIN_DATABASE_ENGINES as readonly unknown[]).includes(value)
}

/**
 * Where a plugin keeps its data: nowhere Temps knows of, a managed service
 * created with the plugin's service, or one that already exists (a cluster,
 * a service on another node), which the plugin's service is linked to.
 */
export type PluginDatabase =
  | { kind: 'none' }
  | { kind: 'new'; engine: PluginDatabaseEngine }
  | { kind: 'existing'; serviceId: number; name: string }

/** The name of the managed service created for a plugin's service. */
export function pluginDatabaseName(serviceName: string): string {
  return `${serviceName}-db`
}

/**
 * What the server cannot create an engine without. It chooses the database
 * name and user of the others itself; MongoDB is refused without both. They
 * are named after the plugin's service, with no character a name cannot have.
 */
export function pluginDatabaseParameters(
  engine: PluginDatabaseEngine,
  serviceName: string
): Record<string, string> | undefined {
  if (engine !== 'mongodb') return undefined
  const named = serviceName.replace(/[^a-z0-9]+/g, '_')
  return { database: named, username: named }
}

function sameDatabase(one: PluginDatabase, other: PluginDatabase): boolean {
  if (one.kind === 'new' && other.kind === 'new')
    return one.engine === other.engine
  if (one.kind === 'existing' && other.kind === 'existing')
    return one.serviceId === other.serviceId
  return one.kind === other.kind
}

/** A database choice in words, as the end of "was created …". */
function databaseInWords(database: PluginDatabase, serviceName: string) {
  if (database.kind === 'new')
    return `with the ${PLUGIN_DATABASE_ENGINE_NAMES[database.engine]} database ${pluginDatabaseName(serviceName)}`
  if (database.kind === 'existing')
    return `linked to the service ${database.name}`
  return 'without a database'
}

/**
 * The command that adds a plugin from this image, for a terminal. A service
 * name, a port or a database that the command would not choose on its own
 * is passed to it, so it adds the plugin a form with these choices would. A
 * choice that is not a valid one yet is left out.
 *
 * A service that was created already is named by its id, with the name it
 * must have: an id is one service on one server, and a terminal may be
 * connected to another, where the same id is another service. The command
 * refuses a service of another name. A database is set when a service is
 * created and is not passed again. A port is passed only when it is not the
 * one the service was last set to, and the command sets the service to it.
 */
export function pluginImageCommand(
  image?: string,
  choices: {
    name?: string
    port?: number
    database?: PluginDatabase
    /** The service the image is deployed to, once it exists. */
    service?: { id: number; name: string; port?: number }
  } = {}
): string {
  const named = image?.trim()
  const command = [`temps plugin add --image ${named ? named : '<image>'}`]
  const port = choices.port
  const portGiven =
    port !== undefined && Number.isInteger(port) && port >= 1 && port <= 65535
  const service = choices.service
  if (service !== undefined) {
    command.push(`--project ${service.id}`, `--name ${service.name}`)
    if (portGiven && port !== service.port) command.push(`--port ${port}`)
    return command.join(' ')
  }
  const name = choices.name?.trim() ?? ''
  if (
    name.length <= PLUGIN_SERVICE_NAME_MAX &&
    /^[a-z0-9]([a-z0-9-]*[a-z0-9])?$/.test(name) &&
    name !== pluginServiceName(named ?? '')
  )
    command.push(`--name ${name}`)
  if (portGiven && port !== PLUGIN_DEFAULT_PORT) command.push(`--port ${port}`)
  const database = choices.database
  if (database?.kind === 'new') command.push(`--database ${database.engine}`)
  // By id: a service's name is not what the command looks it up by.
  if (database?.kind === 'existing')
    command.push(`--database-service ${database.serviceId}`)
  return command.join(' ')
}

/** Whether an image reference names exact content, not a tag that can move. */
export function imagePinnedByDigest(image: string): boolean {
  return /@sha256:[0-9a-f]{64}$/.test(image.trim())
}

/**
 * A service name for an image: the last part of its repository, without the
 * tag or digest. "registry.example.com/acme/reports:1.2.0" is "reports".
 * Empty when the image names nothing a service can be called.
 */
export function pluginServiceName(image: string): string {
  const repository = image
    .trim()
    .replace(/@.*$/, '')
    .replace(/:[^/:]*$/, '')
  return (repository.split('/').pop() ?? '')
    .toLowerCase()
    .replace(/[^a-z0-9-]+/g, '-')
    .replace(/^-+|-+$/g, '')
}

/** The first twelve characters of an image's content, as Docker prints it. */
export function shortImageId(imageId: string): string {
  return imageId.replace(/^sha256:/, '').slice(0, 12)
}

/**
 * The image of a build, in words: its reference and the content that
 * reference resolved to when Temps recorded it ("the image x (content y)"),
 * or "an uploaded image (content y)" for one uploaded from a client. A tag
 * can be moved; the content is what was deployed. Empty when the build is
 * not from an image.
 */
export function imageWithContent(
  image: string | null | undefined,
  imageId: string | null | undefined
): string {
  const content = imageId ? `content ${shortImageId(imageId)}` : ''
  // An image uploaded from a client has no reference, only its content.
  if (!image) return content ? `an uploaded image (${content})` : ''
  return content ? `the image ${image} (${content})` : `the image ${image}`
}

export type PluginImageStep = 'service' | 'deploy' | 'live' | 'add'

/** What adding a plugin from an image does, in the order it does it. */
export const PLUGIN_IMAGE_STEPS: { step: PluginImageStep; label: string }[] = [
  { step: 'service', label: 'Create the service' },
  { step: 'deploy', label: 'Deploy the image' },
  { step: 'live', label: 'Wait until it is live' },
  { step: 'add', label: 'Add it as a plugin' },
]

/**
 * The steps of a run, in words: the first one also says what it sets up for
 * the plugin's data.
 */
export function pluginImageSteps(database: PluginDatabase = { kind: 'none' }) {
  const service =
    database.kind === 'new'
      ? 'Create the service and its database'
      : database.kind === 'existing'
        ? 'Create the service and link its database'
        : 'Create the service'
  return PLUGIN_IMAGE_STEPS.map((entry) =>
    entry.step === 'service' ? { ...entry, label: service } : entry
  )
}

export interface PluginImageValues {
  image: string
  /** Name of the service that is created. */
  name: string
  /** The port the plugin listens on. */
  port: number
  /**
   * Where the plugin keeps its data. It is set up with the service, in the
   * request that creates it, so the image's first run already has it.
   */
  database: PluginDatabase
}

/**
 * What a run has done so far. A run that failed is tried again with the same
 * object, so a service that was created is not created twice and an image
 * that is live is not deployed again.
 */
export interface PluginImageProgress {
  name?: string
  projectId?: number
  projectSlug?: string
  /** The port the service was last told to route to. */
  port?: number
  /** The database the service was created with. */
  database?: PluginDatabase
  environmentId?: number
  image?: string
  deploymentId?: number
  live?: boolean
}

/**
 * A refusal this flow decides itself. It carries a problem's `title` and
 * `detail`, so it is announced and shown like a refusal from the server.
 */
export class PluginImageError extends Error {
  readonly title: string
  readonly detail: string
  constructor(title: string, detail: string) {
    super(detail)
    this.name = 'PluginImageError'
    this.title = title
    this.detail = detail
  }
}

export interface PluginImageWait {
  /** Milliseconds between two looks at the deployment. */
  pollMs: number
  /** Milliseconds after which a deployment that is not live is given up on. */
  timeoutMs: number
  sleep: (milliseconds: number) => Promise<void>
}

const DEFAULT_WAIT: PluginImageWait = {
  pollMs: 2_000,
  timeoutMs: 10 * 60 * 1_000,
  sleep: (milliseconds) =>
    new Promise((resolve) => setTimeout(resolve, milliseconds)),
}

export interface AddedPluginFromImage {
  added: AddedServicePluginResponse
  projectSlug: string
  deploymentId: number
}

/**
 * Create a service for a plugin's image, with the database it keeps its data
 * in when one is chosen, deploy the image, wait until it is live and add the
 * service as a plugin. `progress` is filled as it goes and
 * read first, so calling this again after a failure continues where it
 * stopped.
 */
export async function addPluginFromImage(
  values: PluginImageValues,
  progress: PluginImageProgress,
  onStep: (step: PluginImageStep, progress: PluginImageProgress) => void,
  wait: PluginImageWait = DEFAULT_WAIT
): Promise<AddedPluginFromImage> {
  const report = (step: PluginImageStep) => onStep(step, { ...progress })
  // Another name is another service: nothing done so far belongs to it.
  if (progress.name !== values.name) {
    for (const key of Object.keys(progress) as (keyof PluginImageProgress)[])
      delete progress[key]
    progress.name = values.name
  }
  // Another image is deployed to the service that was made.
  if (progress.image !== values.image) {
    progress.image = values.image
    progress.deploymentId = undefined
    progress.live = undefined
  }

  if (progress.projectId === undefined || progress.projectSlug === undefined) {
    report('service')
    // A plugin's image is never deployed over a service that merely shares
    // its name.
    const existing = await getProjectBySlug({ path: { slug: values.name } })
    if (existing.data)
      throw new PluginImageError(
        'A service with this name exists',
        `A service named ${values.name} already exists. Choose another name, or deploy the image to that service and add it under "From a service".`
      )
    const database = values.database
    const parameters =
      database.kind === 'new'
        ? pluginDatabaseParameters(database.engine, values.name)
        : undefined
    const created = (
      await createProject({
        body: {
          name: values.name,
          preset: 'dockerfile',
          directory: './',
          main_branch: 'main',
          source_type: 'docker_image',
          project_type: 'docker',
          automatic_deploy: false,
          exposed_port: values.port,
          // In the same request as the service: the server creates both or
          // neither, and the image's first run has the database's variables.
          ...(database.kind === 'new'
            ? {
                managed_services: [
                  {
                    name: pluginDatabaseName(values.name),
                    service_type: database.engine,
                    ...(parameters ? { parameters } : {}),
                  },
                ],
              }
            : {}),
          ...(database.kind === 'existing'
            ? { storage_service_ids: [database.serviceId] }
            : {}),
        },
        throwOnError: true,
      })
    ).data
    progress.projectId = created.id
    progress.projectSlug = created.slug
    progress.port = values.port
    progress.database = database
  }
  const projectId = progress.projectId
  const projectSlug = progress.projectSlug

  // A database is set up with the service and is not changed from here: a
  // try that asks for another one says where that is done, instead of adding
  // the plugin with a database it was not asked to have.
  const made = progress.database ?? { kind: 'none' }
  if (!sameDatabase(made, values.database))
    throw new PluginImageError(
      'The service has another database',
      `The service ${projectSlug} was created ${databaseInWords(made, values.name)}. Choose that again to continue with it, change what is linked under the service's Storage, or choose another service name to start over.`
    )

  // A port corrected after a failed try belongs to the service that was
  // made, and only another deployment routes to it.
  if (progress.port !== values.port) {
    report('service')
    await updateProjectDeploymentConfig({
      path: { project_id: projectId },
      body: { exposedPort: values.port },
      throwOnError: true,
    })
    progress.port = values.port
    progress.deploymentId = undefined
    progress.live = undefined
  }

  if (progress.environmentId === undefined) {
    report('service')
    const environments = (
      await getEnvironments({
        path: { project_id: projectId },
        throwOnError: true,
      })
    ).data
    const environment =
      environments.find((entry) => entry.name === 'production') ??
      environments[0]
    if (!environment)
      throw new PluginImageError(
        'The service has no environment',
        `The service ${projectSlug} was created without an environment to deploy to. Open the service and add one, then try again.`
      )
    progress.environmentId = environment.id
  }
  const environmentId = progress.environmentId

  if (progress.deploymentId === undefined) {
    // Before the image runs, each time it is deployed: from here on the
    // service's deployment token opens nothing, so the plugin's code never
    // holds one that works, not even between its start and being added.
    // An earlier try is not taken at its word: the service may have been
    // given back since, and setting it aside again changes nothing. It is
    // part of setting the service up: a refusal is not a failed deployment.
    report('service')
    await reservePluginService({
      body: { project_id: projectId },
      throwOnError: true,
    })
    report('deploy')
    const started = (
      await deployFromImage({
        path: { project_id: projectId, environment_id: environmentId },
        // A plugin answers its health check on /health unless its manifest
        // says otherwise; an image deployment probes "/" by default.
        body: { image_ref: values.image, health_check_path: '/health' },
        throwOnError: true,
      })
    ).data
    progress.deploymentId = started.id
  }
  const deploymentId = progress.deploymentId

  if (!progress.live) {
    report('live')
    const deadline = Date.now() + wait.timeoutMs
    for (;;) {
      const deployment = (
        await getDeployment({
          path: { project_id: projectId, deployment_id: deploymentId },
          throwOnError: true,
        })
      ).data
      const phase = firstDeployPhase(deployment.status)
      if (phase === 'succeeded') break
      if (phase === 'failed') {
        // Trying again deploys the image again, to the same service.
        progress.deploymentId = undefined
        throw new PluginImageError(
          'The deployment did not become live',
          `Deployment ${deploymentId} of ${projectSlug} ended as ${deployment.status}${deployment.cancelled_reason ? `: ${deployment.cancelled_reason}` : ''}. Nothing was added as a plugin. Open the service to read its logs, then try again.`
        )
      }
      if (Date.now() >= deadline)
        throw new PluginImageError(
          'The deployment is not live yet',
          `Deployment ${deploymentId} of ${projectSlug} is still ${deployment.status}. Nothing was added as a plugin yet. Try again to keep waiting for it.`
        )
      await wait.sleep(wait.pollMs)
    }
    progress.live = true
  }

  report('add')
  const result = await addServicePlugin({
    // The deployment that was waited for: if another one became current
    // meanwhile, the server adds nothing instead of pinning that one.
    body: {
      project_id: projectId,
      environment_id: environmentId,
      deployment_id: deploymentId,
    },
  })
  if (result.error !== undefined || result.data === undefined) {
    // A conflict means the service runs another deployment by now, so the
    // one that was waited for can never be added: trying again deploys the
    // image again instead of offering the same deployment forever.
    if (result.response?.status === 409) {
      progress.deploymentId = undefined
      progress.live = undefined
    }
    throw result.error
  }
  return { added: result.data, projectSlug, deploymentId }
}
