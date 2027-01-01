// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { buildAdminGate, deepMerge, mergeSettings, settingsAssignments, touchedSections } from './advanced.js'
import { registerSettingsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

const current = {
  external_url: 'https://temps.example',
  shield: { enabled: false, mode: 'monitor' },
  self_update: null,
  trusted_proxy_cidrs: [],
}

describe('settings apply helpers', () => {
  test('assignments parse JSON and text, and a bare field takes the stdin value', () => {
    expect(settingsAssignments(['shield.enabled=true', 'external_url=https://x.example'], undefined)).toEqual([
      { path: ['shield', 'enabled'], value: true },
      { path: ['external_url'], value: 'https://x.example' },
    ])
    expect(settingsAssignments(['geo.maxmind_license_key'], 'secret')).toEqual([
      { path: ['geo', 'maxmind_license_key'], value: 'secret' },
    ])
    expect(() => settingsAssignments(['geo.key'], undefined)).toThrow(/--value-stdin/)
    expect(() => settingsAssignments(['a=1'], 'x')).toThrow(/needs a field without/)
    expect(() => settingsAssignments(['a', 'b'], 'x')).toThrow(/Only one field/)
  })

  test('touchedSections refuses a setting AppSettings does not have', () => {
    expect(touchedSections(settingsAssignments(['shield.enabled=true'], undefined), { external_url: 'x' })).toEqual([
      'external_url',
      'shield',
    ])
    expect(() => touchedSections(settingsAssignments(['shelter.enabled=true'], undefined))).toThrow(/Unknown setting "shelter"/)
  })

  test('mergeSettings keeps every other setting, refuses unknown nested fields, and fills an unset section', () => {
    const merged = mergeSettings(current, undefined, settingsAssignments(['shield.mode=block'], undefined))
    expect(merged).toEqual({ ...current, shield: { enabled: false, mode: 'block' } })
    expect(() => mergeSettings(current, undefined, settingsAssignments(['shield.mood=block'], undefined))).toThrow(/Unknown field "mood"/)
    expect(mergeSettings(current, undefined, settingsAssignments(['self_update.enabled=true'], undefined)).self_update).toEqual({
      enabled: true,
    })
    expect(mergeSettings(current, { external_url: 'https://y.example' }, []).external_url).toBe('https://y.example')
  })

  test('a settings file merges into sections field by field; scalars, lists and null replace', () => {
    const withGeo = { ...current, geo: { refresh_interval_hours: 24, stale_lookup_days: 30 } }
    expect(mergeSettings(withGeo, { geo: { refresh_interval_hours: 8 } }, []).geo).toEqual({ refresh_interval_hours: 8, stale_lookup_days: 30 })
    expect(deepMerge({ a: { b: 1, c: [1] }, d: 1 }, { a: { c: [2] }, d: null })).toEqual({ a: { b: 1, c: [2] }, d: null })
    expect(deepMerge({ a: { b: 1 } }, { a: 'flat' })).toEqual({ a: 'flat' })
  })

  test('the write-only MaxMind key can be set in an existing geo section; other unknown fields still fail', () => {
    const withGeo = { ...current, geo: { refresh_interval_hours: 24 } }
    expect(mergeSettings(withGeo, undefined, settingsAssignments(['geo.maxmind_license_key'], 'secret')).geo).toEqual({
      refresh_interval_hours: 24,
      maxmind_license_key: 'secret',
    })
    expect(() => mergeSettings(withGeo, undefined, settingsAssignments(['geo.maxmind_licence_key=x'], undefined))).toThrow(/Unknown field/)
  })

  test('a field under an unset or absent section is checked against the schema', () => {
    // self_update is null in `current`; geo is absent.
    expect(() => mergeSettings(current, undefined, settingsAssignments(['self_update.enabld=true'], undefined))).toThrow(
      /Unknown field "enabld" in self_update. Known fields: channel, enabled/,
    )
    expect(() => mergeSettings(current, undefined, settingsAssignments(['geo.refresh_hours=8'], undefined))).toThrow(
      /Unknown field "refresh_hours" in geo/,
    )
    // The write-only key is accepted there too.
    expect(mergeSettings(current, undefined, settingsAssignments(['geo.maxmind_license_key'], 'k')).geo).toEqual({ maxmind_license_key: 'k' })
  })

  test('a settings file is checked field by field, including a section it sets from null', () => {
    expect(() => mergeSettings(current, { self_update: { enabld: true } }, [])).toThrow(
      /The settings file's self_update section has unknown field\(s\) enabld/,
    )
    expect(mergeSettings(current, { self_update: { enabled: true } }, []).self_update).toEqual({ enabled: true })
    // A section the file sets to null, then an assignment under it, still checks the name.
    expect(() => mergeSettings(current, { shield: null }, settingsAssignments(['shield.mood=x'], undefined))).toThrow(
      /Unknown field "mood" in shield/,
    )
  })

  test('the committed section field list matches openapi.json', async () => {
    const { renderSectionFields, settingsSectionFields, SPEC_FILE, OUTPUT_FILE } = await import('../../../scripts/generate-settings-fields.js')
    const expected = renderSectionFields(settingsSectionFields(await Bun.file(SPEC_FILE).json()))
    expect(await Bun.file(OUTPUT_FILE).text()).toBe(expected)
  })

  test('what the server records about itself cannot be assigned', () => {
    for (const field of ['supplied_external_url', 'supplied_preview_domain', 'telemetry_consent_bootstrapped']) {
      for (const document of [current, { ...current, cloud: { [field]: null } }]) {
        expect(() => mergeSettings(document, undefined, settingsAssignments([`cloud.${field}=x`], undefined))).toThrow(
          `"cloud.${field}" is recorded by Temps itself and cannot be set`,
        )
      }
    }
    // Nor inside a whole section, unless it is the value already there.
    const stored = { ...current, cloud: { supplied_preview_domain: 'k3x9mw.apps.example.com' } }
    const whole = (domain: string) => settingsAssignments([`cloud={"supplied_preview_domain":"${domain}"}`], undefined)
    expect(() => mergeSettings(stored, undefined, whole('x'))).toThrow(
      '"cloud.supplied_preview_domain" is recorded by Temps itself and cannot be set',
    )
    expect(mergeSettings(stored, undefined, whole('k3x9mw.apps.example.com'))).toEqual(stored)
    // A saved settings file carries it, and stays usable.
    const file = { cloud: { supplied_external_url: 'https://plane.console.example.com' } }
    expect(mergeSettings(current, file, []).cloud).toMatchObject(file.cloud)
  })

  test('a settings file does not put back what Temps Cloud has replaced since', () => {
    const domain = 'k3x9mw.apps.example.com'
    const old = 'b7t2qd.apps.example.com'
    const own = 'apps.example.net'
    const cloud = { supplied_external_url: 'https://plane.example.com', supplied_preview_domain: domain }
    const letsencrypt = { email: 'certificates@example.com', environment: 'production' }
    const stored = { ...current, external_url: 'https://plane.example.com', preview_domain: domain, letsencrypt, cloud }
    const unread = { supplied_external_url: null, supplied_preview_domain: null }
    const noContact = { email: null, environment: 'production' }

    for (const file of [
      { preview_domain: 'localho.st', letsencrypt: noContact },
      { preview_domain: 'localho.st', external_url: null, letsencrypt: noContact, cloud: unread },
      { preview_domain: old, cloud: { supplied_preview_domain: old } },
      { external_url: '', cloud: {} },
      { preview_domain: '*.LocalHo.st.' },
      { letsencrypt: noContact, cloud: unread },
    ]) {
      expect(mergeSettings(stored, file, [])).toEqual(stored)
      // Typed now, it is a choice, and the only change.
      for (const typed of ['localho.st', own]) {
        const assignments = settingsAssignments([`preview_domain=${typed}`], undefined)
        expect(mergeSettings(stored, file, assignments)).toEqual({ ...stored, preview_domain: typed })
      }
      expect(mergeSettings(stored, file, settingsAssignments(['external_url=null'], undefined))).toEqual({ ...stored, external_url: null })
    }
    // The operator's own values in such a file stand.
    const ownFile = { preview_domain: own, letsencrypt: { email: 'ops@example.org' }, cloud: unread }
    expect(mergeSettings(stored, ownFile, [])).toEqual({
      ...stored,
      preview_domain: own,
      letsencrypt: { ...letsencrypt, email: 'ops@example.org' },
    })
    // Saved since, or about something else: merged as it is.
    const cleared = { preview_domain: 'localho.st', letsencrypt: noContact, cloud }
    expect(mergeSettings(stored, cleared, [])).toEqual({ ...stored, ...cleared })
    expect(mergeSettings(stored, { letsencrypt: { email: null } }, [])).toEqual({ ...stored, letsencrypt: noContact })
    // Nothing is special on an instance Cloud supplies nothing to.
    const selfHosted = { ...current, preview_domain: own }
    expect(mergeSettings(selfHosted, { preview_domain: 'localho.st' }, [])).toEqual({ ...current, preview_domain: 'localho.st' })
  })

  test('a whole setting the server records cannot be set, from a file or by assignment', () => {
    for (const field of ['serve_profile', 'console_version']) {
      const refusal = `"${field}" is recorded by Temps itself and cannot be set`
      // Beside a setting that can be saved, too: nothing in the file is.
      expect(() => mergeSettings(current, { [field]: 'full', preview_domain: 'x.example.com' }, [])).toThrow(refusal)
      expect(() => mergeSettings(current, undefined, settingsAssignments([`${field}=full`], undefined))).toThrow(refusal)
    }
  })

  test('the private server setting is refused with its own command, not silently kept', () => {
    for (const field of ['enabled=true', 'public_address=203.0.113.7']) {
      expect(() => mergeSettings(current, undefined, settingsAssignments([`private_server.${field}`], undefined))).toThrow(
        /is not changed by a settings save. Use: temps settings outbound/,
      )
    }
    expect(() => mergeSettings(current, { private_server: { enabled: true } }, [])).toThrow(/Use: temps settings outbound --private/)
    const stored = { ...current, private_server: { enabled: true, public_address: null } }
    expect(mergeSettings(stored, { private_server: { enabled: true, public_address: null } }, [])).toEqual(stored)
  })

  test('the Shield settings are refused with their own command, also one inside automatic bans', () => {
    const autoBan = { enabled: false, probe_threshold: 5 }
    const withShield = { ...current, shield: { share_observations: false, auto_ban: autoBan } }
    for (const assignment of [
      'shield.auto_ban.enabled=true',
      'shield.auto_ban.probe_threshold=3',
      'shield.auto_ban={"enabled":true}',
    ]) {
      expect(() => mergeSettings(withShield, undefined, settingsAssignments([assignment], undefined))).toThrow(
        /is not changed by a settings save\. Use: temps shield update-settings --auto-ban/,
      )
    }
    expect(() =>
      mergeSettings(withShield, undefined, settingsAssignments(['shield.share_observations=true'], undefined)),
    ).toThrow(
      '"shield.share_observations" is not changed by a settings save. Use: temps shield update-settings --share-observations | --no-share-observations',
    )
    // A settings file or a whole section that turns the bans on is refused the same way.
    expect(() => mergeSettings(withShield, { shield: { auto_ban: { ...autoBan, enabled: true } } }, [])).toThrow(
      /The settings file changes "shield.auto_ban", which a settings save does not change\. Use: temps shield update-settings/,
    )
    expect(() =>
      mergeSettings(withShield, undefined, settingsAssignments(['shield={"auto_ban":{"enabled":true}}'], undefined)),
    ).toThrow(/"shield" changes "shield.auto_ban", which a settings save does not change/)
    // A file saved from `temps settings get` carries the stored values and stays usable.
    expect(mergeSettings(withShield, { shield: { share_observations: false, auto_ban: autoBan } }, [])).toEqual(withShield)
    // So does one that gives them in another order, or only some of them.
    for (const unchanged of [{ probe_threshold: 5, enabled: false }, { enabled: false }, {}]) {
      expect(mergeSettings(withShield, { shield: { auto_ban: unchanged } }, [])).toEqual(withShield)
    }
    // A field automatic bans do not have is a change.
    expect(() => mergeSettings(withShield, { shield: { auto_ban: { enabled: false, unknown: 1 } } }, [])).toThrow(
      /changes "shield.auto_ban"/,
    )
    // The command is named without a value: it is the same one for turning the bans off.
    expect(() =>
      mergeSettings(withShield, undefined, settingsAssignments(['shield.auto_ban.enabled=false'], undefined)),
    ).toThrow(`"shield.auto_ban.enabled" is not changed by a settings save. Use: temps shield update-settings --auto-ban '<json>'`)
  })

  test('a field with its own command is refused with that command', () => {
    const withGateway = { ...current, preview_gateway: { enabled: true, image: 'gateway:1' } }
    for (const value of ['false', 'true']) {
      expect(() =>
        mergeSettings(withGateway, undefined, settingsAssignments([`preview_gateway.enabled=${value}`], undefined)),
      ).toThrow(
        '"preview_gateway.enabled" is not changed by a settings save. Use: temps preview-gateway configure --enable | --disable',
      )
    }
    // A settings file that changes it is refused the same way.
    expect(() => mergeSettings(withGateway, { preview_gateway: { enabled: false } }, [])).toThrow(
      'The settings file changes "preview_gateway.enabled", which a settings save does not change. Use: temps preview-gateway configure --enable | --disable',
    )
    // So is a whole section assigned at once.
    expect(() =>
      mergeSettings(withGateway, undefined, settingsAssignments(['preview_gateway={"enabled":false}'], undefined)),
    ).toThrow(
      '"preview_gateway" changes "preview_gateway.enabled", which a settings save does not change. Use: temps preview-gateway configure --enable | --disable',
    )
    // A section that omits it or keeps its value is not a change.
    for (const value of ['{"image":"gateway:2"}', '{"enabled":true,"image":"gateway:2"}']) {
      expect(
        mergeSettings(withGateway, undefined, settingsAssignments([`preview_gateway=${value}`], undefined)).preview_gateway,
      ).toMatchObject({ image: 'gateway:2' })
    }
    // One saved from `settings get` carries the current value and stays usable.
    expect(mergeSettings(withGateway, { preview_gateway: { enabled: true } }, []).preview_gateway).toMatchObject({
      enabled: true,
      image: 'gateway:1',
    })
  })

  test('a known section the GET response leaves out is created from the assignment', () => {
    expect(mergeSettings(current, undefined, settingsAssignments(['geo.refresh_interval_hours=8'], undefined)).geo).toEqual({
      refresh_interval_hours: 8,
    })
  })
})

describe('buildAdminGate', () => {
  const gate = { allowed_hosts: ['temps.example'], allowed_ips: ['10.0.0.0/8'], trust_forwarded_for: false }

  test('no change flag means show, not save', () => {
    expect(buildAdminGate(gate, {})).toBeNull()
  })

  test('a list flag replaces that list and keeps the others', () => {
    expect(buildAdminGate(gate, { allowedIp: ['192.0.2.1'] })).toEqual({ ...gate, allowed_ips: ['192.0.2.1'] })
    expect(buildAdminGate(gate, { clearHosts: true, trustForwardedFor: true })).toEqual({
      allowed_hosts: [],
      allowed_ips: ['10.0.0.0/8'],
      trust_forwarded_for: true,
    })
    expect(() => buildAdminGate(gate, { allowedIp: ['a'], clearIps: true })).toThrow(/not both/)
  })
})

describe('temps settings (advanced)', () => {
  test('fields lists every setting; fields <path> prints a value', async () => {
    const list = await runWithApi(registerSettingsCommands, ['settings', 'fields', '--json'], {})
    expect(Object.keys(JSON.parse(list.stdout))).toContain('otel_ingest')
    const one = await runWithApi(registerSettingsCommands, ['settings', 'fields', 'shield.mode'], { 'GET /settings': current })
    expect(one.stdout).toContain('monitor')
  })

  test('apply sends the full current settings with the change', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'apply', 'shield.enabled=true'], {
      'GET /settings': current,
      'PUT /settings': { success: true, message: 'ok' },
    })
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([{ request: 'PUT /settings', body: { ...current, shield: { enabled: true, mode: 'monitor' } } }])
  })

  test('apply refuses to start the wait for the second factor rule again', async () => {
    const field = 'second_factor_awaits_administrator'
    const apply = (value: boolean, stored: boolean) =>
      runWithApi(registerSettingsCommands, ['settings', 'apply', `${field}=${value}`, '--yes'], {
        'GET /settings': { ...current, [field]: stored },
        'PUT /settings': { success: true, message: 'ok' },
      })
    const refused = await apply(true, false)
    expect(refused.error?.message).toContain('cannot be turned on')
    expect(refused.requests).toEqual(['GET /settings'])
    for (const run of [await apply(true, true), await apply(false, true)]) {
      expect(run.error).toBeUndefined()
      expect(run.requests).toContain('PUT /settings')
    }
  })

  test('apply asks before a setting that can lock you out, and refuses without a terminal', async () => {
    const run = await runWithApi(
      registerSettingsCommands,
      ['settings', 'apply', 'external_url=https://other.example'],
      { 'GET /settings': current, 'PUT /settings': { success: true, message: 'ok' } },
      { stdin: '' },
    )
    expect(run.error?.message).toMatch(/not an interactive terminal/)
    expect(run.requests).toEqual(['GET /settings'])
  })

  test('a sensitive apply rebuilds the body on a fresh read, keeping a change saved meanwhile', async () => {
    let reads = 0
    const run = await runWithApi(registerSettingsCommands, ['settings', 'apply', 'external_url=https://other.example', '--yes'], {
      'GET /settings': () => (++reads === 1 ? current : { ...current, trusted_proxy_cidrs: ['10.0.0.0/8'] }),
      'PUT /settings': { success: true, message: 'ok' },
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /settings', 'GET /settings', 'PUT /settings'])
    expect(run.bodies[0]?.body).toEqual({ ...current, external_url: 'https://other.example', trusted_proxy_cidrs: ['10.0.0.0/8'] })
  })

  test('apply sends the revision of the read its body was built from (#2081)', async () => {
    let reads = 0
    const run = await runWithApi(registerSettingsCommands, ['settings', 'apply', 'external_url=https://other.example', '--yes'], {
      'GET /settings': () => ({ ...current, revision: ++reads === 1 ? 'r1' : 'r2' }),
      'PUT /settings': { success: true, message: 'ok' },
    })
    expect(run.error).toBeUndefined()
    expect((run.bodies[0]?.body as { expected_revision?: string }).expected_revision).toBe('r2')
  })

  test('apply refused because someone saved meanwhile says to run it again (#2081)', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'apply', 'shield.enabled=true'], {
      'GET /settings': { ...current, revision: 'r1' },
      'PUT /settings': () =>
        Response.json(
          { title: 'Settings Changed Since They Were Read', expected_revision: 'r1', current_revision: 'r2' },
          { status: 409 },
        ),
    })
    expect((run.bodies[0]?.body as { expected_revision?: string }).expected_revision).toBe('r1')
    expect(run.error?.message).toMatch(/changed by someone else.*Run the command again/s)
  })

  test('apply reads a secret value from stdin', async () => {
    const run = await runWithApi(
      registerSettingsCommands,
      ['settings', 'apply', 'shield.mode', '--value-stdin'],
      { 'GET /settings': current, 'PUT /settings': { success: true, message: 'ok' } },
      { stdin: 'block' },
    )
    expect(run.error).toBeUndefined()
    expect((run.bodies[0]?.body as { shield: { mode: string } }).shield.mode).toBe('block')
  })

  test('admin-gate shows, and saves a new list after --yes', async () => {
    const gate = { allowed_hosts: [], allowed_ips: [], trust_forwarded_for: false, editable: true, source: 'db' }
    const routes = { 'GET /admin/gate-settings': gate, 'PATCH /admin/gate-settings': gate }
    const show = await runWithApi(registerSettingsCommands, ['settings', 'admin-gate', '--json'], routes)
    expect(JSON.parse(show.stdout).source).toBe('db')
    const save = await runWithApi(
      registerSettingsCommands,
      ['settings', 'admin-gate', '--allowed-ip', '10.0.0.0/8', '--allowed-ip', '192.0.2.1', '--yes'],
      routes,
    )
    expect(save.bodies[0]?.body).toEqual({ allowed_hosts: [], allowed_ips: ['10.0.0.0/8', '192.0.2.1'], trust_forwarded_for: false })
  })

  test('admin-gate warns while nothing limits the console', async () => {
    const gate = { allowed_hosts: [], allowed_ips: [], trust_forwarded_for: false, editable: true, source: 'default' }
    const show = async (body: object) => {
      const run = await runWithApi(registerSettingsCommands, ['settings', 'admin-gate'], { 'GET /admin/gate-settings': body })
      return `${run.stdout}${run.stderr}`
    }
    expect(await show(gate)).toContain('open to everyone')
    expect(await show({ ...gate, allowed_ips: ['10.0.0.0/8'] })).not.toContain('open to everyone')
  })

  test('admin-gate refuses to edit a gate set by the environment', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'admin-gate', '--clear-ips', '--yes'], {
      'GET /admin/gate-settings': { allowed_hosts: [], allowed_ips: ['10.0.0.1'], trust_forwarded_for: false, editable: false, source: 'env' },
    })
    expect(run.error?.message).toMatch(/Environment variables/)
    expect(run.requests).toEqual(['GET /admin/gate-settings'])
  })

  test('telemetry reads, enables and disables', async () => {
    const status = { enabled: true, can_manage: true, default_enabled: true, admin_preference: null, anonymous_id: null }
    const routes = { 'GET /settings/telemetry': status, 'PATCH /settings/telemetry': { ...status, enabled: false } }
    const read = await runWithApi(registerSettingsCommands, ['settings', 'telemetry', '--json'], routes)
    expect(read.requests).toEqual(['GET /settings/telemetry'])
    const off = await runWithApi(registerSettingsCommands, ['settings', 'telemetry', '--disable'], routes)
    expect(off.bodies[0]?.body).toEqual({ enabled: false })
  })

  test('ci-builder set merges assignments onto the saved settings and takes the token from stdin', async () => {
    const saved = { owner: 'acme', repository: 'builder', limits: { concurrency: 1 } }
    const run = await runWithApi(
      registerSettingsCommands,
      ['settings', 'ci-builder', 'set', 'limits.concurrency=3', '--dispatch-token-stdin'],
      {
        'GET /settings/ci-builder': { configured: true, setup_path: '/settings/ci', settings: saved },
        'PUT /settings/ci-builder': { configured: true, setup_path: '/settings/ci' },
      },
      { stdin: 'tok' },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({ ...saved, limits: { concurrency: 3 }, dispatch_token: 'tok' })
  })

  test('ci-builder set refuses an unknown field', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'ci-builder', 'set', 'ownr=acme'], {})
    expect(run.error?.message).toMatch(/Unknown CI builder field "ownr"/)
  })

  test('ci-builder provision asks first; disk-status, public-ingress, refresh-routes and weekly-digest call their endpoint', async () => {
    const routes = {
      'POST /settings/ci-builder/provision': new Response(null, { status: 204 }),
      'GET /settings/disk-status': { used_percent: 40 },
      'GET /settings/public-ingress': { url: 'https://temps.example' },
      'POST /settings/routes/refresh': { routes: 3 },
      'POST /weekly-digest/trigger': { success: true },
    }
    const refused = await runWithApi(registerSettingsCommands, ['settings', 'ci-builder', 'provision'], routes, { stdin: '' })
    expect(refused.requests).toEqual([])
    const provision = await runWithApi(registerSettingsCommands, ['settings', 'ci-builder', 'provision', '--yes'], routes)
    expect(provision.requests).toEqual(['POST /settings/ci-builder/provision'])
    for (const [argv, request] of [
      ['disk-status', 'GET /settings/disk-status'],
      ['public-ingress', 'GET /settings/public-ingress'],
      ['refresh-routes', 'POST /settings/routes/refresh'],
      ['weekly-digest', 'POST /weekly-digest/trigger'],
    ] as const) {
      const run = await runWithApi(registerSettingsCommands, ['settings', argv, '--json'], routes)
      expect(run.error).toBeUndefined()
      expect(run.requests).toEqual([request])
    }
  })

  test('weekly-digest says who received it, and fails when nobody did', async () => {
    const answer = (success: boolean, message: string) => ({ 'POST /weekly-digest/trigger': { success, message } })
    const sent = await runWithApi(registerSettingsCommands, ['settings', 'weekly-digest'], answer(true, 'Weekly digest generated and sent to 2 destinations'))
    expect(sent.error).toBeUndefined()
    expect(sent.stdout).toContain('sent to 2 destinations')

    const undelivered = answer(false, 'no destination received it')
    for (const flags of [[], ['--json']]) {
      const run = await runWithApi(registerSettingsCommands, ['settings', 'weekly-digest', ...flags], undelivered)
      expect(run.error?.message).toBe('The weekly digest was not sent: no destination received it')
      expect(run.stdout).not.toContain('Weekly digest triggered')
    }
    const asJson = await runWithApi(registerSettingsCommands, ['settings', 'weekly-digest', '--json'], undelivered)
    expect(asJson.stdout).toContain('"success": false')
  })
})
