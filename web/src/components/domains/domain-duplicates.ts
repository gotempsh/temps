// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DomainResponse } from '@/api/client/types.gen'

type DuplicateFields = Pick<DomainResponse, 'duplicate_of'>

/**
 * A row set aside for the live row of the same name: older builds stored a
 * name once per spelling (`App.example.com`, `app.example.com`), and only one
 * row per name is served, renewed or issued for now.
 */
export function isDuplicateDomain(domain: DuplicateFields): boolean {
  return domain.duplicate_of != null
}

/** The badge a duplicate row shows, or `null` for a live row. */
export function duplicateLabel(domain: DuplicateFields): string | null {
  return domain.duplicate_of != null
    ? `Duplicate of ${domain.duplicate_of}`
    : null
}

export function countDuplicates(domains: readonly DuplicateFields[]): number {
  return domains.filter(isDuplicateDomain).length
}
