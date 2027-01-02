// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AreaTranslator } from '@/i18n'

/**
 * What the sign-in page says for an opaque SSO error code (from
 * `login_error_code_for` in `oidc_handler.rs`): `sso.error.<code>` in `auth`.
 * The server returns codes instead of raw IdP text so we don't leak IdP error
 * descriptions into the browser URL / history / Referer. An unknown code gets
 * a generic message.
 */
export function oidcErrorMessage(
  t: AreaTranslator<'auth'>,
  reason: string | null
): string {
  const key = `sso.error.${reason}`
  return t.has(key) ? t(key) : t('sso.error.generic')
}
