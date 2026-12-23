// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  ALL_ENVIRONMENTS,
  ENVIRONMENT_PARAM,
} from '@/lib/project-environment-selection'

/**
 * The error list for every environment. The first events often come from a
 * DSN not tied to an environment, which the default (production) view would
 * hide right after the wizard celebrated them.
 */
export function errorsForAllEnvironments(projectSlug: string): string {
  return `/projects/${projectSlug}/errors?${ENVIRONMENT_PARAM}=${ALL_ENVIRONMENTS}`
}

/**
 * The browser's network (NEL) reports in the logs, for every environment.
 * The setup's DSN names no environment, so its reports carry none, and an
 * environment view of the logs would list none of them.
 */
export function networkReportsForAllEnvironments(projectSlug: string): string {
  return `/projects/${projectSlug}/telemetry-logs?service=sentry.nel&${ENVIRONMENT_PARAM}=${ALL_ENVIRONMENTS}`
}
