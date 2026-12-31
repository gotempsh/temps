// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { AUDIT_LOGS_URL } from '@/components/dashboard/primary-navigation'
import { settingsNavigationGroups } from './settings-navigation'
import { EVERYTHING, SIMPLE, withArea } from '@/lib/console-areas/areas'
import {
  withoutAreasOff,
  withoutRestrictedSettings,
} from './use-settings-groups'

const urls = (groups: typeof settingsNavigationGroups) =>
  groups.flatMap((group) => group.items.map((item) => item.url))

describe('withoutRestrictedSettings', () => {
  test('an administration role sees every settings page', () => {
    expect(
      urls(withoutRestrictedSettings(settingsNavigationGroups, true))
    ).toEqual(urls(settingsNavigationGroups))
  })

  test('another role does not get an entry to the audit log', () => {
    const visible = withoutRestrictedSettings(settingsNavigationGroups, false)
    expect(urls(visible)).not.toContain(AUDIT_LOGS_URL)
    expect(urls(visible)).toHaveLength(
      urls(settingsNavigationGroups).length - 1
    )
    // The registry itself is left as it was.
    expect(urls(settingsNavigationGroups)).toContain(AUDIT_LOGS_URL)
  })

  test('a group left with nothing is not listed', () => {
    const access = settingsNavigationGroups.find(
      (group) => group.label === 'Access'
    )
    const audit = access!.items.find((item) => item.url === AUDIT_LOGS_URL)
    const only = [{ label: 'Access', items: [audit!] }]
    expect(only[0].items[0].url).toBe(AUDIT_LOGS_URL)
    expect(withoutRestrictedSettings(only, false)).toEqual([])
  })
})

describe('withoutAreasOff', () => {
  test('a console with every area lists every settings page', () => {
    expect(
      urls(withoutAreasOff(settingsNavigationGroups, EVERYTHING, '/settings'))
    ).toEqual(urls(settingsNavigationGroups))
  })

  test('a console that starts simple keeps Git and the settings pages, not the optional areas', () => {
    const listed = urls(
      withoutAreasOff(settingsNavigationGroups, SIMPLE, '/settings')
    )
    expect(listed).toContain('/git-providers')
    expect(listed).toContain('/settings/users')
    expect(listed).toContain('/settings/console')
    for (const url of [
      '/email',
      '/status-pages',
      '/workflows',
      '/proxy',
      '/ai-gateway',
      '/setup/ai',
      '/sandboxes',
      '/vault',
    ])
      expect(listed).not.toContain(url)
    // The AI group is left with nothing, so it is not a heading either.
    expect(
      withoutAreasOff(settingsNavigationGroups, SIMPLE, '/settings').map(
        (group) => group.label
      )
    ).not.toContain('AI')
  })

  test('switching one area on lists that one', () => {
    const listed = urls(
      withoutAreasOff(
        settingsNavigationGroups,
        withArea(SIMPLE, 'email', true),
        '/settings'
      )
    )
    expect(listed).toContain('/email')
    expect(listed).not.toContain('/vault')
  })

  test('the area whose page is shown stays, so the menu says where the reader is', () => {
    const listed = urls(
      withoutAreasOff(settingsNavigationGroups, SIMPLE, '/proxy-logs')
    )
    expect(listed).toContain('/proxy')
    expect(listed).not.toContain('/email')
  })

  test("an extension's entry is never taken for an area by its id", () => {
    const groups = [
      {
        label: 'Extensions',
        items: [
          {
            id: 'email',
            title: 'Email reports',
            url: '/settings/x/reports',
            icon: () => null,
          },
        ],
      },
    ]
    expect(urls(withoutAreasOff(groups, SIMPLE, '/settings'))).toEqual([
      '/settings/x/reports',
    ])
  })
})
