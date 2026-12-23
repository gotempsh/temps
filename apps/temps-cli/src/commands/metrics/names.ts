// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from '../analytics/project.js'
import { listMetricNames } from '../../api/sdk.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { header, list, newline, json as jsonOut, colors } from '../../ui/output.js'

interface NamesOptions {
  project?: string
  json?: boolean
}

export async function metricsNames(options: NamesOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  // A slug or a numeric project ID (slug first: slugs may be numeric).
  const project = await resolveAnalyticsProject(options.project)

  const names = await withSpinner('Fetching metric names...', async () => {
    const { data, error } = await listMetricNames({
      client,
      path: { project_id: project.id },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data?.names ?? []
  })

  if (options.json) {
    jsonOut({ project: project.slug, names })
    return
  }

  header(`Metric Names — ${project.slug}`)
  newline()
  if (names.length === 0) {
    console.log(colors.muted('  No metrics have been ingested for this project yet.'))
    newline()
    return
  }
  list(names)
  newline()
  console.log(
    colors.muted(
      `  ${names.length} metric(s). Query one with: temps metrics query -p ${project.slug} --metric-name <name>`
    )
  )
  newline()
}
