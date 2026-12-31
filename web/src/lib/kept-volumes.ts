// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { RemovalWithKeptVolumes } from '@/api/client/types.gen'
import { toast } from 'sonner'

/**
 * Say which data volumes the removal of a cluster, or of one of its members,
 * left on their host. Nothing in Temps lists them afterwards, so the notice
 * stays until it is dismissed. An ordinary removal answers without a body.
 */
export function announceKeptVolumes(
  removal: RemovalWithKeptVolumes | void | null
) {
  for (const volume of removal?.kept_volumes ?? []) {
    const place =
      volume.node_id == null ? 'the control plane' : `node ${volume.node_id}`
    toast.warning(`Volume ${volume.volume_name} was left on ${place}`, {
      description: volume.reason,
      duration: Infinity,
      closeButton: true,
    })
  }
}
