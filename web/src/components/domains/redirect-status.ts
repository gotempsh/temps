// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The redirect codes the server answers with; anything else is stored by mistake. */
const REDIRECT_STATUS_CODES = [301, 302, 303, 307, 308]

/**
 * The status a custom domain's redirect is answered with, as the proxy picks
 * it: the stored code when it is a redirect code, otherwise 301 (a redirect
 * saved without one, or an old row holding something else).
 */
export function effectiveRedirectStatus(
  stored: number | null | undefined
): number {
  return stored != null && REDIRECT_STATUS_CODES.includes(stored) ? stored : 301
}
