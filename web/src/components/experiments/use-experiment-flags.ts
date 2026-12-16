// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { listFlags } from '@/api/client/sdk.gen'
import type { FlagResponse } from '@/api/client/types.gen'

/** The list's largest page. */
const PAGE_SIZE = 100
/**
 * Pages read at most (10,000 flags), so a runaway total cannot keep the
 * form loading.
 */
const MAX_PAGES = 100

type ListPage = (
  page: number,
  signal?: AbortSignal
) => Promise<{
  flags: FlagResponse[]
  total_pages: number
}>

/**
 * Every flag of the project, page after page, so a flag past the first
 * hundred can be picked.
 */
export async function allFlags(
  listPage: ListPage,
  signal?: AbortSignal
): Promise<FlagResponse[]> {
  const first = await listPage(1, signal)
  const flags = [...first.flags]
  const last = Math.min(first.total_pages, MAX_PAGES)
  for (let page = 2; page <= last; page += 1) {
    flags.push(...(await listPage(page, signal)).flags)
  }
  return flags
}

/** The flags the experiment form can pick from, every page of them. */
export function useExperimentFlags(projectId: number) {
  return useQuery({
    queryKey: ['experimentFormFlags', projectId] as const,
    queryFn: ({ signal }) =>
      allFlags(async (page, pageSignal) => {
        const { data } = await listFlags({
          path: { project_id: projectId },
          query: { page, page_size: PAGE_SIZE },
          signal: pageSignal,
          throwOnError: true,
        })
        return data
      }, signal),
  })
}
