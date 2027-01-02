// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMemo } from 'react'
import {
  keepPreviousData,
  useInfiniteQuery,
  useQuery,
} from '@tanstack/react-query'
import type { ProjectResponse } from '@/api/client'
import { getProjects } from '@/api/client/sdk.gen'
import { useDebounce } from '@/hooks/useDebounce'

/** Every list the picker loads, so that one refresh reaches them all. */
export const PROJECT_OPTIONS_KEY = 'project-selector-catalog'

const PAGE_SIZE = 100
const SEARCH_DELAY_MS = 250
const FRESH_FOR = { staleTime: 5 * 60_000, gcTime: 30 * 60_000 }

async function projectPage(page: number, signal: AbortSignal, search = '') {
  const { data } = await getProjects({
    query: { page, per_page: PAGE_SIZE, ...(search ? { search } : {}) },
    signal,
    throwOnError: true,
  })
  return data
}

function useProjectPages(search: string, enabled: boolean) {
  return useInfiniteQuery({
    queryKey: [PROJECT_OPTIONS_KEY, search],
    queryFn: ({ pageParam, signal }) => projectPage(pageParam, signal, search),
    initialPageParam: 1,
    getNextPageParam: (last, pages) => {
      const loaded = pages.reduce((sum, page) => sum + page.projects.length, 0)
      return last.projects.length > 0 && loaded < last.total
        ? pages.length + 1
        : undefined
    },
    enabled,
    placeholderData: keepPreviousData,
    ...FRESH_FOR,
  })
}

/** The projects with these ids. The API cannot be asked for them alone. */
function useProjectsWithIds(ids: number[] | undefined, enabled: boolean) {
  return useQuery({
    queryKey: [PROJECT_OPTIONS_KEY, 'ids', ids],
    queryFn: async ({ signal }) => {
      const missing = new Set(ids)
      const found: ProjectResponse[] = []
      let seen = 0
      for (let page = 1; missing.size > 0; page += 1) {
        const data = await projectPage(page, signal)
        for (const project of data.projects)
          if (missing.delete(project.id)) found.push(project)
        seen += data.projects.length
        if (data.projects.length === 0 || seen >= data.total) break
      }
      return found
    },
    enabled: enabled && ids !== undefined,
    ...FRESH_FOR,
  })
}

/** The server's rule: part of the name or the slug, in any case. */
const matches = (project: ProjectResponse, term: string) =>
  `${project.name}\n${project.slug}`.toLowerCase().includes(term.toLowerCase())

const byName = (a: ProjectResponse, b: ProjectResponse) =>
  a.name.localeCompare(b.name, undefined, { sensitivity: 'base' })

/**
 * The projects the picker offers for `search`. An account whose projects fit in
 * one request is filtered in the browser; a larger one is searched on the
 * server, so that no picker downloads every project to show a few.
 */
export function useProjectOptions({
  search,
  onlyIds,
  enabled,
}: {
  search: string
  onlyIds: number[] | undefined
  enabled: boolean
}) {
  const only = useProjectsWithIds(onlyIds, enabled)
  const first = useProjectPages('', enabled && !onlyIds)
  const term = search.trim()
  const settledTerm = useDebounce(term, SEARCH_DELAY_MS)
  const onServer =
    !onlyIds && term !== '' && first.data !== undefined && first.hasNextPage
  const found = useProjectPages(
    onServer ? settledTerm : '',
    enabled && onServer
  )
  const pages = onServer ? found : first
  const complete = pages.data !== undefined && !pages.hasNextPage

  const projects = useMemo(() => {
    if (onlyIds) return (only.data ?? []).slice().sort(byName)
    // A deployment between two pages can put one project on both.
    const byId = new Map<number, ProjectResponse>()
    for (const page of pages.data?.pages ?? [])
      for (const project of page.projects) byId.set(project.id, project)
    // Part of the list stays in the server's order, latest deployed first:
    // sorted by name it would read as the whole list with projects missing.
    const loaded = [...byId.values()]
    return complete ? loaded.sort(byName) : loaded
  }, [onlyIds, only.data, pages.data?.pages, complete])

  const isUpdating =
    onServer && (term !== settledTerm || found.isPlaceholderData)

  const list = onlyIds ? only : pages
  const loadMoreFailed = !onlyIds && pages.isFetchNextPageError
  return {
    // Until the server answers, only what already matches: someone who types
    // and presses Enter must not get a project they did not ask for.
    projects: isUpdating
      ? projects.filter((project) => matches(project, term))
      : projects,
    /** The list is narrowed here as you type, not by the server. */
    filterInBrowser: !onServer,
    isPending: list.isPending,
    /**
     * The list itself failed. A failed "Show more" keeps what is loaded, also
     * while a refresh after it is under way.
     */
    isError: list.isError && !list.isFetching && !loadMoreFailed,
    isFetching: only.isFetching || first.isFetching || found.isFetching,
    /** The server has not answered this search yet. */
    isUpdating,
    loaded: projects.length,
    total: pages.data?.pages[0]?.total ?? 0,
    hasMore: !onlyIds && pages.hasNextPage,
    isLoadingMore: pages.isFetchingNextPage,
    loadMoreFailed,
    loadMore: () => void pages.fetchNextPage(),
  }
}
