// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { InboundDomainResponse } from '@/api/client'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useQueries } from '@tanstack/react-query'
import { fetchLinkedProjectIds } from './inbound-queries'

/** A receiving domain the viewer may add addresses on. */
export interface AddressDomain {
  domain: InboundDomainResponse
  /** Projects an address on it may belong to; undefined = any project. */
  projectIds?: number[]
}

/**
 * The receiving domains the viewer may add addresses on. An instance
 * administrator may use every domain for every project; anyone else only a
 * domain an administrator linked to a project of theirs. The server enforces
 * the same rule.
 */
export function useAddressDomains(receiving: InboundDomainResponse[]): {
  available: AddressDomain[]
  isPending: boolean
  error: Error | null
} {
  const isAdmin = useIsInstanceAdmin()
  const links = useQueries({
    queries: (isAdmin ? [] : receiving).map((domain) => ({
      queryKey: ['email-domain-linked-projects', domain.email_domain_id],
      queryFn: () => fetchLinkedProjectIds(domain.email_domain_id),
    })),
  })
  if (isAdmin) {
    return {
      available: receiving.map((domain) => ({ domain })),
      isPending: false,
      error: null,
    }
  }
  return {
    available: receiving.flatMap((domain, i) => {
      const projectIds = links[i]?.data ?? []
      return projectIds.length > 0 ? [{ domain, projectIds }] : []
    }),
    isPending: links.some((link) => link.isPending),
    error: links.find((link) => link.error)?.error ?? null,
  }
}
