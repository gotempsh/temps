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
