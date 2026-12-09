// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** Where a project's conversion goals are listed and added. */
export function conversionsHref(projectSlug: string): string {
  return `/projects/${projectSlug}/analytics/conversions`
}

/** A card of the analytics settings page, addressable by its hash. */
export type AnalyticsSettingsSection = 'visitor-identity' | 'identify-users'

/** The analytics settings page, scrolled to `section` when given. */
export function analyticsSettingsHref(
  projectSlug: string,
  section?: AnalyticsSettingsSection
): string {
  const page = `/projects/${projectSlug}/analytics/settings`
  return section ? `${page}#${section}` : page
}
