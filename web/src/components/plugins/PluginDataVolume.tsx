// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ServicePluginResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useKeepPluginData, usePluginData } from '@/hooks/usePluginData'
import { isPermissionDenied } from '@/lib/environment-workload'
import {
  PLUGIN_DATA_DIR,
  pluginDataFailure,
  type PluginDataState,
} from '@/lib/plugin-data'
import { Loader2 } from 'lucide-react'
import { Link } from 'react-router'
import { toast } from 'sonner'

/** Where the volumes of a plugin's service are listed and changed. */
function volumesPath(plugin: ServicePluginResponse): string | undefined {
  return plugin.service_slug && plugin.environment_id != null
    ? `/projects/${plugin.service_slug}/environments?environment=${plugin.environment_id}`
    : undefined
}

/**
 * Whether the files a plugin writes in its data directory outlive its
 * container, which every update replaces. A plugin without a volume there
 * says so before an update discards what it stored, and gets one in a click;
 * the deployment after that mounts it.
 */
export function PluginDataVolume({
  plugin,
}: {
  plugin: ServicePluginResponse
}) {
  const isAdmin = useIsInstanceAdmin()
  const environmentId = plugin.environment_id
  const data = usePluginData(environmentId, isAdmin)
  const keep = useKeepPluginData(environmentId)

  if (!isAdmin || environmentId == null) return null
  if (data.isPending)
    return <Skeleton className="mt-1.5 h-3 w-56 max-w-full" aria-hidden />
  if (data.isError) {
    // Not theirs to read: nothing is said rather than a refusal repeated.
    if (isPermissionDenied(data.error)) return null
    return (
      <p className="mt-1 text-xs text-muted-foreground">
        Whether its files in {PLUGIN_DATA_DIR} are kept could not be read.
      </p>
    )
  }

  const name = plugin.service_name ?? plugin.name
  function keepFiles() {
    keep.mutate(undefined, {
      onSuccess: (volume) =>
        toast.success(`Volume ${volume.name} attached at ${PLUGIN_DATA_DIR}`, {
          description: `The next deployment of ${name} mounts it. What the plugin stored before that deployment is not carried over.`,
        }),
    })
  }

  return (
    <div className="mt-1 text-xs text-muted-foreground [overflow-wrap:anywhere]">
      <p className="flex flex-wrap items-center gap-x-2 gap-y-1">
        <PluginDataLine state={data.data} path={volumesPath(plugin)} />
        {data.data.state === 'lost' && (
          <Button
            type="button"
            size="sm"
            variant="outline"
            className="h-6 px-2 text-xs"
            disabled={keep.isPending}
            title={`Create a volume and attach it at ${PLUGIN_DATA_DIR}`}
            onClick={keepFiles}
          >
            {keep.isPending && <Loader2 className="mr-1 size-3 animate-spin" />}
            Keep files
          </Button>
        )}
      </p>
      {keep.isError && (
        <p role="alert" className="mt-1 text-destructive">
          {pluginDataFailure(keep.error)}
        </p>
      )}
    </div>
  )
}

/** One state, in the words of what happens to the files. */
function PluginDataLine({
  state,
  path,
}: {
  state: PluginDataState
  path: string | undefined
}) {
  if (state.state === 'lost')
    return (
      <span className="text-amber-700 dark:text-amber-500">
        Files in {PLUGIN_DATA_DIR} are lost on every update: no volume is
        mounted there
      </span>
    )
  const volumes = path && (
    <Link to={path} className="font-medium text-foreground underline">
      Volumes
    </Link>
  )
  if (state.state === 'kept')
    return (
      <span>
        Files in {PLUGIN_DATA_DIR} are kept on the volume {state.volume.name}
        {volumes && ' · '}
        {volumes}
      </span>
    )
  if (state.state === 'next')
    return (
      <span>
        The next deployment mounts the volume {state.volume.name} at{' '}
        {PLUGIN_DATA_DIR}. Files stored before it are not kept
        {volumes && ' · '}
        {volumes}
      </span>
    )
  const fix = state.setupPath ?? path
  return (
    <span className="text-amber-700 dark:text-amber-500">
      The volume {state.volume.name} is attached at {PLUGIN_DATA_DIR}, but
      deployments fail until it can be mounted: {state.reason}
      {fix && ' · '}
      {fix && (
        <Link to={fix} className="font-medium text-foreground underline">
          Open environment
        </Link>
      )}
    </span>
  )
}
