// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { UpdateCustomDomainRequest } from '@/api/client'

export interface DomainFormInput {
  domain: string
  environment: string
  redirectTo?: string
  statusCode?: number
  serviceName?: string
}

/**
 * The body that saves the domain form over an existing domain. The API keeps
 * every field a request leaves out, so the form says what it means: an empty
 * redirect is sent as `redirect_to: ""` (which clears the redirect and its
 * status code) and an empty service as `service_name: ""`. The branch is not
 * on the form, so it is left out and kept.
 */
export function buildDomainUpdateBody(
  data: DomainFormInput
): UpdateCustomDomainRequest {
  const redirect = data.redirectTo?.trim() ?? ''
  return {
    domain: data.domain,
    environment_id: parseInt(data.environment, 10),
    redirect_to: redirect,
    ...(redirect ? { status_code: data.statusCode } : {}),
    service_name: data.serviceName ?? '',
  }
}
