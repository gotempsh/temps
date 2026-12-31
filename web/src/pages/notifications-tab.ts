// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The tab a `?tab=` value opens; anything unknown opens Providers. */
export function channelsTab(
  tab: string | null
): 'providers' | 'routes' | 'security' {
  return tab === 'routes' || tab === 'security' ? tab : 'providers'
}
