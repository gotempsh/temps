// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from '../analytics/project.js'
import { listMetricLabelValues } from '../../api/sdk.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { header, list, newline, json as jsonOut, colors } from '../../ui/output.js'

interface LabelValuesOptions {
  project?: string
  metricName: string
  labelKey: string
  startTime?: string
  endTime?: string
  json?: boolean
}

export async function metricsLabelValues(options: LabelValuesOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  // A slug or a numeric project ID (slug first: slugs may be numeric).
  const project = await resolveAnalyticsProject(options.project)

  const values = await withSpinner('Fetching label values...', async () => {
    const { data, error } = await listMetricLabelValues({
      client,
      query: {
        project_id: project.id,
        metric_name: options.metricName,
        label_key: options.labelKey,
        start_time: options.startTime,
        end_time: options.endTime,
      },
    })
    if (error) throw new Error(getErrorMessage(error))
    return data?.values ?? []
  })

  if (options.json) {
    jsonOut({
      project: project.slug,
      metric_name: options.metricName,
      label_key: options.labelKey,
      values,
    })
    return
  }

  header(`Label Values — ${options.labelKey} on ${options.metricName} (${project.slug})`)
  newline()
  if (values.length === 0) {
    console.log(colors.muted('  No values observed for this label in the window.'))
    newline()
    return
  }
  list(values)
  newline()
}
