// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// `temps image-policy`: which images may be deployed, on the whole server or
// in one environment.

import type { Command } from 'commander'
import { client, getErrorMessage } from '../../lib/api-client.js'
import {
  getEnvironmentImagePolicy,
  getServerImagePolicy,
  updateEnvironmentImagePolicy,
  updateServerImagePolicy,
} from '../../api/sdk.gen.js'
import type { EnvironmentImagePolicyResponse, ServerImagePolicyResponse } from '../../api/types.gen.js'
import { connect, resolveTarget, type Target } from '../environments/workload.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, icons, json, keyValue, success, info } from '../../ui/output.js'
import { ValidationError } from '../../utils/errors.js'

interface ScopeOptions {
  project?: string
  environment?: string
}

interface ShowOptions extends ScopeOptions {
  json?: boolean
}

interface SetOptions extends ShowOptions {
  requireDigest?: string
}

type Policy = ServerImagePolicyResponse | EnvironmentImagePolicyResponse

/** An `on`/`off` flag value, or an error naming the flag. */
export function parseSwitch(flag: string, value: string | undefined): boolean {
  const normalized = value?.trim().toLowerCase()
  if (normalized === 'on') return true
  if (normalized === 'off') return false
  throw new ValidationError(`${flag} must be "on" or "off"${value === undefined ? '' : ` (got "${value}")`}`)
}

/** `--project` alone would silently mean the whole server. */
function checkScope(options: ScopeOptions): void {
  if (options.project !== undefined && options.environment === undefined) {
    throw new ValidationError('--project needs --environment; without both, the policy of the whole server is meant')
  }
}

export function registerImagePolicyCommands(program: Command): void {
  const imagePolicy = program
    .command('image-policy')
    .description('Which images may be deployed, on the whole server or in one environment')

  imagePolicy
    .command('show')
    .description('Show the image policy of the server, or of an environment')
    .option('-e, --environment <environment>', 'Environment name or slug (default: the whole server)')
    .option('-p, --project <project>', 'Project slug or ID of the environment')
    .option('--json', 'Output in JSON format')
    .action(showAction)

  imagePolicy
    .command('set')
    .description('Change the image policy of the server (instance administrators), or of an environment')
    .requiredOption('--require-digest <on|off>', 'Refuse a registry image that is not pinned as name@sha256:...')
    .option('-e, --environment <environment>', 'Environment name or slug (default: the whole server)')
    .option('-p, --project <project>', 'Project slug or ID of the environment')
    .option('--json', 'Output in JSON format')
    .action(setAction)
}

async function readPolicy(target: Target | undefined): Promise<Policy> {
  return withSpinner('Fetching image policy...', async () => {
    const { data, error } = target
      ? await getEnvironmentImagePolicy({ client, path: environmentPath(target) })
      : await getServerImagePolicy({ client })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
}

function environmentPath(target: Target): { project_id: number; environment_id: number } {
  return { project_id: target.projectId, environment_id: target.environmentId }
}

function printPolicy(policy: Policy, target: Target | undefined): void {
  newline()
  header(`${icons.info} Image policy of ${target ? `${target.projectSlug}/${target.environmentSlug}` : 'this server'}`)
  const required = 'effective_require_digest' in policy ? policy.effective_require_digest : policy.require_digest
  keyValue('Digest required', required ? 'yes' : 'no')
  if ('server_require_digest' in policy && policy.server_require_digest) {
    info('Set for the whole server; an environment cannot lift it')
  }
  newline()
}

async function showAction(options: ShowOptions): Promise<void> {
  checkScope(options)
  await connect()
  const target = options.environment ? await resolveTarget(options.project, options.environment) : undefined
  const policy = await readPolicy(target)
  if (options.json) {
    json(policy)
    return
  }
  printPolicy(policy, target)
}

async function setAction(options: SetOptions): Promise<void> {
  checkScope(options)
  const requireDigest = parseSwitch('--require-digest', options.requireDigest)
  await connect()
  const target = options.environment ? await resolveTarget(options.project, options.environment) : undefined
  const current = await readPolicy(target)
  const body = { require_digest: requireDigest, expected_revision: current.revision }
  const saved = await withSpinner('Saving image policy...', async () => {
    const { data, error } = target
      ? await updateEnvironmentImagePolicy({ client, path: environmentPath(target), body })
      : await updateServerImagePolicy({ client, body })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(saved)
    return
  }
  success('Image policy saved')
  printPolicy(saved, target)
}
