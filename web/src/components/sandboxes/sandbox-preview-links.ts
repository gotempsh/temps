// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'

/** Lifetimes offered for a share link; the API clamps to 24 hours. */
export const PREVIEW_LINK_TTLS = [
  { seconds: 900, label: '15 minutes' },
  { seconds: 3600, label: '1 hour' },
  { seconds: 14_400, label: '4 hours' },
  { seconds: 86_400, label: '24 hours' },
] as const

export const DEFAULT_PREVIEW_LINK_TTL_SECONDS = 3600

export const previewLinkFormSchema = z.object({
  port: z
    .string()
    .trim()
    .refine(
      (value) =>
        /^\d+$/.test(value) && Number(value) >= 1 && Number(value) <= 65_535,
      'Port must be a number from 1 to 65535'
    ),
  path: z
    .string()
    .trim()
    .refine(
      (value) =>
        value === '' || (value.startsWith('/') && !value.startsWith('//')),
      'Path must start with a single /'
    ),
  ttlSeconds: z.string(),
})

export type PreviewLinkFormValues = z.infer<typeof previewLinkFormSchema>

export function toPreviewLinkBody(values: PreviewLinkFormValues): {
  port: number
  path?: string
  ttl_seconds: number
} {
  const path = values.path.trim()
  return {
    port: Number(values.port),
    ...(path ? { path } : {}),
    ttl_seconds: Number(values.ttlSeconds),
  }
}

/**
 * Why a link cannot be created right now, or `null`. Minting needs the
 * sandbox's preview password: without one the API answers 409, and a link
 * would have nothing to gate.
 */
export function previewLinkBlockedReason(options: {
  /** Preview URLs are configured on this install. */
  configured: boolean
  hasPassword: boolean
  destroyed: boolean
  running: boolean
  /**
   * The caller may change this sandbox. A link lets an outsider past the
   * preview password, so minting one needs write access; a project viewer
   * can open the preview but not hand it out.
   */
  canWrite: boolean
  /**
   * The caller reaches this workspace through a project grant. The preview
   * password stays the creator's to set, so a collaborator cannot fix a
   * missing one themselves.
   */
  shared: boolean
}): string | null {
  if (options.destroyed) return 'This sandbox has been destroyed.'
  if (!options.configured) {
    return 'Preview URLs are not configured on this install, so there is nothing to link to. Configure a preview domain in the platform settings first.'
  }
  if (!options.canWrite) {
    return 'Your project role lets you open this preview but not share it. Creating a link needs write access (Deployer or above); ask the workspace creator or a project admin.'
  }
  if (!options.hasPassword && options.shared) {
    // A collaborator never sees the hint, so all they can know is whether the
    // preview is behind a password now; a stored one may just be switched off.
    return "This workspace's preview is not behind a password, and share links only work while it is. Ask its creator to turn on password access."
  }
  if (!options.hasPassword) {
    return 'Set a preview password first. Share links are minted against it, and without one the preview has nothing to gate.'
  }
  if (!options.running) {
    return 'The sandbox is not running, so a link would have nothing to open. Start it first.'
  }
  return null
}

/**
 * When a link stops working, as a wall-clock time. `expires_at` from the API
 * is an ISO 8601 timestamp. An absolute time never goes stale on screen the way a
 * "in 1 h" label computed once would.
 */
export function previewLinkExpiry(
  /** ISO 8601, as the API returns it. */
  expiresAt: string,
  options: { locale?: string; timeZone?: string } = {}
): string {
  // Date and time are formatted separately and joined here: a combined
  // `toLocaleString` uses a locale-data-version-dependent connector
  // ("Jan 1, 12:30 PM" in one ICU release, "Jan 1 at 12:30 PM" in another).
  const at = new Date(expiresAt)
  const day = at.toLocaleDateString(options.locale, {
    month: 'short',
    day: 'numeric',
    timeZone: options.timeZone,
  })
  const time = at.toLocaleTimeString(options.locale, {
    hour: 'numeric',
    minute: '2-digit',
    timeZone: options.timeZone,
  })
  const formatted = `${day}, ${time}`
  return `expires ${formatted}`
}
