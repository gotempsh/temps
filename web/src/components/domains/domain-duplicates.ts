// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DomainResponse } from '@/api/client/types.gen'
import { isServingCert } from '@/lib/domain-status'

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

/**
 * What deleting this row does. A duplicate can have the very name of the live
 * row, so the text says which of the two it is.
 */
export function deleteConsequences(
  domain: Pick<DomainResponse, 'id' | 'duplicate_of'>
): string {
  return domain.duplicate_of != null
    ? `This is the duplicate with ID ${domain.id}. Only this row, its own certificates and its certificate order are removed; the domain in use is not touched. If that order left TXT records in your DNS provider, open this duplicate first: its page lists the ones to remove.`
    : `This is the domain in use (ID ${domain.id}). All TLS certificates issued for it are removed with it.`
}

/**
 * Whether the row is a wildcard whose certificate is served, also while its
 * last renewal failed.
 */
export function isServedWildcard(
  domain: Pick<DomainResponse, 'duplicate_of' | 'is_wildcard' | 'status'>
): boolean {
  return (
    domain.is_wildcard &&
    isServingCert(domain.status) &&
    !isDuplicateDomain(domain)
  )
}

export function countDuplicates(domains: readonly DuplicateFields[]): number {
  return domains.filter(isDuplicateDomain).length
}
