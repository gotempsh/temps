// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  addServicePlugin,
  approvePluginUpdate,
  disablePlugin,
  enablePlugin,
  getPluginServices,
  listExternalPlugins,
  openPluginPage,
  reloadPlugins,
  uninstallPlugin,
} from '@/api/client/sdk.gen'
import type {
  AddServicePlugin,
  PluginServicesResponse,
  ReloadResponse,
} from '@/api/client/types.gen'
import {
  getProjectsQueryKey,
  listServicesQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { ALL_SERVICES_QUERY_KEY } from '@/hooks/useAllServices'
import {
  addPluginFromImage,
  type PluginImageProgress,
  type PluginImageStep,
  type PluginImageValues,
} from '@/lib/plugin-image'
import { everyPluginService, pluginServiceNamed } from '@/lib/plugin-services'
import type { PluginManifest } from '@/types/plugins'
import {
  queryOptions,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { useCallback, useRef, useState } from 'react'

export const PLUGINS_QUERY_KEY = ['external-plugins']

/**
 * How long the address of a plugin's page is used before a new one is asked
 * for. The server accepts its ticket for twelve hours; an hour before that
 * leaves room for a timer that runs late.
 */
export const PLUGIN_PAGE_RENEWAL_MS = 11 * 60 * 60 * 1000
export const PLUGIN_SERVICES_QUERY_KEY = ['external-plugins', 'services']

/**
 * The plugins that run as Temps services, how each is doing, and whether a
 * service can be added as a plugin on this server. Administrators only: pass
 * `enabled` from the caller's permission.
 *
 * With a `name`, only that plugin is asked for. Without one every plugin is
 * read, a page at a time: the server answers at most a page per request.
 */
export function usePluginServices(enabled = true, name?: string) {
  return useQuery({
    queryKey:
      name === undefined
        ? PLUGIN_SERVICES_QUERY_KEY
        : [...PLUGIN_SERVICES_QUERY_KEY, name],
    queryFn: () =>
      name === undefined ? everyPluginService() : pluginServiceNamed(name),
    enabled,
    retry: false,
    refetchOnWindowFocus: 'always',
  })
}

/**
 * Whether this server can run plugins as services, and why not: what every
 * page of the list says, without reading the list.
 */
export function usePluginServicesCapability() {
  const queryClient = useQueryClient()
  return useQuery({
    // What the list that led here already knows, until it is read again.
    placeholderData: () =>
      queryClient.getQueryData<PluginServicesResponse>(
        PLUGIN_SERVICES_QUERY_KEY
      ),
    queryKey: [...PLUGIN_SERVICES_QUERY_KEY, { capability: true }],
    queryFn: async () =>
      (
        await getPluginServices({
          query: { page: 1, page_size: 1 },
          throwOnError: true,
        })
      ).data,
    retry: false,
  })
}

/** Make a deployed service a plugin. It starts with no permissions. */
export function useAddServicePlugin() {
  const queryClient = useQueryClient()
  return useMutation({
    mutationFn: async (body: AddServicePlugin) =>
      (await addServicePlugin({ body, throwOnError: true })).data,
    retry: false,
    // The plugin list, its navigation and each plugin's state all change.
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: PLUGINS_QUERY_KEY })
    },
  })
}

/**
 * Add a plugin from its image in one go: create the service, deploy the
 * image, wait until it is live and add it. `at` says which step runs or
 * failed and what exists so far. Running it again after a failure continues
 * from there; `reset` forgets a run.
 */
export function useAddPluginFromImage() {
  const queryClient = useQueryClient()
  const progress = useRef<PluginImageProgress>({})
  const [at, setAt] = useState<{
    step: PluginImageStep
    progress: PluginImageProgress
  } | null>(null)
  const mutation = useMutation({
    mutationFn: async (values: PluginImageValues) => {
      try {
        return await addPluginFromImage(
          values,
          progress.current,
          (step, done) => setAt({ step, progress: done })
        )
      } finally {
        // A step that fails may take back what it had: a deployment that
        // ended is not continued with. What is shown is what the next try
        // starts from, not what was there when the step began.
        setAt(
          (last) =>
            last && { step: last.step, progress: { ...progress.current } }
        )
      }
    },
    retry: false,
    // A service may have been created and deployed also when it failed, and
    // so may its database: it is made with the service and kept with it, so
    // what lists the server's databases reads them again.
    onSettled: async (_added, _error, values) => {
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: PLUGINS_QUERY_KEY }),
        queryClient.invalidateQueries({ queryKey: getProjectsQueryKey() }),
        ...(values.database.kind === 'new'
          ? [
              queryClient.invalidateQueries({
                queryKey: ALL_SERVICES_QUERY_KEY,
              }),
              queryClient.invalidateQueries({
                queryKey: listServicesQueryKey(),
              }),
            ]
          : []),
      ])
    },
  })
  const resetMutation = mutation.reset
  const reset = useCallback(() => {
    progress.current = {}
    setAt(null)
    resetMutation()
  }, [resetMutation])
  return { ...mutation, at, reset }
}

/**
 * Fetch the list of running external plugin manifests.
 * The endpoint is optional, so startup without a plugin host degrades to an
 * empty list instead of breaking navigation throughout the dashboard.
 */
async function fetchPluginManifests(): Promise<PluginManifest[]> {
  try {
    const response = await listExternalPlugins({ throwOnError: true })
    return (response.data ?? []) as PluginManifest[]
  } catch {
    return []
  }
}

/**
 * React Query hook to get the list of running external plugins.
 * Caches for 5 minutes since plugins rarely change at runtime.
 */
export function pluginManifestQueryOptions() {
  return queryOptions({
    queryKey: PLUGINS_QUERY_KEY,
    queryFn: fetchPluginManifests,
    staleTime: 5 * 60 * 1000,
    gcTime: 10 * 60 * 1000,
    // Plugins are also added from the CLI and follow their service's
    // deployments. Refresh the list when the user returns to the console.
    refetchOnWindowFocus: 'always',
    retry: false,
  })
}

export function usePlugins() {
  return useQuery(pluginManifestQueryOptions())
}

/**
 * The address to frame a plugin's page at, for this browser session.
 *
 * A plugin's page runs with an origin of its own and gets no session cookie,
 * so the address carries a ticket in the cookie's place. A new address loads
 * the page again and drops whatever the reader was doing, so it is asked for
 * when a page is opened and then only before its ticket runs out
 * (`PLUGIN_PAGE_RENEWAL_MS`): a tab left open keeps working for as long as
 * the session does. A plugin that cannot serve its page is the query's error.
 *
 * Not below `PLUGINS_QUERY_KEY`, so refreshing the plugin list leaves an
 * open page alone.
 */
export function pluginPagePathQueryOptions(name: string | undefined) {
  return queryOptions({
    queryKey: ['plugin-page', name],
    queryFn: async () =>
      (await openPluginPage({ path: { name: name ?? '' }, throwOnError: true }))
        .data.path,
    enabled: Boolean(name),
    retry: false,
    staleTime: PLUGIN_PAGE_RENEWAL_MS,
    gcTime: 0,
    // Renewed on a timer, also in a tab that is not looked at; and on
    // return to a tab whose timer did not run, for example after the
    // computer slept, which refetches only an address that is due.
    refetchInterval: PLUGIN_PAGE_RENEWAL_MS,
    refetchIntervalInBackground: true,
    refetchOnWindowFocus: true,
    refetchOnReconnect: false,
  })
}

export function usePluginPagePath(name: string | undefined) {
  return useQuery(pluginPagePathQueryOptions(name))
}

/**
 * Remove a plugin: revoke its permissions and stop routing to it. The service
 * it runs as, and the files it stored, are kept.
 */
export function useUninstallPlugin() {
  const queryClient = useQueryClient()
  return useMutation({
    mutationFn: async (name: string) => {
      const response = await uninstallPlugin({
        path: { name },
        throwOnError: true,
      })
      return response.data
    },
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: PLUGINS_QUERY_KEY })
    },
  })
}

/**
 * Approve the update of a plugin that waits. `review` names the build and
 * manifest that were shown; anything else is refused. Nothing the update
 * newly asks for is allowed by approving it.
 */
export function useApprovePluginUpdate() {
  const queryClient = useQueryClient()
  return useMutation({
    mutationFn: async ({ name, review }: { name: string; review: string }) =>
      (
        await approvePluginUpdate({
          path: { name },
          body: { review },
          throwOnError: true,
        })
      ).data,
    retry: false,
    // Approved or refused, what waits may have changed.
    onSettled: async () => {
      await queryClient.invalidateQueries({ queryKey: PLUGINS_QUERY_KEY })
    },
  })
}

/**
 * Cut a plugin off from Temps at once. Its service, its permissions and its
 * approved build are kept for when it is enabled.
 */
export function useDisablePlugin() {
  const queryClient = useQueryClient()
  return useMutation({
    mutationFn: async (name: string) =>
      (await disablePlugin({ path: { name }, throwOnError: true })).data,
    retry: false,
    // Also when it failed: the plugin may be cut off without that being saved.
    onSettled: async () => {
      await queryClient.invalidateQueries({ queryKey: PLUGINS_QUERY_KEY })
    },
  })
}

/** Let a disabled plugin connect again, with the permissions it had. */
export function useEnablePlugin() {
  const queryClient = useQueryClient()
  return useMutation({
    mutationFn: async (name: string) =>
      (await enablePlugin({ path: { name }, throwOnError: true })).data,
    retry: false,
    onSettled: async () => {
      await queryClient.invalidateQueries({ queryKey: PLUGINS_QUERY_KEY })
    },
  })
}

/** Connect again to every plugin's service. */
export function useReloadPlugins() {
  const queryClient = useQueryClient()

  return useMutation({
    mutationFn: async (): Promise<ReloadResponse> => {
      const response = await reloadPlugins({ throwOnError: true })
      return response.data
    },
    // Every plugin is connected again, so the list, its navigation and each
    // plugin's state may have changed, also when the reload failed.
    onSettled: async () => {
      await queryClient.invalidateQueries({ queryKey: PLUGINS_QUERY_KEY })
    },
  })
}
