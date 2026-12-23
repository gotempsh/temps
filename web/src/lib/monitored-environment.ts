// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ProjectResponse } from '@/api/client'

/**
 * The branch an environment of a monitored project is created with. Temps
 * never builds such a project, but the API requires one, so it gets the
 * project's main branch rather than asking a question with no meaning here.
 */
export function monitoredEnvironmentBranch(project: ProjectResponse): string {
  return project.main_branch?.trim() || 'main'
}
