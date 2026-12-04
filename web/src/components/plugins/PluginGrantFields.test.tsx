// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { PluginGrantFields } from './PluginGrantFields'
import {
  emptyPluginGrants,
  pluginPermissionValues,
  type PluginApiPermissionRequest,
  type PluginGrantsValues,
} from '@/lib/plugin-grants'

test('permissions default to unchecked shared controls with explicit scope', () => {
  const markup = renderToStaticMarkup(
    <PluginGrantFields value={emptyPluginGrants()} onChange={() => {}} />
  )
  expect(markup.match(/aria-checked="false"/g)).toHaveLength(
    pluginPermissionValues.length
  )
  expect(markup).toContain('Permission requirements are not published')
  expect(markup).toContain('Nothing is granted by default')
  expect(markup).not.toContain('AI calls per day')
})

test('AI approval exposes limits and distinguishes call limits from a money budget', () => {
  const markup = renderToStaticMarkup(
    <PluginGrantFields
      value={{ ...emptyPluginGrants(), permissions: ['ai_generate'] }}
      onChange={() => {}}
    />
  )
  expect(markup).toContain('AI calls per day')
  expect(markup).toContain('Maximum output tokens per call')
  expect(markup).toContain('not a currency budget')
})

test('like an app permission screen, only what the plugin asks for is listed', () => {
  const markup = renderToStaticMarkup(
    <PluginGrantFields
      value={emptyPluginGrants()}
      requested={['ai_generate', 'api_write']}
      onChange={() => {}}
    />
  )
  expect(markup.match(/role="checkbox"/g)).toHaveLength(2)
  expect(markup).toContain('Use AI')
  expect(markup).toContain('Change things in Temps')
  expect(markup).not.toContain('Read deployments')
  expect(markup).toContain('This plugin asks for the access listed here')
  expect(markup).toContain('Nothing is granted by default')
})

test('a permission the plugin stopped asking for stays listed so it can be taken away', () => {
  const markup = renderToStaticMarkup(
    <PluginGrantFields
      value={{ ...emptyPluginGrants(), permissions: ['deployments_read'] }}
      requested={['ai_generate']}
      onChange={() => {}}
    />
  )
  expect(markup.match(/role="checkbox"/g)).toHaveLength(2)
  expect(markup).toContain('Read deployments')
  expect(markup).toContain('No longer requested by this plugin')
  // It can be unchecked, not checked again.
  expect(markup).toContain('aria-checked="true"')
})

test('a plugin that asks for nothing has nothing to allow', () => {
  const markup = renderToStaticMarkup(
    <PluginGrantFields
      value={emptyPluginGrants()}
      requested={[]}
      onChange={() => {}}
    />
  )
  expect(markup).toContain('No host API permissions requested')
  expect(markup).not.toContain('role="checkbox"')
})

test('allowing changes asks what may change and where; without it nothing is asked', () => {
  const without = renderToStaticMarkup(
    <PluginGrantFields
      value={emptyPluginGrants()}
      requested={['api_write']}
      onChange={() => {}}
    />
  )
  expect(without).not.toContain('What it may change')

  const allowed = renderToStaticMarkup(
    <PluginGrantFields
      value={{ ...emptyPluginGrants(), permissions: ['api_write'] }}
      requested={['api_write']}
      onChange={() => {}}
    />
  )
  expect(allowed).toContain('What it may change')
  expect(allowed).toContain('every change this plugin attempts is refused')
  expect(allowed).toContain('Every service')
})

test('known requirements show only requested access with explicit required and optional labels', () => {
  const markup = renderToStaticMarkup(
    <PluginGrantFields
      value={emptyPluginGrants()}
      onChange={() => {}}
      requirements={[
        {
          permission: 'projects_read',
          required: true,
          reason: 'Lists projects for the core workflow.',
        },
        {
          permission: 'events_read',
          required: false,
          reason: 'Automatic scans; manual scans work without it.',
        },
      ]}
    />
  )
  expect(markup.match(/aria-checked="false"/g)).toHaveLength(2)
  expect(markup).toContain('Required')
  expect(markup).toContain('Optional')
  expect(markup).toContain('Automatic scans; manual scans work without it.')
  expect(markup).not.toContain('Use AI')
})

test('explicitly empty requirements mean no host permissions, not unknown requirements', () => {
  const markup = renderToStaticMarkup(
    <PluginGrantFields
      value={emptyPluginGrants()}
      onChange={() => {}}
      requirements={[]}
    />
  )
  expect(markup).toContain('No host API permissions requested')
  expect(markup).not.toContain('role="checkbox"')
  expect(markup).not.toContain('not published')
})

const scans: PluginApiPermissionRequest = {
  permission: 'vulnerability_scans:read',
  reason: 'Lists the open findings of each service',
  kind: 'per_project',
}

const asked = (
  apiRequests: PluginApiPermissionRequest[],
  value: Partial<PluginGrantsValues> = {}
) =>
  renderToStaticMarkup(
    <PluginGrantFields
      value={{ ...emptyPluginGrants(), ...value }}
      requested={value.permissions ?? []}
      limitable={['projects_read']}
      apiRequests={apiRequests}
      services={[{ id: 7, name: 'storefront' }]}
      onServicesSearch={() => {}}
      onChange={() => {}}
    />
  )

test('data a plugin asks to read is off, with its reason, until it is allowed', () => {
  const markup = asked([scans])
  expect(markup).toContain('Data it asks to read')
  expect(markup).toContain('0 of 1 allowed')
  expect(markup).toContain('Read vulnerability scans')
  expect(markup).toContain('vulnerability_scans:read')
  expect(markup).toContain('Lists the open findings of each service')
  expect(markup).toMatch(/aria-checked="true"[^>]*>Off</)
  expect(markup).toContain('All services')
  expect(markup).toContain('Chosen services')
  expect(markup).not.toContain('No host API permissions requested')
})

test('each permission says where it reaches, and different ones may differ', () => {
  const emails = { ...scans, permission: 'emails:read', reason: '' }
  const markup = asked([scans, emails], {
    api_permissions: [
      { permission: 'vulnerability_scans:read', project_ids: [7, 9] },
      { permission: 'emails:read', project_ids: null },
    ],
  })
  expect(markup).toContain('2 of 2 allowed')
  expect(markup).toContain('2 services chosen.')
  expect(markup).toMatch(/aria-checked="true"[^>]*>Chosen services</)
  expect(markup).toMatch(/aria-checked="true"[^>]*>All services</)
  // The list of services is opened where it is needed.
  expect(markup).not.toContain('storefront')
})

test('what covers the whole installation cannot be limited, and what cannot be given says why', () => {
  const markup = asked([
    { ...scans, permission: 'domains:read', kind: 'whole_installation' },
  ])
  expect(markup).toContain('cannot be limited to some services')
  expect(markup).toContain('Allowed')
  expect(markup).not.toContain('Chosen services')

  for (const [permission, kind, unavailable_reason] of [
    ['api_keys:read', 'never', 'Never available to plugins: API keys'],
    ['weather:read', 'unknown', 'This version of Temps has no such permission'],
  ] as const) {
    const refused = asked([{ ...scans, permission, kind, unavailable_reason }])
    expect(refused).toContain('Not available')
    expect(refused).toContain(unavailable_reason)
    expect(refused).not.toContain('role="radiogroup"')
  }
})

test('many requests can be searched, and few are not', () => {
  const many = Array.from({ length: 12 }, (_, index) => ({
    ...scans,
    permission: `area_${index}:read`,
  }))
  expect(asked(many)).toContain('aria-label="Search permissions"')
  expect(asked(many)).toContain('Read area 11')
  expect(asked(many.slice(0, 3))).not.toContain('Search permissions')
})

test('a host permission that reads service data can be limited, once it is allowed', () => {
  expect(asked([], { permissions: ['projects_read'] })).toMatch(
    /aria-checked="true"[^>]*>All services</
  )
  const limited = asked([], {
    permissions: ['projects_read'],
    permission_projects: [{ permission: 'projects_read', project_ids: [7] }],
  })
  expect(limited).toContain('1 service chosen.')
  expect(limited).not.toMatch(/>Off</)
  expect(asked([], { permissions: ['ai_generate'] })).not.toContain(
    'role="radiogroup"'
  )
})
