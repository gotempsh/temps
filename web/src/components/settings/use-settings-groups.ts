// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useConsoleExtensions } from '@temps-sdk/console-kit'
import { useMemo } from 'react'
import { useLocation } from 'react-router'
import { AUDIT_LOGS_URL } from '@/components/dashboard/primary-navigation'
import { useCanViewAuditLogs } from '@/hooks/useAuditAccess'
import {
  OPTIONAL_AREAS,
  isAreaOn,
  type ConsoleAreas,
} from '@/lib/console-areas/areas'
import { useConsoleAreas } from '@/lib/console-areas/store'
import {
  mergeSettingsNavigationGroups,
  settingsNavigationGroups,
  type SettingsNavigationGroup,
} from './settings-navigation'

/** `groups` without the audit log, for a role that cannot read it. */
export function withoutRestrictedSettings(
  groups: readonly SettingsNavigationGroup[],
  canViewAuditLogs: boolean
): SettingsNavigationGroup[] {
  return groups
    .map((group) => ({
      ...group,
      items: group.items.filter(
        (item) => canViewAuditLogs || item.url !== AUDIT_LOGS_URL
      ),
    }))
    .filter((group) => group.items.length > 0)
}

/**
 * `groups` without the areas the reader switched off (`lib/console-areas`).
 * The one whose page is shown stays, so the menu still says where they are.
 */
export function withoutAreasOff(
  groups: readonly SettingsNavigationGroup[],
  areas: ConsoleAreas,
  pathname: string
): SettingsNavigationGroup[] {
  return groups
    .map((group) => ({
      ...group,
      items: group.items.filter((item) => {
        // By its page, not its id: an extension's entry may share an id.
        const area = OPTIONAL_AREAS.find((other) => other.url === item.url)
        return (
          !area ||
          isAreaOn(areas, area.id) ||
          item.ownsPath?.(pathname) === true
        )
      }),
    }))
    .filter((group) => group.items.length > 0)
}

/**
 * The settings groups a user's menus list: the built-in ones, what
 * extensions add, the audit log only for the roles that can read it, and
 * no area the reader switched off.
 */
export function useSettingsGroups(): SettingsNavigationGroup[] {
  const { settingsNavItems } = useConsoleExtensions()
  const canViewAuditLogs = useCanViewAuditLogs()
  const areas = useConsoleAreas()
  const { pathname } = useLocation()
  return useMemo(
    () =>
      withoutAreasOff(
        withoutRestrictedSettings(
          mergeSettingsNavigationGroups(
            settingsNavigationGroups,
            settingsNavItems
          ),
          canViewAuditLogs
        ),
        areas,
        pathname
      ),
    [settingsNavItems, canViewAuditLogs, areas, pathname]
  )
}
