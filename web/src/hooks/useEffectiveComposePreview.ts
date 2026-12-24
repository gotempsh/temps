// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import type { ComposeSecurityResponse } from '@/api/client'
import {
  fetchComposePreview,
  type ComposePreviewRepository,
  type ComposePreviewRequest,
} from '@/lib/compose-preview'
import { effectiveDisabledChecks } from '@/lib/compose-security-host-policy'

interface EffectiveComposePreviewInput {
  projectId: number
  /** Null until the repository is known; nothing is requested before that. */
  repository: ComposePreviewRepository | null
  request: Omit<ComposePreviewRequest, 'previewPolicy' | 'projectId'>
  /** The project's stored policy and what the server's host policy pins. */
  security: ComposeSecurityResponse | undefined
  enabled: boolean
}

/**
 * The redacted Compose document Temps will deploy.
 *
 * It is previewed with the exceptions that apply, not the ones that are
 * stored: a deployment ignores an exception for a check the host policy
 * pins, so a preview that kept it would accept a file every deployment
 * rejects. The stored policy itself is left alone.
 */
export function useEffectiveComposePreview({
  projectId,
  repository,
  request,
  security,
  enabled,
}: EffectiveComposePreviewInput) {
  const disabledChecks = security
    ? effectiveDisabledChecks(
        security.policy.disabled_checks ?? [],
        security.host_pinned_checks ?? []
      )
    : undefined
  return useQuery({
    // Connected previews check against this project's saved environment, so
    // two projects on the same repository must not share a result.
    queryKey: [
      'effective-compose-preview',
      projectId,
      repository,
      request,
      disabledChecks,
    ],
    queryFn: ({ signal }) =>
      fetchComposePreview(
        repository!,
        {
          ...request,
          previewPolicy: { disabled_checks: disabledChecks },
          // Connected repositories run the deploy-time check with the saved
          // policy and the production environment's variables.
          projectId: repository!.kind === 'public' ? undefined : projectId,
        },
        signal
      ),
    enabled: enabled && repository !== null && security !== undefined,
    retry: false,
  })
}
