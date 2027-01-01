// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Where `deploy:image`, `deploy:static` and `deploy:local-image` deploy to:
 * the project and the environment their flags (or the linked project) name.
 *
 * The API key may be limited to one environment. Such a key can start a
 * deployment there, but it may read neither the project nor the project's
 * list of environments, so nothing it names can be looked up. A numeric ID
 * needs no lookup: when the server refuses one (HTTP 403), the ID is used as
 * given and the deploy request itself, which names the project and the
 * environment together, says whether the key may use them.
 *
 * `--environment` takes a name first, and a name can be all digits. Its value
 * is used as an ID unseen only for a key whose scope refused the list: such a
 * key reaches one environment, so the ID is that one or the server refuses
 * it. For any other refusal, `--environment-id` says which one is meant.
 */

import { client, getErrorMessage } from '../../lib/api-client.js'
import { parseIntegerFlag } from '../../lib/command-kit.js'
import { resolveProjectSlug } from '../../config/resolve-project.js'
import { getEnvironments, getProject, getProjectBySlug } from '../../api/sdk.gen.js'
import type { EnvironmentResponse } from '../../api/types.gen.js'
import { promptSelect } from '../../ui/prompts.js'
import { startSpinner, succeedSpinner, failSpinner } from '../../ui/spinner.js'
import { info, colors, failure } from '../../ui/output.js'
import { environmentNotFound } from './environment-not-found.js'

export interface DeployTargetOptions {
  project?: string
  environment?: string
  environmentId?: string
  yes?: boolean
}

export interface DeployTarget {
  projectId: number
  /** The project's slug, or the numeric ID it was named by when the key may not read it. */
  projectName: string
  /** The project's slug, which links to it need, when the key may read it. */
  projectSlug?: string
  environmentId: number
  environmentName: string
}

/** The title of the server's answer to a request outside an API key's scope. */
const SCOPE_DENIED = 'API Key Scope Denied'

/** What to pass instead of a name the API key may not look up. */
const PASS_IDS =
  "Pass numeric IDs instead: the project's with --project and the environment's with --environment-id. An API key limited to one project or environment may not look them up by name."

/** Whether a 403 is about what the API key is limited to, not its permissions. */
export function scopeRefused(error: unknown): boolean {
  return !!error && typeof error === 'object' && 'title' in error && error.title === SCOPE_DENIED
}

/** Why a lookup answered HTTP 403, as the end of "Could not look up ...". */
export function refusal(error: unknown): string {
  const who = scopeRefused(error) ? "the API key's scope does not allow it" : 'the server refused it'
  return `${who} (${getErrorMessage(error)})`
}

/** A whole positive number, which can only be an ID where one is accepted. */
function numericId(value: string): number | undefined {
  if (!/^\d+$/.test(value)) return undefined
  const id = Number(value)
  return Number.isSafeInteger(id) && id > 0 ? id : undefined
}

/**
 * The environments API is expected to return an array, but has been observed
 * wrapped in `{ data: [...] }` or `{ environments: [...] }`. Normalizing here
 * means a wrapper-format response doesn't get silently treated as "no
 * environments" (which would then force production-or-first fallback).
 */
export function normalizeEnvironmentsResponse(envData: unknown): EnvironmentResponse[] {
  if (Array.isArray(envData)) {
    return envData as EnvironmentResponse[]
  }
  if (envData && typeof envData === 'object') {
    const wrapped = envData as Record<string, unknown>
    if (Array.isArray(wrapped.data)) {
      return wrapped.data as EnvironmentResponse[]
    }
    if (Array.isArray(wrapped.environments)) {
      return wrapped.environments as EnvironmentResponse[]
    }
  }
  return []
}

/** The project, or `null` once the reason there is none was printed. */
async function resolveProject(projectName: string): Promise<{ id: number; slug?: string } | null> {
  startSpinner('Fetching project details...')
  const id = numericId(projectName)
  try {
    const { data, error, response } =
      id === undefined
        ? await getProjectBySlug({ client, path: { slug: projectName } })
        : await getProject({ client, path: { id } })

    if (error || !data) {
      if (response?.status === 403) {
        if (id !== undefined) {
          succeedSpinner(`Using project ID ${id}: this API key may not read the project's details`)
          return { id }
        }
        failSpinner(`Could not look up project "${projectName}" by name: ${refusal(error)}`)
        info(PASS_IDS)
      } else if (response?.status === 404) {
        failSpinner(id === undefined ? `Project "${projectName}" not found` : `Project with ID "${projectName}" not found`)
      } else {
        failSpinner(`Could not look up project "${projectName}": ${getErrorMessage(error)}`)
      }
      return null
    }

    // Handle potential wrapped response
    const wrapped = (data as unknown as Record<string, unknown>).data
    const project = data.id === undefined && wrapped && typeof wrapped === 'object' ? (wrapped as typeof data) : data
    if (project.id === undefined) {
      failSpinner('Unexpected project response format')
      return null
    }
    succeedSpinner(`Found project: ${project.name || project.slug}`)
    return { id: project.id, slug: project.slug }
  } catch (err) {
    failSpinner('Failed to fetch project')
    throw err
  }
}

type EnvironmentChoice = Pick<DeployTarget, 'environmentId' | 'environmentName'>

/** The environment to deploy to, or `null` once the reason there is none was printed. */
async function resolveEnvironment(
  options: DeployTargetOptions,
  projectId: number,
  projectName: string
): Promise<EnvironmentChoice | null> {
  const flagId =
    options.environmentId === undefined
      ? undefined
      : parseIntegerFlag(options.environmentId, '--environment-id', 1)
  const { data, error, response } = await getEnvironments({ client, path: { project_id: projectId } })
  const environments = normalizeEnvironmentsResponse(data)

  // If environment ID is specified directly, use it without lookup
  if (flagId !== undefined) {
    const name = environments.find((e) => e.id === flagId)?.name
    return { environmentId: flagId, environmentName: name ?? `Environment #${flagId}` }
  }

  const named = options.environment
  const namedId = named === undefined ? undefined : numericId(named)

  if (error) {
    if (response?.status !== 403) {
      failure(`Could not list the environments of project "${projectName}": ${getErrorMessage(error)}`)
      return null
    }
    if (namedId !== undefined && scopeRefused(error)) {
      return { environmentId: namedId, environmentName: `Environment #${namedId}` }
    }
    failure(`Could not look up environment "${named ?? 'production'}" by name: ${refusal(error)}`)
    info(PASS_IDS)
    return null
  }

  if (environments.length === 0) {
    failure('No environments found for this project')
    info('Create an environment first or specify --environment-id directly')
    return null
  }

  let chosen: EnvironmentResponse | undefined
  if (named) {
    chosen = environments.find((e) => e.name === named) ?? environments.find((e) => e.id === namedId)
    if (!chosen) {
      failure(environmentNotFound(named, projectName, environments))
      return null
    }
  } else {
    const fallback = environments.find((e) => e.name === 'production') ?? environments[0]
    if (options.yes) {
      // Non-interactive: use production or first environment
      chosen = fallback
    } else {
      const selected = await promptSelect({
        message: 'Select environment',
        choices: environments.map((env) => ({
          name: env.name,
          value: String(env.id),
          description: env.is_preview ? 'Preview environment' : undefined,
        })),
        default: String(fallback?.id ?? ''),
      })
      chosen = environments.find((e) => String(e.id) === selected)
    }
  }
  if (!chosen) {
    failure('No environment selected')
    return null
  }
  return { environmentId: chosen.id, environmentName: chosen.name }
}

/**
 * Resolve the deploy target. `null` means there is none and the reason was
 * already printed as a failure, so the command only has to return.
 * `command` is the name the usage hint shows (`deploy:image`).
 */
export async function resolveDeployTarget(options: DeployTargetOptions, command: string): Promise<DeployTarget | null> {
  const resolved = await resolveProjectSlug(options.project)

  if (!resolved) {
    failure('No project specified')
    info(`Use: bunx @temps-sdk/cli ${command} --project <slug>`)
    info('Or link this directory: bunx @temps-sdk/cli link <slug>')
    return null
  }

  if (resolved.source !== 'flag') {
    info(`Using project ${colors.bold(resolved.slug)} (from ${resolved.source})`)
  }

  const project = await resolveProject(resolved.slug)
  if (!project) return null
  const projectName = project.slug ?? resolved.slug
  const environment = await resolveEnvironment(options, project.id, projectName)
  return environment && { projectId: project.id, projectName, projectSlug: project.slug, ...environment }
}
