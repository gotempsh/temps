// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { UserSessionResponse } from '@/api/client'

/** How a session was opened, in words. */
export function sessionOrigin(session: UserSessionResponse): string {
  if (session.sso_provider_id == null) return 'Password sign-in'
  return session.sso_provider_name
    ? `Single sign-on (${session.sso_provider_name})`
    : 'Single sign-on'
}

/** When a session was issued, or that it is not known. */
export function sessionIssued(session: UserSessionResponse): string {
  return session.created_at
    ? `Signed in ${new Date(session.created_at).toLocaleString()}`
    : 'Signed in before sign-in times were recorded'
}
