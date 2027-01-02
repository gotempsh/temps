// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth, config, credentials } from '../../config/store.js'
import { setupClient, normalizeApiUrl } from '../../lib/api-client.js'
import { markDeploymentResult, watchDeployment } from '../../lib/deployment-watcher.jsx'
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
import { open, readdir } from 'node:fs/promises'
import { basename, extname, join, resolve } from 'node:path'
import { spawn } from 'node:child_process'
import { fileForm, isUnreadable } from '../../lib/multipart.js'
import { makeTemporaryDirectory } from '../../lib/temporary-directory.js'
import { assertArchiveSize, openArchive } from './drop.js'
import { resolveDeployTarget } from './target.js'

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
  const target = await resolveDeployTarget(options, 'deploy:static')
  if (!target) return
  const { projectId, projectName, projectSlug, environmentId, environmentName } = target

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

  let archive: Blob
  let size: number
  let cleanup = (): void => {}
  let filename: string
  let contentType: string

  try {
    if (isDirectory) {
      // Create tar.gz from directory using system tar
      const result = await createTarGzFromDirectory(resolvedPath)
      ;({ archive, size, filename, cleanup } = result)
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
      ;({ archive, size } = await openArchive(resolvedPath))
      filename = basename(resolvedPath)
      contentType = getContentType(resolvedPath)
    }

    assertArchiveSize(size, isDirectory, 'Move large files out of the folder')
    succeedSpinner(
      `Prepared bundle: ${filename} (${formatFileSize(size)}) [${contentType}]`
    )
  } catch (err) {
    cleanup()
    failSpinner('Failed to prepare bundle')
    throw err
  }

  // Upload static bundle
  startSpinner('Uploading static bundle...')

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()

  try {
    const uploadUrl = `${apiUrl}/projects/${projectId}/upload/static`

    const uploadResponse = await fetch(uploadUrl, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${apiKey}`,
      },
      body: fileForm(archive, filename, contentType, {
        metadata: options.metadata || '{}',
        // Also as a field: more reliable than the type of the file.
        content_type: contentType,
      }),
    })
    // Following the deployment can take minutes: free the disk space first.
    cleanup()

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

    const deployUrl = `${apiUrl}/projects/${projectId}/environments/${environmentId}/deploy/static`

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
        projectId,
        deploymentId: deployment.id,
        timeoutSecs: parseInt(options.timeout || '300', 10),
        projectName: projectSlug,
        staticFiles: true,
      })

      markDeploymentResult(result)
    } else {
      newline()
      info('Deployment running in background')
      info(`Check status with: temps deployments status --project ${projectId} --deployment-id ${deployment.id}`)
      newline()
      success('Static deployment initiated successfully!')
      newline()
    }
  } catch (err) {
    failSpinner('Deployment failed')
    if (isUnreadable(err)) {
      throw new Error(
        'The archive changed or could no longer be read while it was uploaded. Nothing was deployed; deploy it again',
        { cause: err }
      )
    }
    throw err
  } finally {
    cleanup()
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

/**
 * Package `dirPath` into an archive file, which is read while it is sent and
 * never held in memory. `cleanup` deletes it.
 */
export async function createTarGzFromDirectory(
  dirPath: string
): Promise<{ archive: Blob; size: number; filename: string; skipped: string[]; cleanup: () => void }> {
  const { files, skipped } = await collectPublishableFiles(dirPath)
  if (files.length === 0) {
    throw new Error(
      `Nothing to publish in ${dirPath}: every entry is private or a symbolic link${skipped.length ? ` (left out: ${skipped.slice(0, 5).join(', ')})` : ''}.`
    )
  }

  const temporary = await makeTemporaryDirectory('temps-static-')
  try {
    const path = join(temporary.path, 'bundle.tar.gz')
    await writeTarGz(path, dirPath, files)
    const { archive, size } = await openArchive(path)
    return { archive, size, filename: `${basename(dirPath)}.tar.gz`, skipped, cleanup: temporary.remove }
  } catch (error) {
    temporary.remove()
    throw error
  }
}

/** Write `files` of `dirPath` into a new archive at `path`, with the system's tar. */
async function writeTarGz(path: string, dirPath: string, files: string[]): Promise<void> {
  const output = await open(path, 'wx', 0o600)
  try {
    await new Promise<void>((resolve, reject) => {
      // The file list goes in on stdin (NUL-separated, so any file name is
      // safe). GNU tar and bsdtar both accept --null -T -. The archive comes
      // out on stdout: GNU tar takes a path such as C:\ for a remote host.
      // COPYFILE_DISABLE stops macOS tar adding `._name` copies of extended
      // attributes, which the server would reject as hidden files.
      const tar = spawn('tar', ['-czf', '-', '-C', dirPath, '--null', '-T', '-'], {
        stdio: ['pipe', output.fd, 'pipe'],
        env: { ...process.env, COPYFILE_DISABLE: '1' },
      })
      // When tar ends before it has read the list, its exit code says so.
      tar.stdin!.on('error', () => {})
      tar.stdin!.end(files.map((file) => `${file}\0`).join(''))

      let stderr = ''
      tar.stderr!.on('data', (chunk: Buffer) => {
        stderr += chunk.toString()
      })

      tar.on('close', (code) => {
        if (code === 0) resolve()
        else reject(new Error(`tar command failed with code ${code} while it wrote ${path}: ${stderr}`))
      })

      tar.on('error', (err) => {
        reject(new Error(`Failed to spawn tar: ${err.message}`))
      })
    })
  } finally {
    await output.close()
  }
}
