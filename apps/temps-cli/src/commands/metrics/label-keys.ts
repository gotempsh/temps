// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from '../analytics/project.js'
import { listMetricLabelKeys } from '../../api/sdk.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { header, list, newline, json as jsonOut, colors } from '../../ui/output.js'

interface LabelKeysOptions {
  project?: string
  metricName: string
  startTime?: string
  endTime?: string
  json?: boolean
}

export async function metricsLabelKeys(options: LabelKeysOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  // A slug or a numeric project ID (slug first: slugs may be numeric).
  const project = await resolveAnalyticsProject(options.project)

  const keys = await withSpinner('Fetching label keys...', async () => {
    const { data, error } = await listMetricLabelKeys({
      client,
      query: {
        project_id: project.id,
        metric_name: options.metricName,
        start_time: options.startTime,
        end_time: options.endTime,
      },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data?.keys ?? []
  })

  if (options.json) {
    jsonOut({ project: project.slug, metric_name: options.metricName, keys })
    return
  }

  header(`Label Keys — ${options.metricName} (${project.slug})`)
  newline()
  if (keys.length === 0) {
    console.log(colors.muted('  No labels observed on this metric in the window.'))
    newline()
    return
  }
  list(keys)
  newline()
}
