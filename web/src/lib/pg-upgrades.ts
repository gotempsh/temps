// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getPgUpgrade as readPgUpgrade,
  getPgUpgradeLogs as readPgUpgradeLogs,
  listPgUpgrades as readPgUpgrades,
} from '@/api/client'
import { dataOrThrow } from './api-problem'

/**
 * Helpers for the PostgreSQL major-upgrade endpoints.
 *
 * TODO: move the changes (start, retry, cancel, roll back) to the generated
 * client as well.
 */

/** Why a cluster offers no major upgrade, and what to do instead. */
export const CLUSTER_MAJOR_UPGRADE_REASON =
  'Not available for clusters. Create a new service on the version you want and copy the data with pg_dump.'

export const CLUSTER_MAJOR_UPGRADE_DOCS_URL =
  'https://temps.sh/docs/features/managed-services#cluster-major-version'

export interface PgUpgrade {
  id: number
  service_id: number
  from_version: string
  to_version: string
  from_image: string
  to_image: string
  status: string
  phase: string
  log_id: string
  pre_upgrade_backup_id: number | null
  rollback_volume_name: string | null
  error_message: string | null
  attempt: number
  started_at: string | null
  finished_at: string | null
  created_at: string
}

export interface PgUpgradeLog {
  log_id: string
  content: string
}

export interface StartPgUpgradeBody {
  from_version: string
  to_version: string
  from_image: string
  to_image: string
}

async function readJsonOrThrow<T>(response: Response): Promise<T> {
  if (!response.ok) {
    let detail = response.statusText
    try {
      const body = (await response.json()) as {
        detail?: string
        title?: string
      }
      detail = body.detail || body.title || detail
    } catch {
      // fall through with statusText
    }
    // Carry the HTTP status so callers can tell "not found" from "could not
    // load" and the query retry policy can skip deterministic 4xx answers.
    throw Object.assign(new Error(detail), { status: response.status })
  }
  return (await response.json()) as T
}

export async function listPgUpgrades(serviceId: number): Promise<PgUpgrade[]> {
  return (await dataOrThrow(
    readPgUpgrades({ path: { service_id: serviceId } }),
    'Could not load the upgrades of the service'
  )) as PgUpgrade[]
}

export async function getPgUpgrade(
  serviceId: number,
  upgradeId: number
): Promise<PgUpgrade> {
  return (await dataOrThrow(
    readPgUpgrade({ path: { service_id: serviceId, id: upgradeId } }),
    'Could not load the upgrade'
  )) as PgUpgrade
}

export async function getPgUpgradeLogs(
  serviceId: number,
  upgradeId: number
): Promise<PgUpgradeLog> {
  return dataOrThrow(
    readPgUpgradeLogs({ path: { service_id: serviceId, id: upgradeId } }),
    'Could not load the log of the upgrade'
  )
}

export async function startPgUpgrade(
  serviceId: number,
  body: StartPgUpgradeBody
): Promise<PgUpgrade> {
  const response = await fetch(`/api/external-services/${serviceId}/upgrades`, {
    method: 'POST',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
  return readJsonOrThrow<PgUpgrade>(response)
}

export async function retryPgUpgrade(
  serviceId: number,
  upgradeId: number
): Promise<PgUpgrade> {
  const response = await fetch(
    `/api/external-services/${serviceId}/upgrades/${upgradeId}/retry`,
    { method: 'POST', credentials: 'include' }
  )
  return readJsonOrThrow<PgUpgrade>(response)
}

export async function cancelPgUpgrade(
  serviceId: number,
  upgradeId: number
): Promise<PgUpgrade> {
  const response = await fetch(
    `/api/external-services/${serviceId}/upgrades/${upgradeId}/cancel`,
    { method: 'POST', credentials: 'include' }
  )
  return readJsonOrThrow<PgUpgrade>(response)
}

/**
 * Roll back a completed major upgrade to the pre-upgrade PGDATA volume.
 *
 * Throws the raw problem-details object rather than a plain `Error` so that
 * `handleSensitiveActionError` can detect a STEP_UP_REQUIRED response and
 * open the MFA verification dialog.
 */
export async function rollbackPgUpgrade(
  serviceId: number,
  upgradeId: number
): Promise<PgUpgrade> {
  const response = await fetch(
    `/api/external-services/${serviceId}/upgrades/${upgradeId}/rollback`,
    { method: 'POST', credentials: 'include' }
  )
  if (!response.ok) {
    let problem: Record<string, unknown> = { status: response.status }
    try {
      problem = (await response.json()) as Record<string, unknown>
    } catch {
      problem['detail'] = response.statusText
    }
    throw problem
  }
  return (await response.json()) as PgUpgrade
}

// ---- Phase timeline helpers -------------------------------------------

export const PG_UPGRADE_PHASES = [
  'pre_backup',
  'snapshot',
  'dump',
  'new_container',
  'restore',
  'swap',
  'analyze',
  'completed',
] as const

export type PgUpgradePhase = (typeof PG_UPGRADE_PHASES)[number]

export const PHASE_LABELS: Record<PgUpgradePhase, string> = {
  pre_backup: 'Pre-upgrade backup',
  snapshot: 'Snapshot volume',
  dump: 'Dump old database',
  new_container: 'Create new container',
  restore: 'Restore into new version',
  swap: 'Swap containers',
  analyze: 'ANALYZE planner stats',
  completed: 'Completed',
}

export function phaseIndex(phase: string): number {
  const idx = PG_UPGRADE_PHASES.indexOf(phase as PgUpgradePhase)
  return idx === -1 ? 0 : idx
}

export function isTerminal(status: string): boolean {
  return status === 'completed' || status === 'failed' || status === 'cancelled'
}
