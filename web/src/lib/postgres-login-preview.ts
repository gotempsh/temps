// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { PostgresLoginDatabasePreview } from '@/api/client'

type Outcome = PostgresLoginDatabasePreview['outcome']

const LABELS: Record<Outcome, string> = {
  new: 'New database',
  ready: 'Ready',
  already_scoped: 'In use',
  unsupported: 'Not supported',
  blocked: 'Blocked',
  unknown: 'Not checked',
}

export function previewLabel(outcome: Outcome): string {
  return LABELS[outcome]
}

/** Outcomes the operator has to act on before the next deployment. */
export function previewNeedsAttention(outcome: Outcome): boolean {
  return outcome === 'blocked' || outcome === 'unknown'
}

/** What the next deployment does to the database, in one line per fact. */
export function previewDetails(
  database: Pick<
    PostgresLoginDatabasePreview,
    'outcome' | 'objects' | 'reasons' | 'administrator_extensions'
  >
): string[] {
  const details = [...database.reasons]
  if (database.outcome === 'ready') {
    details.push(
      database.objects === 1
        ? '1 object changes owner'
        : `${database.objects} objects change owner`
    )
  }
  if (database.administrator_extensions.length > 0) {
    details.push(
      `Only an administrator can update: ${database.administrator_extensions.join(', ')}`
    )
  }
  return details
}
