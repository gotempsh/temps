// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Where a new standalone service runs, as the create form offers it.
 *
 * A control plane started with `--profile control-plane` runs no containers
 * (`local_workloads: false` in the node capability), so offering it as a
 * target only produces a rejected create. There the form offers workers
 * only and starts on the first one; elsewhere it behaves as before (the
 * control plane, unless the user picks a worker).
 *
 * The default applies only until the user picks a target. A picked target
 * that stops being offered (its worker went offline or started draining)
 * is never swapped for another machine: the placement has no value until
 * the user picks again.
 */

/** Select value of the control plane. */
export const CONTROL_PLANE_PLACEMENT = 'control-plane'

export interface StandalonePlacement {
  /** Whether the control plane is listed as a target. */
  offerControlPlane: boolean
  /** The selected value: a worker id, the control plane, or none. */
  value: string | null
  /** No target can run the service (no local workloads, no worker). */
  noTarget: boolean
  /**
   * The target the user picked is no longer offered; `value` is `null`
   * until they pick another.
   */
  chosenUnavailable: boolean
}

/**
 * The placement to show and submit.
 *
 * `chosen` is what the user picked, if anything. `localWorkloads` is the
 * capability's flag; `undefined` (still loading, or a server without the
 * endpoint) keeps the previous behaviour.
 */
export function standalonePlacement(
  chosen: string | null,
  localWorkloads: boolean | undefined,
  workerIds: readonly number[]
): StandalonePlacement {
  const offerControlPlane = localWorkloads !== false
  const workers = workerIds.map(String)
  const noTarget = !offerControlPlane && workers.length === 0
  if (chosen !== null) {
    const offered =
      chosen === CONTROL_PLANE_PLACEMENT
        ? offerControlPlane
        : workers.includes(chosen)
    return offered
      ? { offerControlPlane, value: chosen, noTarget, chosenUnavailable: false }
      : { offerControlPlane, value: null, noTarget, chosenUnavailable: true }
  }
  const value = offerControlPlane
    ? CONTROL_PLANE_PLACEMENT
    : (workers[0] ?? null)
  return { offerControlPlane, value, noTarget, chosenUnavailable: false }
}

/** A selected cluster stays editable when a target disappears, but cannot
 * be submitted until the operator repairs the placement or chooses standalone.
 */
export function clusterPlacementAvailable(
  memberNodeIds: readonly (number | null | undefined)[],
  workerIds: readonly number[],
  offerControlPlane: boolean
): boolean {
  return (
    workerIds.length > 0 &&
    memberNodeIds.length > 0 &&
    memberNodeIds.every((id) =>
      id == null ? offerControlPlane : workerIds.includes(id)
    )
  )
}

/** The `node_id` a placement value sends: `null` for the control plane. */
export function placementNodeId(value: string | null): number | null {
  if (value === null || value === CONTROL_PLANE_PLACEMENT) return null
  const id = Number(value)
  return Number.isInteger(id) ? id : null
}

/** Where the list of worker nodes the picker offers stands. */
export type WorkerListLoad = 'pending' | 'error' | 'loaded'

/**
 * What the "Runs on" field shows.
 *
 * - `hidden`: the control plane is the only choice and a valid one.
 * - `loading` / `load-error`: the workers are the only choice and their list
 *   has not loaded (yet); never reported as "no machine" before it has.
 * - `no-target`: the list loaded and nothing can run the service.
 * - `picker`: there is something to choose, including when the machine the
 *   user picked is gone and the control plane is all that is left.
 */
export type PlacementFieldView =
  'hidden' | 'loading' | 'load-error' | 'no-target' | 'picker'

export function placementFieldView(
  placement: StandalonePlacement,
  workerCount: number,
  workers: WorkerListLoad
): PlacementFieldView {
  if (workerCount === 0 && !placement.offerControlPlane) {
    if (workers === 'pending') return 'loading'
    if (workers === 'error') return 'load-error'
    return 'no-target'
  }
  if (workerCount === 0 && !placement.chosenUnavailable) return 'hidden'
  return 'picker'
}
