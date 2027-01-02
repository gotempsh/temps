// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { setDefaultProject } from '../../config/resolve-project.js'
import {
  promptText,
  promptConfirm,
  promptSelect,
  promptNumber,
  type SelectOption,
} from '../../ui/prompts.js'
import { withSpinner } from '../../ui/spinner.js'
import {
  success,
  error as printError,
  newline,
  icons,
  colors,
  keyValue,
  header,
  info,
  warning,
} from '../../ui/output.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { createProject, getPublicRepository } from '../../api/sdk.gen.js'
import type { RepositoryResponse, SourceType } from '../../api/types.gen.js'
import {
  DELIVERY_PROVIDER_CHOICES,
  parseDeliveryProviderChoice,
  type DeliveryProviderChoice,
} from './cloudflare-capability.js'

/** Print a failure and make the command exit non-zero (scripts rely on it). */
function error(message: string): void {
  printError(message)
  process.exitCode = 1
}

/**
 * One environment variable to seed a new project with.
 *
 * `is_secret` marks the value write-only: temps stores it encrypted and never
 * returns the plaintext again, so it can be replaced but never read back.
 */
interface ProjectEnvVar {
  key: string
  value: string
  is_secret: boolean
}
import { describeEnvValue, readEnvFile, findEnvFiles } from '../../lib/env-file.js'

// Shared utilities (extracted to avoid duplication with setup wizard)
import {
  selectGitConnection,
  selectRepository,
  selectBranch,
  detectAndSelectPreset,
  findRepositoryByName,
  fetchGitConnections,
} from '../../lib/git-connection.js'
import { selectStorageServices } from '../../lib/service-setup.js'
import { fetchPresetSlugs, unknownPresetMessage } from '../../lib/preset-slugs.js'
import { CREATE_PROJECT_EXTRA } from './field-flags.js'
import { parseApiAccess } from './deployment-access.js'
import type { CreateProjectRequest } from '../../api/types.gen.js'

interface CreateOptions {
  /** Read from CREATE_PROJECT_EXTRA's flags at the start of `create`. */
  extra?: Partial<CreateProjectRequest>
  name?: string
  branch?: string
  directory?: string
  preset?: string
  connection?: string
  repo?: string
  yes?: boolean
  // Manual (non-git) deployment mode
  manual?: boolean
  sourceType?: string
  image?: string
  port?: string
  // The app runs elsewhere; Temps only receives its telemetry.
  external?: boolean
  deliveryProvider?: string
  apiAccess?: string
}

// Manual deployment methods (non-git). Mirrors the web ManualProjectConfigurator.
const MANUAL_SOURCE_TYPES: {
  value: Exclude<SourceType, 'git'>
  name: string
  description: string
}[] = [
  {
    value: 'manual',
    name: 'Flexible (Recommended)',
    description: 'Deploy via Docker images, static files, or Git - switch anytime',
  },
  {
    value: 'docker_image',
    name: 'Docker Image Only',
    description: 'Locked to Docker image deployments only',
  },
  {
    value: 'static_files',
    name: 'Static Files Only',
    description: 'Locked to static file deployments only',
  },
]

/**
 * Splits a repository path into owner and name.
 *
 * Splitting on the LAST slash rather than requiring exactly two segments is
 * what makes nested GitLab groups work: `acme/infra/platform/my-repo`
 * is owner `acme/infra/platform`, name `my-repo`. That matches how the
 * API stores it (repo_owner / repo_name) and how the provider lists it.
 * Requiring exactly two segments rejected every repo in a subgroup, even
 * though the backend supported them.
 */
export function parseRepoPath(repo: string): { owner: string; name: string } | null {
  const lastSlash = repo.lastIndexOf('/')
  if (lastSlash <= 0 || lastSlash === repo.length - 1) return null
  return { owner: repo.slice(0, lastSlash), name: repo.slice(lastSlash + 1) }
}

/**
 * A service for an app that runs outside Temps: never deployed, labelled
 * External, and fed through an analytics ingest key.
 */
async function createExternalProject(options: CreateOptions, skipPrompts: boolean): Promise<void> {
  let projectName = options.name
  if (!projectName) {
    if (skipPrompts) {
      error('A name is required for an external service. Pass --name <name> when using --yes.')
      return
    }
    projectName = await promptText({
      message: 'Service name',
      required: true,
      validate: (v) => (v.length >= 2 ? true : 'Name must be at least 2 characters'),
    })
  }
  const project = await withSpinner('Creating service...', async () => {
    const { data, error: apiError } = await createProject({
      client,
      body: {
        name: projectName,
        hosting: 'external',
        // Required by the API, unused: Temps never builds this project.
        preset: 'dockerfile',
        directory: './',
        main_branch: 'main',
        source_type: 'manual',
        automatic_deploy: false,
        storage_service_ids: [],
        ...options.extra,
      },
    })
    if (apiError || !data) {
      throw new Error(getErrorMessage(apiError) || 'Failed to create project')
    }
    return data
  })
  newline()
  header(`${icons.check} Service Created`)
  keyValue('Slug', project.slug)
  keyValue('Hosting', 'external (runs outside Temps, never deployed)')
  newline()
  info(`Send its analytics: bunx @temps-sdk/cli analytics keys create --project ${project.slug}`)
}

export async function create(options: CreateOptions): Promise<void> {
  options = { ...options, extra: await CREATE_PROJECT_EXTRA.read(options) }
  // Validate before auth so a typo fails fast instead of after the wizard.
  if (options.apiAccess !== undefined) {
    try {
      options.extra = { ...options.extra, deployment_api_access: parseApiAccess(options.apiAccess) }
    } catch (invalid) {
      error(`Invalid --api-access "${options.apiAccess}": ${getErrorMessage(invalid)}`)
      process.exitCode = 1
      return
    }
  }
  let deliveryProvider: DeliveryProviderChoice | undefined
  if (options.deliveryProvider !== undefined) {
    deliveryProvider = parseDeliveryProviderChoice(options.deliveryProvider)
    if (!deliveryProvider) {
      error(
        `Invalid --delivery-provider "${options.deliveryProvider}". Use one of: ${DELIVERY_PROVIDER_CHOICES.join(', ')}`
      )
      process.exitCode = 1
      return
    }
  }

  await requireAuth()
  await setupClient()

  const skipPrompts = options.yes ?? false

  newline()
  console.log(colors.bold(`${icons.sparkles} Create New Project`))
  console.log(colors.muted('─'.repeat(40)))
  newline()

  if (options.external) {
    await createExternalProject(options, skipPrompts)
    return
  }

  // Determine deployment method. Manual mode skips git connection/repo/branch/preset.
  const manualRequested =
    options.manual === true ||
    options.sourceType !== undefined ||
    options.image !== undefined ||
    options.port !== undefined

  let manualSourceType: Exclude<SourceType, 'git'> | undefined

  if (manualRequested) {
    if (options.sourceType) {
      const match = MANUAL_SOURCE_TYPES.find((t) => t.value === options.sourceType)
      if (!match) {
        error(
          `Invalid --source-type "${options.sourceType}". Use one of: ${MANUAL_SOURCE_TYPES.map((t) => t.value).join(', ')}`
        )
        return
      }
      manualSourceType = match.value
    } else {
      // --manual / --image / --port with no explicit source type defaults to flexible
      manualSourceType = 'manual'
    }
  } else if (!skipPrompts && !options.repo && !options.connection) {
    // Interactive: let the user pick git vs a manual method upfront.
    const choice = await promptSelect<'git' | Exclude<SourceType, 'git'>>({
      message: 'How do you want to deploy this project?',
      choices: [
        {
          name: 'Git Repository',
          value: 'git',
          description: 'Connect a repo - builds and deploys on every push',
        },
        ...MANUAL_SOURCE_TYPES.map((t) => ({
          name: t.name,
          value: t.value,
          description: t.description,
        })),
      ],
    })
    if (choice !== 'git') {
      manualSourceType = choice
    }
  }

  if (manualSourceType) {
    await createManualProject(options, manualSourceType, skipPrompts, deliveryProvider)
    return
  }

  if (options.extra?.is_public_repo) {
    await createPublicRepoProject(options, skipPrompts, deliveryProvider)
    return
  }

  try {
    // Step 1: Select Git Connection
    let connection
    if (options.connection) {
      // Resolve connection by ID
      const connections = await fetchGitConnections()
      const connId = parseInt(options.connection, 10)
      connection = connections.find((c) => c.id === connId)
      if (!connection) {
        error(`Git connection with ID ${options.connection} not found.`)
        return
      }
      info(`Using git connection: ${connection.account_name}`)
    } else if (options.repo && skipPrompts) {
      // Auto-find the connection that has this repo
      const parsed = parseRepoPath(options.repo)
      if (!parsed) {
        error('Repository must be in owner/name format (e.g., myorg/myrepo or mygroup/subgroup/myrepo)')
        return
      }
      const connections = await fetchGitConnections()
      for (const conn of connections) {
        const repo = await findRepositoryByName(conn.id, parsed.owner, parsed.name)
        if (repo) {
          connection = conn
          info(`Auto-selected git connection: ${conn.account_name}`)
          break
        }
      }
      if (!connection) {
        error(`Repository "${options.repo}" not found in any git connection.`)
        return
      }
    } else {
      connection = await selectGitConnection()
    }
    if (!connection) {
      error('No git connection selected. Please set up a git provider first.')
      return
    }

    // Step 2: Select Repository
    let repository
    if (options.repo) {
      // Parse owner/name, tolerating nested groups (mygroup/subgroup/myrepo)
      const parsed = parseRepoPath(options.repo)
      if (!parsed) {
        error('Repository must be in owner/name format (e.g., myorg/myrepo or mygroup/subgroup/myrepo)')
        return
      }
      repository = await findRepositoryByName(connection.id, parsed.owner, parsed.name)
      if (!repository) {
        error(`Repository "${options.repo}" not found in connection "${connection.account_name}".`)
        return
      }
      info(`Using repository: ${repository.owner}/${repository.name}`)
    } else {
      repository = await selectRepository(connection.id)
    }
    if (!repository) {
      error('No repository selected.')
      return
    }

    // Step 3: Select Branch
    let branch: string
    if (options.branch) {
      branch = options.branch
      info(`Using branch: ${branch}`)
    } else {
      branch = await selectBranch(connection.id, repository)
    }

    // Step 4: Detect and Select Preset
    let preset: string
    let directory: string
    if (options.preset) {
      preset = options.preset
      directory = options.directory || './'
      info(`Using preset: ${preset}, directory: ${directory}`)
    } else {
      const detected = await detectAndSelectPreset(repository.id, branch)
      preset = detected.preset
      directory = detected.directory
    }

    // Step 5: Configure Project Name
    let projectName: string
    if (options.name) {
      projectName = options.name
      info(`Using project name: ${projectName}`)
    } else {
      projectName = await configureProjectName(repository, directory)
    }

    // Step 6: Select Storage Services (skip with --yes)
    const serviceIds = skipPrompts ? [] : await selectStorageServices()

    // Step 7: Configure Environment Variables (skip with --yes)
    const envVars = skipPrompts ? [] : await configureEnvironmentVariables()

    // Step 8: Create the Project
    const project = await withSpinner('Creating project...', async () => {
      const { data, error: apiError } = await createProject({
        client,
        body: {
          name: projectName,
          main_branch: branch,
          directory: directory,
          preset: preset,
          repo_name: repository.name,
          repo_owner: repository.owner,
          git_url: repository.clone_url || repository.ssh_url || '',
          git_provider_connection_id: connection.id,
          automatic_deploy: true,
          source_type: 'git',
          storage_service_ids: serviceIds,
          environment_variables: envVars.length > 0 ? envVars : undefined,
          ...(deliveryProvider && { delivery_provider: deliveryProvider }),
          ...options.extra,
        },
      })

      if (apiError || !data) {
        throw new Error(getErrorMessage(apiError) || 'Failed to create project')
      }

      return data
    })

    // Display success
    newline()
    header(`${icons.check} Project Created Successfully`)
    newline()

    keyValue('ID', project.id)
    keyValue('Name', project.name)
    keyValue('Slug', project.slug)
    keyValue('Repository', `${repository.owner}/${repository.name}`)
    keyValue('Branch', project.main_branch)
    keyValue('Directory', project.directory)
    keyValue('Preset', preset)
    if (serviceIds.length > 0) {
      keyValue('Services', `${serviceIds.length} linked`)
    }
    if (envVars.length > 0) {
      keyValue('Environment Variables', `${envVars.length} configured`)
    }

    newline()

    // Ask if user wants to set as default (auto-set with --yes)
    if (skipPrompts) {
      await setDefaultProject(project.slug)
      success(`Default project set to "${project.slug}"`)
    } else {
      const setDefault = await promptConfirm({
        message: 'Set as default project?',
        default: true,
      })

      if (setDefault) {
        await setDefaultProject(project.slug)
        success(`Default project set to "${project.slug}"`)
      }
    }

    newline()
    info(`View your project: temps projects show ${project.slug}`)
    info(`Deploy your project: temps deploy -p ${project.slug}`)
  } catch (err) {
    error(getErrorMessage(err))
  }
}

/**
 * `--port` of a manual service: a port, or `none` for an app that serves no
 * web page. `null` when it is neither.
 */
export function parseManualPort(value: string): { port?: number } | null {
  if (value === 'none') return {}
  const port = Number(value)
  return Number.isInteger(port) && port >= 1 && port <= 65535 ? { port } : null
}

/** Provider slug the public-repository API knows for a clone URL, or null for other hosts. */
export function publicRepoProvider(gitUrl: string): 'github' | 'gitlab' | null {
  let host: string
  try {
    host = new URL(gitUrl).hostname.toLowerCase()
  } catch {
    return null
  }
  if (host === 'github.com' || host === 'www.github.com') return 'github'
  if (host === 'gitlab.com' || host === 'www.gitlab.com') return 'gitlab'
  return null
}

/** Whether a clone URL's path names `owner/name` (ignoring case, a `.git` suffix and a trailing slash). */
export function gitUrlMatchesRepo(gitUrl: string, owner: string, name: string): boolean {
  let path: string
  try {
    path = new URL(gitUrl).pathname
  } catch {
    return false
  }
  const normalized = path.replace(/^\/+|\/+$/g, '').replace(/\.git$/i, '')
  return normalized.toLowerCase() === `${owner}/${name}`.toLowerCase()
}

/** The default branch of a public repository; throws with the flag to use when it cannot be found. */
async function resolvePublicDefaultBranch(gitUrl: string, owner: string, name: string): Promise<string> {
  const provider = publicRepoProvider(gitUrl)
  if (!provider) {
    throw new Error('Cannot look up the default branch on this host; pass --branch <name>.')
  }
  const { data, error: apiError } = await getPublicRepository({
    client,
    path: { provider, owner, repo: name },
  })
  if (apiError || !data?.default_branch) {
    throw new Error(
      `Could not read the default branch of ${owner}/${name} on ${provider} (${getErrorMessage(apiError) || 'no branch reported'}); pass --branch <name>.`
    )
  }
  return data.default_branch
}

/**
 * Public repository flow (`--is-public-repo`): the repository is cloned from
 * its URL, so no git connection is looked up or required.
 */
async function createPublicRepoProject(
  options: CreateOptions,
  skipPrompts: boolean,
  deliveryProvider: DeliveryProviderChoice | undefined
): Promise<void> {
  try {
    if (!options.repo) {
      error('--is-public-repo needs --repo <owner/name>.')
      process.exitCode = 1
      return
    }
    const parsed = parseRepoPath(options.repo)
    if (!parsed) {
      error('Repository must be in owner/name format (e.g., myorg/myrepo or mygroup/subgroup/myrepo)')
      process.exitCode = 1
      return
    }
    if (options.connection) {
      warning('--connection is ignored: a public repository is cloned without a git connection.')
    }
    let preset = options.preset
    if (!preset) {
      if (skipPrompts) {
        error('--is-public-repo with --yes needs --preset (see `temps presets list`).')
        process.exitCode = 1
        return
      }
      const slugs = await fetchPresetSlugs()
      preset = slugs
        ? await promptSelect({ message: 'Build preset', choices: slugs.map((slug) => ({ name: slug, value: slug })) })
        : await promptText({ message: 'Build preset slug (see `temps presets list`)', required: true })
    }
    const problem = unknownPresetMessage(preset, await fetchPresetSlugs())
    if (problem) {
      error(problem)
      process.exitCode = 1
      return
    }

    const projectName = options.name ?? (await promptText({ message: 'Project name', required: true }))
    const directory = options.directory || './'
    const gitUrl = options.extra?.git_url || `https://github.com/${parsed.owner}/${parsed.name}.git`
    if (options.extra?.git_url && !gitUrlMatchesRepo(gitUrl, parsed.owner, parsed.name)) {
      error(`--git-url does not point at ${parsed.owner}/${parsed.name}; use the clone URL of the repository given with --repo.`)
      return
    }
    // An explicit --branch wins; otherwise ask for the repository's default branch.
    const branch = options.branch ?? (await resolvePublicDefaultBranch(gitUrl, parsed.owner, parsed.name))
    info(`Using public repository: ${parsed.owner}/${parsed.name} (${branch}), preset: ${preset}`)

    const project = await withSpinner('Creating project...', async () => {
      const { data, error: apiError } = await createProject({
        client,
        body: {
          name: projectName,
          main_branch: branch,
          directory,
          preset,
          repo_name: parsed.name,
          repo_owner: parsed.owner,
          git_url: gitUrl,
          is_public_repo: true,
          automatic_deploy: true,
          source_type: 'git',
          ...(deliveryProvider && { delivery_provider: deliveryProvider }),
          ...options.extra,
        },
      })
      if (apiError || !data) {
        throw new Error(getErrorMessage(apiError) || 'Failed to create project')
      }
      return data
    })

    newline()
    header(`${icons.check} Project Created Successfully`)
    newline()
    keyValue('ID', project.id)
    keyValue('Name', project.name)
    keyValue('Slug', project.slug)
    keyValue('Repository', `${parsed.owner}/${parsed.name} (public)`)
    keyValue('Branch', project.main_branch)
    keyValue('Preset', preset)
    newline()
    if (skipPrompts) {
      await setDefaultProject(project.slug)
      success(`Default project set to "${project.slug}"`)
    }
    info(`Deploy your project: temps deploy -p ${project.slug}`)
  } catch (err) {
    error(getErrorMessage(err))
  }
}

/**
 * Manual (non-git) project creation flow.
 *
 * Mirrors the web ManualProjectConfigurator: pick a deployment method
 * (flexible / docker_image / static_files), optionally a Docker image and
 * port, then storage services and environment variables.
 */
async function createManualProject(
  options: CreateOptions,
  sourceType: Exclude<SourceType, 'git'>,
  skipPrompts: boolean,
  deliveryProvider: DeliveryProviderChoice | undefined
): Promise<void> {
  const methodMeta = MANUAL_SOURCE_TYPES.find((t) => t.value === sourceType)!
  info(`Deployment method: ${methodMeta.name}`)

  try {
    // Step 1: Project name
    let projectName: string
    if (options.name) {
      projectName = options.name
      info(`Using project name: ${projectName}`)
    } else if (skipPrompts) {
      error('Project name is required. Pass --name when using --yes.')
      return
    } else {
      newline()
      projectName = await promptText({
        message: 'Project name',
        required: true,
        validate: (v) => (v.length >= 2 ? true : 'Name must be at least 2 characters'),
      })
    }

    // Step 2: Docker image (only for flexible/docker_image, always optional)
    let dockerImage: string | undefined
    if (sourceType === 'manual' || sourceType === 'docker_image') {
      if (options.image) {
        dockerImage = options.image
        info(`Using Docker image: ${dockerImage}`)
      } else if (!skipPrompts) {
        const entered = await promptText({
          message: 'Docker image (optional, e.g. nginx:latest or ghcr.io/org/image:tag)',
          required: false,
        })
        dockerImage = entered.trim() || undefined
      }
    }

    // Step 3: Application port
    let port: number | undefined
    if (options.port) {
      const parsed = parseManualPort(options.port)
      if (!parsed) {
        error(`Invalid --port "${options.port}". Must be a number between 1 and 65535, or "none".`)
        return
      }
      port = parsed.port
      info(port ? `Using port: ${port}` : 'No web port is set: only one the image declares is used')
    } else if (skipPrompts) {
      port = 3000
    } else {
      port = await promptNumber(
        sourceType === 'docker_image' ? 'Container port' : 'Application port',
        { default: 3000, min: 1, max: 65535 }
      )
    }

    // Step 4: Storage services (skip with --yes)
    const serviceIds = skipPrompts ? [] : await selectStorageServices()

    // Step 5: Environment variables (skip with --yes)
    const envVars = skipPrompts ? [] : await configureEnvironmentVariables()

    // Step 6: Create the project. project_type mirrors the web configurator.
    const projectType = sourceType === 'static_files' ? 'static' : 'docker'

    const project = await withSpinner('Creating project...', async () => {
      const { data, error: apiError } = await createProject({
        client,
        body: {
          name: projectName,
          preset: 'dockerfile',
          directory: './',
          main_branch: 'main',
          source_type: sourceType,
          project_type: projectType,
          automatic_deploy: false,
          exposed_port: port,
          storage_service_ids: serviceIds,
          environment_variables: envVars.length > 0 ? envVars : undefined,
          ...(deliveryProvider && { delivery_provider: deliveryProvider }),
          ...options.extra,
        },
      })

      if (apiError || !data) {
        throw new Error(getErrorMessage(apiError) || 'Failed to create project')
      }

      return data
    })

    // Display success
    newline()
    header(`${icons.check} Project Created Successfully`)
    newline()

    keyValue('ID', project.id)
    keyValue('Name', project.name)
    keyValue('Slug', project.slug)
    keyValue('Deployment Method', methodMeta.name)
    if (dockerImage) {
      keyValue('Docker Image', `${dockerImage} ${colors.muted('(deploy with the command below)')}`)
    }
    keyValue('Port', port)
    if (serviceIds.length > 0) {
      keyValue('Services', `${serviceIds.length} linked`)
    }
    if (envVars.length > 0) {
      keyValue('Environment Variables', `${envVars.length} configured`)
    }

    newline()

    // Ask if user wants to set as default (auto-set with --yes)
    if (skipPrompts) {
      await setDefaultProject(project.slug)
      success(`Default project set to "${project.slug}"`)
    } else {
      const setDefault = await promptConfirm({
        message: 'Set as default project?',
        default: true,
      })

      if (setDefault) {
        await setDefaultProject(project.slug)
        success(`Default project set to "${project.slug}"`)
      }
    }

    newline()
    info(`View your project: temps projects show ${project.slug}`)
    if (sourceType === 'static_files') {
      info(`Deploy static files: temps deploy:static -p ${project.slug} --path <path>`)
    } else {
      const imageHint = dockerImage ?? '<image>'
      info(`Deploy a Docker image: temps deploy:image -p ${project.slug} --image ${imageHint}`)
      if (sourceType === 'manual') {
        info(`Or deploy static files: temps deploy:static -p ${project.slug} --path <path>`)
      }
    }
  } catch (err) {
    error(getErrorMessage(err))
  }
}

/**
 * Step 5: Configure Project Name
 */
async function configureProjectName(
  repository: RepositoryResponse,
  directory: string
): Promise<string> {
  // Generate default name from repo and directory
  let defaultName = repository.name

  // If directory is not root, append it
  if (directory && directory !== './' && directory !== '.' && directory !== 'root') {
    const cleanDir = directory.replace(/^\.\//, '').replace(/\//g, '-').replace(/[^a-zA-Z0-9-]/g, '')
    if (cleanDir) {
      defaultName = `${repository.name}-${cleanDir}`
    }
  }

  newline()
  return await promptText({
    message: 'Project name',
    default: defaultName,
    required: true,
    validate: (v) => (v.length >= 2 ? true : 'Name must be at least 2 characters'),
  })
}

/**
 * Step 7: Configure Environment Variables
 */
async function configureEnvironmentVariables(): Promise<ProjectEnvVar[]> {
  newline()

  const addEnvVars = await promptConfirm({
    message: 'Add environment variables?',
    default: false,
  })

  if (!addEnvVars) {
    return []
  }

  const envVars: ProjectEnvVar[] = []

  // Check for .env files in the current directory
  const envFiles = findEnvFiles()

  // Build method choices
  const methodChoices: SelectOption<string>[] = []

  if (envFiles.length > 0) {
    methodChoices.push({
      name: `Import from file (${envFiles.join(', ')} found)`,
      value: 'file',
      description: 'Load variables from a .env file',
    })
  }

  methodChoices.push(
    {
      name: 'Enter manually',
      value: 'manual',
      description: 'Type key-value pairs one by one',
    },
    {
      name: 'Specify file path',
      value: 'path',
      description: 'Provide a custom path to a .env file',
    },
  )

  const method = methodChoices.length === 1
    ? 'manual'
    : await promptSelect({ message: 'How to add variables?', choices: methodChoices })

  if (method === 'file' || method === 'path') {
    let filePath: string

    if (method === 'file') {
      if (envFiles.length === 1) {
        filePath = envFiles[0]!
      } else {
        filePath = await promptSelect({
          message: 'Select .env file',
          choices: envFiles.map((f) => ({ name: f, value: f })),
        })
      }
    } else {
      filePath = await promptText({
        message: 'Path to .env file',
        default: '.env',
        required: true,
      })
    }

    const parsed = readEnvFile(filePath)

    if (!parsed || Object.keys(parsed).length === 0) {
      warning(`No variables found in ${filePath}`)
    } else {
      const entries = Object.entries(parsed)
      newline()
      info(`Found ${entries.length} variable(s) in ${colors.bold(filePath)}:`)
      newline()

      // Values are never shown, not even their start: this runs before the
      // user says whether they are secrets.
      for (const [key, value] of entries) {
        keyValue(`  ${key}`, colors.muted(describeEnvValue(value)))
      }

      newline()
      const confirm = await promptConfirm({
        message: `Import ${entries.length} variable(s)?`,
        default: true,
      })

      if (confirm) {
        const importAsSecret = await promptConfirm({
          message: 'Mark these as secrets? (write-only: stored encrypted, never shown again)',
          default: false,
        })

        for (const [key, value] of entries) {
          envVars.push({ key, value, is_secret: importAsSecret })
        }
        success(`Imported ${entries.length} variable(s) from ${filePath}`)
      }
    }
  }

  // Manual entry (either as primary method or to add more after file import)
  if (method === 'manual' || envVars.length > 0) {
    const shouldAddManual = method === 'manual' || await promptConfirm({
      message: 'Add more variables manually?',
      default: false,
    })

    if (shouldAddManual) {
      let addMore = true
      while (addMore) {
        newline()
        const key = await promptText({
          message: 'Variable name (e.g., DATABASE_URL)',
          required: true,
          validate: (v) => {
            if (!v) return 'Variable name is required'
            if (!/^[A-Z_][A-Z0-9_]*$/i.test(v)) {
              return 'Variable name must start with a letter or underscore and contain only letters, numbers, and underscores'
            }
            return true
          },
        })

        const value = await promptText({
          message: `Value for ${key}`,
          required: true,
        })

        const isSecret = await promptConfirm({
          message: `Is ${key} a secret? (write-only: stored encrypted, never shown again)`,
          default: false,
        })

        envVars.push({ key, value, is_secret: isSecret })

        addMore = await promptConfirm({
          message: 'Add another variable?',
          default: false,
        })
      }
    }
  }

  return envVars
}
