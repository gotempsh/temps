// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// `temps sandbox attach-project <id> --project <slug-or-id>`: attach a
// project to a sandbox created without one, so it can be given the
// project's linked services like a sandbox created from the project.
import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { client, getErrorMessage, setupClient } from '../../lib/api-client.js'
import { sandboxAttachProject } from '../../api/sdk.gen.js'
import { resolveProjectFlag } from '../../lib/project-id.js'
import { withSpinner } from '../../ui/spinner.js'
import { info, json, success } from '../../ui/output.js'

interface AttachProjectOptions {
  project?: string
  json?: boolean
}

export function registerSandboxProjectCommand(sandbox: Command): void {
  sandbox
    .command('attach-project <id>')
    .description(
      "Attach a project to a sandbox created without one, so it gets the project's databases and services. Once attached, it can't be moved to another project",
    )
    .option('-p, --project <slug-or-id>', 'Project to attach (default: the linked project)')
    .option('--json', 'Output as JSON')
    .action(attachProjectAction)
}

/**
 * The project the caller named, refusing an empty one. Without `--project`
 * the linked project is used; `--project ""` (an unset variable in a script)
 * must not silently become the linked one, since an attachment is permanent.
 */
export function explicitProject(project: string | undefined): string | undefined {
  if (project !== undefined && project.trim() === '') {
    throw new Error('--project cannot be empty: name a project, or leave the flag out to use the linked one')
  }
  return project
}

async function attachProjectAction(id: string, options: AttachProjectOptions): Promise<void> {
  const named = explicitProject(options.project)
  await requireAuth()
  await setupClient()
  const project = await resolveProjectFlag(named)
  const result = await withSpinner('Attaching the project...', async () => {
    const { data, error } = await sandboxAttachProject({
      client,
      path: { id },
      body: { project_id: project.id },
    })
    if (error || !data) {
      throw new Error(`Sandbox ${id}, project ${project.slug}: ${getErrorMessage(error)}`)
    }
    return data
  })
  if (options.json) {
    json(result)
    return
  }
  if (result.changed) {
    success(`Project ${project.slug} attached to ${result.id}`)
  } else {
    info(`${result.id} already belongs to project ${project.slug}; nothing changed`)
  }
}
