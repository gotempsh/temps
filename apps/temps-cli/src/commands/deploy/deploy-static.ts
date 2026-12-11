// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth, config, credentials } from '../../config/store.js'
import { setupClient, client, normalizeApiUrl } from '../../lib/api-client.js'
import { resolveProjectSlug } from '../../config/resolve-project.js'
import { watchDeployment } from '../../lib/deployment-watcher.jsx'
import { getProjectBySlug, getProject, getEnvironments } from '../../api/sdk.gen.js'
import type { EnvironmentResponse } from '../../api/types.gen.js'
import { promptSelect } from '../../ui/prompts.js'
import {
  startSpinner,
  succeedSpinner,
  failSpinner,
} from '../../ui/spinner.js'
import {
  success,
  info,
  newline,
  icons,
  colors,
  box,
  failure,
} from '../../ui/output.js'
import { existsSync, statSync } from 'node:fs'
import { readdir, readFile } from 'node:fs/promises'
import { basename, extname, join, resolve } from 'node:path'
import { spawn } from 'node:child_process'
import { environmentNotFound } from './environment-not-found.js'

interface DeployStaticOptions {
  path: string
  project?: string
  environment?: string
  environmentId?: string
  wait?: boolean
  yes?: boolean
  metadata?: string
  healthCheckPath?: string
  timeout?: string
}

interface StaticBundleResponse {
  id: number
  filename: string
  size: number
}

export async function deployStatic(options: DeployStaticOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  newline()

  // Resolve and validate path exists
  const resolvedPath = resolve(options.path)
  if (!existsSync(resolvedPath)) {
    failure(`Path does not exist: ${resolvedPath}`)
    return
  }

  const stat = statSync(resolvedPath)
  const isDirectory = stat.isDirectory()
  const isArchive = !isDirectory && isValidArchive(resolvedPath)

  if (!isDirectory && !isArchive) {
    failure('Path must be a directory or a .tar.gz/.tgz/.zip archive')
    return
  }

  // Resolve project
  const resolved = await resolveProjectSlug(options.project)

  if (!resolved) {
    failure('No project specified')
    info('Use: bunx @temps-sdk/cli deploy:static --project <slug>')
    info('Or link this directory: bunx @temps-sdk/cli link <slug>')
    return
  }

  const projectName = resolved.slug

  if (resolved.source !== 'flag') {
    info(`Using project ${colors.bold(projectName)} (from ${resolved.source})`)
  }

  // Fetch project details
  startSpinner('Fetching project details...')

  let projectData: { id: number; name: string; slug: string }
  let environments: EnvironmentResponse[] = []

  try {
    // Check if projectName is a numeric ID
    const isNumericId = /^\d+$/.test(projectName)

    if (isNumericId) {
      // Fetch by numeric ID
      const result = await getProject({
        client,
        path: { id: parseInt(projectName, 10) },
      })

      if (result.error || !result.data) {
        failSpinner(`Project with ID "${projectName}" not found`)
        info(`Debug: ${JSON.stringify(result)}`)
        return
      }

      // Handle potential wrapped response
      const responseData = result.data as Record<string, unknown>
      if (responseData.id !== undefined) {
        projectData = result.data as { id: number; name: string; slug: string }
      } else if (responseData.data && typeof responseData.data === 'object') {
        projectData = responseData.data as { id: number; name: string; slug: string }
      } else {
        failSpinner(`Unexpected project response format`)
        info(`Debug: ${JSON.stringify(result.data)}`)
        return
      }
    } else {
      // Fetch by slug
      const { data, error } = await getProjectBySlug({
        client,
        path: { slug: projectName },
      })

      if (error || !data) {
        failSpinner(`Project "${projectName}" not found`)
        return
      }

      projectData = data
    }

    succeedSpinner(`Found project: ${projectData.name || projectData.slug}`)

    // Fetch environments
    const { data: envData } = await getEnvironments({
      client,
      path: { project_id: projectData.id },
    })

    // Handle different response formats - could be array directly or wrapped in object
    if (Array.isArray(envData)) {
      environments = envData
    } else if (envData && typeof envData === 'object') {
      // Try common wrapper properties
      const wrapped = envData as Record<string, unknown>
      if (Array.isArray(wrapped.data)) {
        environments = wrapped.data as EnvironmentResponse[]
      } else if (Array.isArray(wrapped.environments)) {
        environments = wrapped.environments as EnvironmentResponse[]
      }
    }
  } catch (err) {
    failSpinner('Failed to fetch project')
    throw err
  }

  // Get environment
  let environmentId: number | undefined
  let environmentName = options.environment || 'production'

  // If environment ID is specified directly, use it without lookup
  if (options.environmentId) {
    environmentId = parseInt(options.environmentId, 10)
    // Try to find the name from environments list if available
    if (environments.length > 0) {
      const env = environments.find((e) => e.id === environmentId)
      if (env) {
        environmentName = env.name
      }
    } else {
      environmentName = `Environment #${environmentId}`
    }
  } else if (environments.length > 0) {
    if (options.environment) {
      // Find by name
      const env = environments.find((e) => e.name === options.environment)
      if (env) {
        environmentId = env.id
        environmentName = env.name
      }
    } else if (!options.yes) {
      // Interactive: prompt for environment selection
      const selectedEnv = await promptSelect({
        message: 'Select environment',
        choices: environments.map((env) => ({
          name: env.name,
          value: String(env.id),
          description: env.is_preview ? 'Preview environment' : undefined,
        })),
        default: String(
          environments.find((e) => e.name === 'production')?.id ??
            environments[0]?.id ??
            ''
        ),
      })
      environmentId = parseInt(selectedEnv, 10)
      environmentName =
        environments.find((e) => e.id === environmentId)?.name ?? 'production'
    } else {
      // Non-interactive: use production or first environment
      const prodEnv = environments.find((e) => e.name === 'production')
      if (prodEnv) {
        environmentId = prodEnv.id
        environmentName = prodEnv.name
      } else if (environments[0]) {
        environmentId = environments[0].id
        environmentName = environments[0].name
      }
    }
  } else if (!options.environmentId) {
    failure('No environments found for this project')
    info('Create an environment first or specify --environment-id directly')
    return
  }

  if (options.environment && !options.environmentId && environments.length > 0 && environmentId === undefined) {
    failure(environmentNotFound(options.environment, projectName, environments))
    return
  }

  // Show deployment preview
  const fileSize = isDirectory
    ? '(will be archived)'
    : formatFileSize(stat.size)

  newline()
  box(
    `Project: ${colors.bold(projectName)}\n` +
      `Environment: ${colors.bold(environmentName)}\n` +
      `Path: ${colors.bold(resolvedPath)}\n` +
      `Size: ${colors.bold(fileSize)}`,
    `${icons.package} Static Deployment`
  )
  newline()

  // Prepare the file for upload
  startSpinner('Preparing static bundle...')

  let fileData: Buffer
  let filename: string
  let contentType: string

  try {
    if (isDirectory) {
      // Create tar.gz from directory using system tar
      const result = await createTarGzFromDirectory(resolvedPath)
      fileData = result.data
      filename = result.filename
      contentType = 'application/gzip'
      if (result.skipped.length > 0) {
        info(
          `Left out ${result.skipped.length} private ${result.skipped.length === 1 ? 'entry' : 'entries'} ` +
            `(${result.skipped.slice(0, 5).join(', ')}${result.skipped.length > 5 ? ', …' : ''}): ` +
            'Temps never publishes dotfiles, source maps, keys, env files, database dumps or symbolic links.'
        )
      }
    } else {
      // Read existing archive
      fileData = await readFile(resolvedPath)
      filename = basename(resolvedPath)
      contentType = getContentType(resolvedPath)
    }

    succeedSpinner(
      `Prepared bundle: ${filename} (${formatFileSize(fileData.length)}) [${contentType}]`
    )
  } catch (err) {
    failSpinner('Failed to prepare bundle')
    throw err
  }

  // Upload static bundle
  startSpinner('Uploading static bundle...')

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()

  try {
    const uploadUrl = `${apiUrl}/projects/${projectData.id}/upload/static`

    const formData = new FormData()
    // Convert Buffer to Uint8Array for Blob compatibility
    const arrayBuffer = new ArrayBuffer(fileData.byteLength)
    new Uint8Array(arrayBuffer).set(fileData)
    formData.append(
      'file',
      new Blob([arrayBuffer], { type: contentType }),
      filename
    )
    formData.append('metadata', options.metadata || '{}')
    // Explicitly send content_type as a form field (more reliable than Blob type)
    formData.append('content_type', contentType)

    const uploadResponse = await fetch(uploadUrl, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${apiKey}`,
      },
      body: formData,
    })

    if (!uploadResponse.ok) {
      const errorText = await uploadResponse.text()
      failSpinner(`Upload failed: ${uploadResponse.status}`)
      info(`URL: ${uploadUrl}`)
      failure(`Response: ${errorText}`)
      return
    }

    const uploadResponseText = await uploadResponse.text()
    let bundle: StaticBundleResponse
    try {
      bundle = JSON.parse(uploadResponseText) as StaticBundleResponse
    } catch (parseErr) {
      failSpinner('Failed to parse upload response')
      info(`URL: ${uploadUrl}`)
      failure(`Response: ${uploadResponseText}`)
      return
    }
    succeedSpinner(`Bundle uploaded: id=${bundle.id}`)

    // Trigger deployment
    startSpinner('Starting deployment...')

    const deployUrl = `${apiUrl}/projects/${projectData.id}/environments/${environmentId}/deploy/static`

    const healthCheckPath = options.healthCheckPath?.trim()
    if (healthCheckPath && !healthCheckPath.startsWith('/')) {
      failSpinner('--health-check-path must start with "/" (e.g. /api/healthz)')
      return
    }

    const deployBody = {
      static_bundle_id: bundle.id,
      metadata: options.metadata ? JSON.parse(options.metadata) : undefined,
      ...(healthCheckPath ? { health_check_path: healthCheckPath } : {}),
    }

    const deployResponse = await fetch(deployUrl, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${apiKey}`,
        'Content-Type': 'application/json',
      },
      body: JSON.stringify(deployBody),
    })

    const deployResponseText = await deployResponse.text()

    if (!deployResponse.ok) {
      failSpinner(`Deployment failed: ${deployResponse.status}`)
      info(`URL: ${deployUrl}`)
      failure(`Response: ${deployResponseText}`)
      return
    }

    let deployment: { id: number; slug: string }
    try {
      deployment = JSON.parse(deployResponseText) as { id: number; slug: string }
    } catch (parseErr) {
      failSpinner('Failed to parse deployment response')
      info(`URL: ${deployUrl}`)
      failure(`Response: ${deployResponseText}`)
      return
    }
    succeedSpinner(`Deployment started: ${deployment.slug}`)

    // Wait for completion if requested
    if (options.wait !== false) {
      const result = await watchDeployment({
        projectId: projectData.id,
        deploymentId: deployment.id,
        timeoutSecs: parseInt(options.timeout || '300', 10),
        projectName,
        staticFiles: true,
      })

      if (!result.success) {
        // Exit with error code for CI/CD
        process.exitCode = 1
      }
    } else {
      newline()
      info('Deployment running in background')
      info(`Check status with: temps deployments list --project ${projectName}`)
      newline()
      success('Static deployment initiated successfully!')
      newline()
    }
  } catch (err) {
    failSpinner('Deployment failed')
    throw err
  }
}

export function isValidArchive(path: string): boolean {
  const ext = extname(path).toLowerCase()
  const name = basename(path).toLowerCase()
  // Check for .tar.gz extension (two-part extension)
  if (name.endsWith('.tar.gz')) {
    return true
  }
  return ext === '.tgz' || ext === '.zip'
}

export function getContentType(path: string): string {
  const name = basename(path).toLowerCase()
  if (name.endsWith('.tar.gz') || name.endsWith('.tgz')) {
    return 'application/gzip'
  }
  if (name.endsWith('.zip')) {
    return 'application/zip'
  }
  return 'application/octet-stream'
}

export function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`
}

const SENSITIVE_NAMES = new Set([
  'id_rsa',
  'id_dsa',
  'id_ecdsa',
  'id_ed25519',
  'credentials',
  'credentials.json',
  'secrets.json',
  'kubeconfig',
  'client_secret.json',
  'client_secrets.json',
  'service-account.json',
  'service-account-key.json',
  'service_account.json',
  'service_account_key.json',
  'serviceaccountkey.json',
])

const SENSITIVE_SUFFIXES = [
  '.env',
  '.pem',
  '.key',
  '.ppk',
  '.p12',
  '.pfx',
  '.jks',
  '.keystore',
  '.tfvars',
  '.map',
  '.sql',
  '.sqlite',
  '.sqlite3',
  '.bak',
  '.backup',
  '.orig',
  '.swp',
  '.tfstate',
]

/**
 * Whether the server refuses to publish a file or folder with this name.
 * A line-for-line port of `is_sensitive_static_path` in
 * `crates/temps-core/src/static_files.rs`, applied to one path component:
 * dot-prefixed names (except a top-level `.well-known`), key and credential
 * files, env files, source maps, database dumps, editor backups and
 * Terraform state. Keep the two in sync: a name the server rejects and this
 * accepts fails the whole deployment after the upload.
 */
export function isSensitiveStaticName(name: string, topLevel: boolean): boolean {
  const lower = name.toLowerCase()
  if (lower.startsWith('.') && !(topLevel && lower === '.well-known')) return true
  return (
    SENSITIVE_NAMES.has(lower) ||
    SENSITIVE_SUFFIXES.some((suffix) => lower.endsWith(suffix)) ||
    lower.includes('.tfstate.') ||
    lower.includes('.env.')
  )
}

/**
 * Every file under `root` that Temps will publish, as paths relative to it.
 *
 * Applies the server's own policy before the upload: names it treats as
 * sensitive (see `isSensitiveStaticName`) and symbolic links, which it
 * rejects outright. Leaving those out here means a project folder with
 * `.git`, `.temps`, `.env`, agent skill folders, macOS `.DS_Store` files or
 * a build's `app.js.map` deploys instead of being rejected after upload.
 * `skipped` lists what was left out, relative to `root`, without descending
 * into it.
 */
export async function collectPublishableFiles(
  root: string
): Promise<{ files: string[]; skipped: string[] }> {
  const files: string[] = []
  const skipped: string[] = []
  const walk = async (relative: string): Promise<void> => {
    const entries = await readdir(join(root, relative), { withFileTypes: true })
    entries.sort((a, b) => a.name.localeCompare(b.name))
    for (const entry of entries) {
      const path = relative ? `${relative}/${entry.name}` : entry.name
      if (entry.isSymbolicLink() || isSensitiveStaticName(entry.name, relative === '')) {
        skipped.push(path)
      } else if (entry.isDirectory()) {
        await walk(path)
      } else {
        files.push(path)
      }
    }
  }
  await walk('')
  return { files, skipped }
}

export async function createTarGzFromDirectory(
  dirPath: string
): Promise<{ data: Buffer; filename: string; skipped: string[] }> {
  const dirName = basename(dirPath)
  const filename = `${dirName}.tar.gz`
  const { files, skipped } = await collectPublishableFiles(dirPath)
  if (files.length === 0) {
    throw new Error(
      `Nothing to publish in ${dirPath}: every entry is private or a symbolic link${skipped.length ? ` (left out: ${skipped.slice(0, 5).join(', ')})` : ''}.`
    )
  }

  // System tar, fed the file list on stdin (NUL-separated, so any file name
  // is safe). GNU tar and bsdtar both accept --null -T -.
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = []

    // COPYFILE_DISABLE stops macOS tar adding `._name` copies of extended
    // attributes, which the server would reject as hidden files.
    const tar = spawn('tar', ['-czf', '-', '-C', dirPath, '--null', '-T', '-'], {
      stdio: ['pipe', 'pipe', 'pipe'],
      env: { ...process.env, COPYFILE_DISABLE: '1' },
    })
    tar.stdin.end(files.map((file) => `${file}\0`).join(''))

    tar.stdout.on('data', (chunk: Buffer) => {
      chunks.push(chunk)
    })

    let stderr = ''
    tar.stderr.on('data', (chunk: Buffer) => {
      stderr += chunk.toString()
    })

    tar.on('close', (code) => {
      if (code === 0) {
        resolve({
          data: Buffer.concat(chunks),
          filename,
          skipped,
        })
      } else {
        reject(new Error(`tar command failed with code ${code}: ${stderr}`))
      }
    })

    tar.on('error', (err) => {
      reject(new Error(`Failed to spawn tar: ${err.message}`))
    })
  })
}
