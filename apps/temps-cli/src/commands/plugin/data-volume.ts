// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import {
  adminAttachEnvironmentVolume,
  adminCreateEnvironmentVolume,
  adminDeleteEnvironmentVolume,
  adminDetachEnvironmentVolume,
  adminEnvironmentVolumeStatus,
  adminListEnvironmentVolumes,
  adminSetEnvironmentWorkloadMode,
} from "../../api/sdk.gen.js";
import type {
  EnvironmentVolumeResponse,
  EnvironmentVolumeStatusResponse,
  EnvironmentWorkloadMode,
} from "../../api/types.gen.js";
import { client, getErrorMessage } from "../../lib/api-client.js";

/**
 * Where a plugin that runs as a service keeps its files unless it is told
 * otherwise (`DEFAULT_SERVICE_DATA_DIR` in the plugin SDK).
 */
export const PLUGIN_DATA_DIR = "/data";

/** The name of the volume Temps creates for a plugin's files. */
export const PLUGIN_DATA_VOLUME = "data";

/** The most volumes asked for at once: the most the server gives. */
const VOLUME_PAGE_SIZE = 100;

/**
 * What happens to the files a plugin writes in its data directory when its
 * container is replaced, which every update does:
 *
 * - `kept`: a volume is mounted there and a deployment has used it;
 * - `next`: a volume is attached and the next deployment mounts it;
 * - `blocked`: a volume is attached, but deployments would not mount it;
 * - `lost`: no volume, so the files go with the container.
 */
export type PluginDataState = "kept" | "next" | "blocked" | "lost";

interface Volumes {
  volumes: EnvironmentVolumeResponse[];
  status: EnvironmentVolumeStatusResponse;
}

async function volumesOf(environmentId: number): Promise<Volumes> {
  const path = { environment_id: environmentId };
  const [list, status] = await Promise.all([
    adminListEnvironmentVolumes({
      client,
      path,
      query: { page: 1, page_size: VOLUME_PAGE_SIZE },
    }),
    adminEnvironmentVolumeStatus({ client, path }),
  ]);
  if (list.error || !list.data) throw new Error(getErrorMessage(list.error));
  if (status.error || !status.data)
    throw new Error(getErrorMessage(status.error));
  return { volumes: list.data.volumes, status: status.data };
}

/** The volume mounted for writing at the plugin's data directory, if any. */
function dataVolume(
  volumes: EnvironmentVolumeResponse[],
): EnvironmentVolumeResponse | undefined {
  return volumes.find(
    (volume) =>
      volume.attachment?.mount_path === PLUGIN_DATA_DIR &&
      !volume.attachment.read_only,
  );
}

export function pluginDataState({ volumes, status }: Volumes): PluginDataState {
  const volume = dataVolume(volumes);
  if (!volume) return "lost";
  if (!status.active) return "blocked";
  // A volume is given a node by the first deployment that mounts it.
  return volume.node_id == null ? "next" : "kept";
}

export async function readPluginData(
  environmentId: number,
): Promise<PluginDataState> {
  return pluginDataState(await volumesOf(environmentId));
}

/** A reason another sentence can follow: not every one ends in a full stop. */
export function sentence(text: string): string {
  const trimmed = text.trim();
  return /[.!?]$/.test(trimmed) ? trimmed : `${trimmed}.`;
}

/** Why attached volumes would not be mounted, in the server's words. */
function blocker(status: EnvironmentVolumeStatusResponse): string {
  return (
    status.reason ??
    "Volumes are mounted only when the environment runs one replica and the data lives on the control plane."
  );
}

export interface KeptPluginData {
  volume: EnvironmentVolumeResponse;
  /**
   * What this call changed: it attached a volume, it only let the
   * environment's deployments mount the one that was attached, or nothing.
   */
  changed: "attached" | "mountable" | null;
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
  environmentId: number,
): Promise<KeptPluginData> {
  const path = { environment_id: environmentId };
  const { volumes, status: before } = await volumesOf(environmentId);
  const mounted = dataVolume(volumes);
  if (mounted && before.active) return { volume: mounted, changed: null };

  const elsewhere = volumes.find(
    (volume) => volume.attachment?.mount_path === PLUGIN_DATA_DIR,
  );
  if (!mounted && elsewhere)
    throw new Error(
      `The volume ${elsewhere.name} is attached read-only at ${PLUGIN_DATA_DIR}, so the plugin cannot write its files there. Attach it for writing, or detach it.`,
    );
  const named = volumes.find((volume) => volume.name === PLUGIN_DATA_VOLUME);
  if (!mounted && named?.attachment)
    throw new Error(
      `The volume ${PLUGIN_DATA_VOLUME} is attached at ${named.attachment.mount_path}. Attach a volume at ${PLUGIN_DATA_DIR} yourself, or detach that one.`,
    );

  // Known before anything is changed: only one replica can mount a volume.
  if (before.replicas !== 1)
    throw new Error(
      `The environment runs ${before.replicas} replicas, and a volume is mounted by one replica only. Set its replicas to 1.`,
    );

  const setMode = async (mode: EnvironmentWorkloadMode) => {
    const { error } = await adminSetEnvironmentWorkloadMode({
      client,
      path,
      body: { workload_mode: mode },
    });
    if (error) throw new Error(getErrorMessage(error));
  };
  // What this call did, in order, to put it back if the volume would not be
  // mounted after all.
  const undo: Array<() => Promise<void>> = [];
  try {
    let volume = mounted ?? named;
    if (!volume) {
      const created = await adminCreateEnvironmentVolume({
        client,
        path,
        // Removing the volume record later never removes the plugin's files.
        body: { name: PLUGIN_DATA_VOLUME, retain_on_delete: true },
      });
      if (created.error || !created.data)
        throw new Error(getErrorMessage(created.error));
      const id = created.data.id;
      volume = created.data;
      undo.push(async () => {
        const { error } = await adminDeleteEnvironmentVolume({
          client,
          path: { ...path, volume_id: id },
        });
        if (error) throw new Error(getErrorMessage(error));
      });
    }
    if (before.workload_mode !== "enforce") {
      await setMode("enforce");
      undo.push(() => setMode(before.workload_mode));
    }
    if (!mounted) {
      const id = volume.id;
      const attached = await adminAttachEnvironmentVolume({
        client,
        path: { ...path, volume_id: id },
        body: { mount_path: PLUGIN_DATA_DIR, read_only: false },
      });
      if (attached.error || !attached.data)
        throw new Error(getErrorMessage(attached.error));
      volume = attached.data;
      undo.push(async () => {
        const { error } = await adminDetachEnvironmentVolume({
          client,
          path: { ...path, volume_id: id },
        });
        if (error) throw new Error(getErrorMessage(error));
      });
    }
    const after = await volumesOf(environmentId);
    if (!after.status.active) throw new Error(blocker(after.status));
    return { volume, changed: mounted ? "mountable" : "attached" };
  } catch (error) {
    let putBack = true;
    for (const step of undo.reverse()) {
      try {
        await step();
      } catch {
        putBack = false;
      }
    }
    // A volume left attached that deployments cannot mount makes them fail.
    if (!putBack)
      throw new Error(
        `${sentence(getErrorMessage(error))} Putting back what was changed failed as well: check the environment's volumes (temps environments volumes list) before deploying.`,
      );
    throw error;
  }
}
