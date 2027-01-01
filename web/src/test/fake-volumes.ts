// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  EnvironmentVolumeResponse,
  EnvironmentWorkloadMode,
} from '@/api/client/types.gen'
import { jsonResponse } from './fetch-mock'

type Handler = (request: Request) => Response | Promise<Response>

/** Volume ids are answered from 1 up to this one. */
const MOST_VOLUMES = 20

export interface FakeVolumesOptions {
  volumes?: EnvironmentVolumeResponse[]
  mode?: EnvironmentWorkloadMode
  replicas?: number
  /** The service's slug, for the page the status sends an operator to. */
  slug?: string
  /** Refusals by route (`"METHOD /path"`), answered instead of the change. */
  refuse?: Record<string, () => Response>
}

/** A volume as the server answers it, detached unless a mount path is given. */
export function fakeVolume(
  id: number,
  name: string,
  mountPath?: string,
  extra: Partial<EnvironmentVolumeResponse> = {}
): EnvironmentVolumeResponse {
  return {
    id,
    name,
    environment_id: 9,
    backing: 'named',
    retain_on_delete: true,
    node_id: null,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    ...(mountPath
      ? { attachment: { mount_path: mountPath, read_only: false } }
      : {}),
    ...extra,
  }
}

/**
 * The volume routes of one environment, answering as the server does: a
 * deployment mounts the attached volumes only in `enforce` mode, with one
 * replica and data that lives on the control plane, and a volume is given a
 * node by the first deployment that mounts it. Spread `routes` into `mockApi`; `volumes` and `mode()` are what the
 * environment holds after the calls.
 */
export function fakeVolumes(
  environmentId: number,
  options: FakeVolumesOptions = {}
) {
  const volumes = [...(options.volumes ?? [])]
  let mode: EnvironmentWorkloadMode = options.mode ?? 'legacy'
  const replicas = options.replicas ?? 1
  const slug = options.slug ?? 'reports'
  const base = `/internal/environments/${environmentId}`
  let nextId = Math.max(0, ...volumes.map((volume) => volume.id)) + 1

  function blocker(): string | null {
    if (mode !== 'enforce')
      return `Environment ${environmentId} has workload_mode '${mode}'; volumes are mounted only through the workload plane. Set workload_mode to enforce, or detach the volumes`
    if (replicas !== 1)
      return `Environment ${environmentId} runs ${replicas} replicas; a node-local volume can be mounted by one replica only. Set replicas to 1, or detach the volumes`
    // Replicas with volumes run only on the control plane, node 0.
    const node = volumes.find(
      (volume) => volume.attachment && volume.node_id != null
    )?.node_id
    if (node != null && node !== 0)
      return `A volume of environment ${environmentId} lives on node ${node}; deployment replicas with volumes run only on the control plane (node 0) in this release, so the replica would stay unscheduled. Move the workload's data to a volume on node 0`
    return null
  }

  const routes: Record<string, Handler> = {
    [`GET ${base}/volumes`]: () =>
      jsonResponse({
        volumes,
        total: volumes.length,
        page: 1,
        page_size: 100,
      }),
    [`GET ${base}/volumes/status`]: () => {
      const attached = volumes.filter((volume) => volume.attachment).length
      const reason = blocker()
      return jsonResponse({
        environment_id: environmentId,
        workload_mode: mode,
        replicas,
        attached,
        active: attached > 0 && reason === null,
        reason,
        setup_path: reason
          ? `/projects/${slug}/environments?environment=${environmentId}`
          : null,
      })
    },
    [`POST ${base}/volumes`]: async (request) => {
      const body = (await request.json()) as {
        name: string
        retain_on_delete?: boolean
      }
      const volume = fakeVolume(nextId++, body.name, undefined, {
        environment_id: environmentId,
        retain_on_delete: body.retain_on_delete ?? false,
      })
      volumes.push(volume)
      return jsonResponse(volume, 201)
    },
    [`PUT ${base}/workload-mode`]: async (request) => {
      const body = (await request.json()) as {
        workload_mode: EnvironmentWorkloadMode
      }
      mode = body.workload_mode
      return jsonResponse({
        environment_id: environmentId,
        workload_mode: mode,
      })
    },
  }

  const missing = () => jsonResponse({ title: 'Volume not found' }, 404)
  const held = (id: number) => volumes.find((entry) => entry.id === id)
  // Registered ahead for the ids a test can reach: `mockApi` is given a copy
  // of this table, so a route added when a volume is created would be lost.
  for (let id = 1; id <= MOST_VOLUMES; id += 1) {
    routes[`PUT ${base}/volumes/${id}/attachment`] = async (request) => {
      const volume = held(id)
      if (!volume) return missing()
      volume.attachment = (await request.json()) as {
        mount_path: string
        read_only: boolean
      }
      return jsonResponse(volume)
    }
    routes[`DELETE ${base}/volumes/${id}/attachment`] = () => {
      const volume = held(id)
      if (!volume) return missing()
      volume.attachment = null
      return jsonResponse(volume)
    }
    routes[`DELETE ${base}/volumes/${id}`] = () => {
      const volume = held(id)
      if (!volume) return missing()
      volumes.splice(volumes.indexOf(volume), 1)
      return jsonResponse({ volume, backing_removed: false })
    }
  }

  // A refusal answers instead of the change, which is then not made.
  for (const [route, refusal] of Object.entries(options.refuse ?? {}))
    routes[route] = refusal

  return { routes, volumes, mode: () => mode }
}
