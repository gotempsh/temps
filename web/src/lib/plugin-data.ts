// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { adminSetEnvironmentWorkloadMode } from '@/api/client/sdk.gen'
import type { EnvironmentWorkloadMode } from '@/api/client/types.gen'
import {
  attachEnvironmentVolume,
  createEnvironmentVolume,
  deleteEnvironmentVolume,
  detachEnvironmentVolume,
  environmentVolumesQueryKey,
  getEnvironmentVolumeStatus,
  listEnvironmentVolumes,
  volumeBlockerText,
  type EnvironmentVolume,
  type EnvironmentVolumeStatus,
} from '@/lib/environment-workload'

/**
 * Where a plugin that runs as a service keeps its files unless it is told
 * otherwise (`DEFAULT_SERVICE_DATA_DIR` in the plugin SDK).
 */
export const PLUGIN_DATA_DIR = '/data'

/** The name of the volume Temps creates for a plugin's files. */
export const PLUGIN_DATA_VOLUME = 'data'

/** The most volumes asked for at once: the most the server gives. */
const VOLUME_PAGE_SIZE = 100

/**
 * What happens to the files a plugin writes in its data directory when its
 * container is replaced, which every update does.
 *
 * - `kept`: a volume is mounted there and a deployment has used it;
 * - `next`: a volume is attached and the next deployment mounts it, so what
 *   the running container holds is still lost once;
 * - `blocked`: a volume is attached, but deployments would not mount it;
 * - `lost`: no volume, so the files go with the container.
 */
export type PluginDataState =
  | { state: 'kept'; volume: EnvironmentVolume }
  | { state: 'next'; volume: EnvironmentVolume }
  | {
      state: 'blocked'
      volume: EnvironmentVolume
      reason: string
      setupPath?: string
    }
  | { state: 'lost' }

/** The volume mounted for writing at the plugin's data directory, if any. */
function dataVolume(
  volumes: EnvironmentVolume[]
): EnvironmentVolume | undefined {
  return volumes.find(
    (volume) =>
      volume.attachment?.mount_path === PLUGIN_DATA_DIR &&
      !volume.attachment.read_only
  )
}

export function pluginDataState(
  volumes: EnvironmentVolume[],
  status: EnvironmentVolumeStatus
): PluginDataState {
  const volume = dataVolume(volumes)
  if (!volume) return { state: 'lost' }
  if (!status.active)
    return {
      state: 'blocked',
      volume,
      reason: volumeBlockerText(status),
      ...(status.setup_path ? { setupPath: status.setup_path } : {}),
    }
  // A volume is given a node by the first deployment that mounts it.
  return volume.node_id == null
    ? { state: 'next', volume }
    : { state: 'kept', volume }
}

/** Query key of a plugin's data state; refreshed with the environment's volumes. */
export function pluginDataQueryKey(environmentId: number) {
  return [...environmentVolumesQueryKey(environmentId), 'plugin-data'] as const
}

export async function readPluginData(
  environmentId: number
): Promise<PluginDataState> {
  const [list, status] = await Promise.all([
    listEnvironmentVolumes(environmentId, 1, VOLUME_PAGE_SIZE),
    getEnvironmentVolumeStatus(environmentId),
  ])
  return pluginDataState(list.volumes, status)
}

/**
 * A refusal this flow decides itself. It carries a problem's `title` and
 * `detail`, so it is announced and shown like a refusal from the server.
 */
export class PluginDataError extends Error {
  readonly title: string
  readonly detail: string
  constructor(title: string, detail: string) {
    super(detail)
    this.name = 'PluginDataError'
    this.title = title
    this.detail = detail
  }
}

async function setWorkloadMode(
  environmentId: number,
  mode: EnvironmentWorkloadMode
) {
  await adminSetEnvironmentWorkloadMode({
    path: { environment_id: environmentId },
    body: { workload_mode: mode },
    throwOnError: true,
  })
}

/**
 * Give the plugin that runs in this environment a volume at its data
 * directory, so its files outlive its container: create the volume, let the
 * environment's deployments mount volumes, and attach it. The next
 * deployment mounts it.
 *
 * Nothing is left half done: a deployment fails while a volume is attached
 * that it cannot mount, so when the volume would not be mounted, what this
 * call changed is put back and the reason is thrown. Calling it again for an
 * environment that has the volume changes nothing.
 */
export async function keepPluginData(
  environmentId: number
): Promise<EnvironmentVolume> {
  const { volumes } = await listEnvironmentVolumes(
    environmentId,
    1,
    VOLUME_PAGE_SIZE
  )
  const before = await getEnvironmentVolumeStatus(environmentId)
  const mounted = dataVolume(volumes)
  if (mounted && before.active) return mounted

  const elsewhere = volumes.find(
    (volume) => volume.attachment?.mount_path === PLUGIN_DATA_DIR
  )
  if (!mounted && elsewhere)
    throw new PluginDataError(
      'The data directory is read-only',
      `The volume ${elsewhere.name} is attached read-only at ${PLUGIN_DATA_DIR}, so the plugin cannot write its files there. Attach it for writing, or detach it, then try again.`
    )
  const named = volumes.find((volume) => volume.name === PLUGIN_DATA_VOLUME)
  if (!mounted && named?.attachment)
    throw new PluginDataError(
      'A volume with this name is in use',
      `The volume ${PLUGIN_DATA_VOLUME} is attached at ${named.attachment.mount_path}. Attach a volume at ${PLUGIN_DATA_DIR} yourself, or detach that one, then try again.`
    )

  // Known before anything is changed: only one replica can mount a volume.
  if (before.replicas !== 1)
    throw new PluginDataError(
      'The volume would not be mounted',
      `This environment runs ${before.replicas} replicas, and a volume is mounted by one replica only. Set its replicas to 1, then try again. Nothing was changed.`
    )

  // What this call did, in order, to put it back if the volume would not be
  // mounted after all.
  const undo: (() => Promise<unknown>)[] = []
  try {
    let volume = mounted ?? named
    if (!volume) {
      const created = await createEnvironmentVolume(environmentId, {
        name: PLUGIN_DATA_VOLUME,
        // Removing the volume record later never removes the plugin's files.
        retain_on_delete: true,
      })
      volume = created
      undo.push(() => deleteEnvironmentVolume(environmentId, created.id))
    }
    if (before.workload_mode !== 'enforce') {
      await setWorkloadMode(environmentId, 'enforce')
      undo.push(() => setWorkloadMode(environmentId, before.workload_mode))
    }
    if (!mounted) {
      const attached = volume
      volume = await attachEnvironmentVolume(environmentId, attached.id, {
        mount_path: PLUGIN_DATA_DIR,
        read_only: false,
      })
      undo.push(() => detachEnvironmentVolume(environmentId, attached.id))
    }
    const after = await getEnvironmentVolumeStatus(environmentId)
    if (!after.active) throw new NotMounted(volumeBlockerText(after))
    return volume
  } catch (error) {
    let putBack = true
    for (const step of undo.reverse()) {
      try {
        await step()
      } catch {
        putBack = false
      }
    }
    // A volume left attached that deployments cannot mount makes them fail.
    if (!putBack)
      throw new PluginDataError(
        'The volume was not set up, and not everything was put back',
        `${pluginDataFailure(error)} Putting back what was changed failed as well: open the service's environment and check its volumes before deploying.`
      )
    if (error instanceof NotMounted)
      throw new PluginDataError(
        'The volume would not be mounted',
        `${sentence(error.message)} Nothing was changed.`
      )
    throw error
  }
}

/** The volume is attached, and deployments would still not mount it. */
class NotMounted extends Error {}

/**
 * The reason a volume could not be set up, from a problem or a refusal here,
 * as a sentence another one can follow: the server's reasons do not all end
 * in a full stop.
 */
export function pluginDataFailure(error: unknown): string {
  if (error instanceof NotMounted) return sentence(error.message)
  if (error && typeof error === 'object') {
    const problem = error as { detail?: unknown; title?: unknown }
    if (typeof problem.detail === 'string' && problem.detail !== '')
      return sentence(problem.detail)
    if (typeof problem.title === 'string' && problem.title !== '')
      return sentence(problem.title)
  }
  return "The volume for the plugin's files could not be set up."
}

function sentence(text: string): string {
  const trimmed = text.trim()
  return /[.!?]$/.test(trimmed) ? trimmed : `${trimmed}.`
}
