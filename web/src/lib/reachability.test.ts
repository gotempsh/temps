// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type {
  AddressReachability,
  EnvironmentReachability,
  JournalEntry,
  RunView,
  SetupField,
} from '@/api/client'
import {
  bestAddress,
  addressAccessLabel,
  applyValues,
  idList,
  isInternalAddress,
  textList,
  toggleId,
  canResumeRun,
  canUndoRun,
  undoResultsByOutcome,
  undoneMessage,
  conflictChoices,
  conflictSubject,
  conflictsToDecide,
  resumeNeedsTailscaleCredential,
  resumeNeedsToken,
  stalePlan,
  certificateChoices,
  defaultOption,
  missingAnswers,
  planIsCurrent,
  reachabilityHeadline,
  stepsWithAnswers,
  audienceLabel,
  privateDnsWarning,
  parsePrincipals,
  wayInLabel,
  planGate,
  accessPolicyMissing,
  dnsProviderSetupPath,
  dnsProviderTypeLabel,
  visitUrl,
} from './reachability'

const address = (
  overrides: Partial<AddressReachability>
): AddressReachability => ({
  address: 'app.example.com',
  audience: 'public',
  source: 'custom_domain',
  state: 'not_reachable',
  reason: 'No DNS record for app.example.com exists yet.',
  ...overrides,
})

const environment = (
  overrides: Partial<EnvironmentReachability>
): EnvironmentReachability => ({
  project_id: 1,
  environment_id: 2,
  environment_name: 'production',
  deployed: true,
  running_on: ['worker-1'],
  state: 'not_reachable',
  summary: 'It runs on worker-1, which has no way in.',
  addresses: [],
  plan: null,
  ...overrides,
})

describe('reachability headline', () => {
  test('names the reachable address, a custom domain before the generated one', () => {
    const headline = reachabilityHeadline(
      environment({
        state: 'reachable',
        addresses: [
          address({
            address: 'production.example.org',
            source: 'generated',
            state: 'reachable',
          }),
          address({ address: 'shop.example.com', state: 'reachable' }),
        ],
      })
    )
    expect(headline).toEqual({
      kind: 'public',
      address: 'shop.example.com',
      url: 'https://shop.example.com',
    })
  })

  test('says why not, and offers the fix only when the plan has an option', () => {
    const withPlan = reachabilityHeadline(
      environment({
        plan: {
          audience: 'public',
          options: [
            {
              kind: 'new_tunnel_with_token',
              title: 'Through a new Cloudflare Tunnel',
              description: '',
              actions: 3,
              recommended: true,
              way_in: 'tunnel:new',
              steps: [],
              fields: [],
              warnings: [],
              required_permissions: [],
            },
          ],
        },
      })
    )
    expect(withPlan).toEqual({
      kind: 'not_reachable',
      reason: 'It runs on worker-1, which has no way in.',
      canFix: true,
    })
    const blocked = reachabilityHeadline(environment({ plan: null }))
    expect(blocked.kind === 'not_reachable' && blocked.canFix).toBe(false)
  })

  test('an address Temps cannot judge is unknown, not broken', () => {
    expect(
      reachabilityHeadline(
        environment({ state: 'unknown', summary: 'DNS points elsewhere.' })
      )
    ).toEqual({ kind: 'unknown', reason: 'DNS points elsewhere.' })
  })
})

test('an unknown address with no way in on record is not said to have none', () => {
  const address = {
    audience: 'public',
    network: null,
    way_in: null,
  } as const
  expect(addressAccessLabel({ ...address, state: 'unknown' })).toBe('Anyone')
  expect(addressAccessLabel({ ...address, state: 'not_reachable' })).toBe(
    'Anyone · No way in yet'
  )
  expect(
    addressAccessLabel({
      ...address,
      state: 'reachable',
      way_in: 'cdn:cloudflare',
    })
  ).toBe('Anyone · Through Cloudflare')
})

describe('an address whose DNS answers only private addresses', () => {
  const internal = address({
    address: 'app.internal.example.com',
    state: 'unknown',
    way_in: null,
    network: null,
    private_dns: { ranges: ['10.0.0.0/8'] },
    reason:
      "app.internal.example.com is internal: it resolves only to 10.0.0.5, in the private network 10.0.0.0/8, so only clients that can route there, on that network or over a VPN, can open it. Temps can't check it from here.",
    action: { kind: 'make_reachable', label: 'Make it public' },
  })

  test('is internal, and says the network that reaches it, not "Anyone"', () => {
    expect(isInternalAddress(internal)).toBe(true)
    expect(audienceLabel(internal)).toBe('Private: 10.0.0.0/8 only')
    expect(addressAccessLabel(internal)).toBe('Private: 10.0.0.0/8 only')
    expect(
      audienceLabel({
        ...internal,
        private_dns: { ranges: ['192.168.0.0/16', 'fc00::/7'] },
      })
    ).toBe('Private: 192.168.0.0/16, fc00::/7 only')
  })

  test('only when the backend says so: unknown stays unknown otherwise', () => {
    const elsewhere = address({ state: 'unknown', way_in: null })
    expect(isInternalAddress(elsewhere)).toBe(false)
    expect(addressAccessLabel(elsewhere)).toBe('Anyone')
    expect(isInternalAddress({ ...internal, private_dns: null })).toBe(false)
    expect(
      isInternalAddress({ ...internal, private_dns: { ranges: [] } })
    ).toBe(false)
    // A verdict Temps did reach is that verdict, whatever DNS answered.
    expect(isInternalAddress({ ...internal, state: 'not_reachable' })).toBe(
      false
    )
  })
})

test('ways in read as words', () => {
  expect(wayInLabel('tunnel:homelab')).toBe('Tunnel homelab')
  expect(wayInLabel('direct:edge-1')).toBe('Straight to edge-1')
  expect(wayInLabel('direct:control-plane')).toBe('This server')
  expect(wayInLabel(null)).toBe('No way in yet')
  expect(wayInLabel('cdn:cloudflare')).toBe('Through Cloudflare')
  expect(wayInLabel('cdn:bunny')).toBe('Through bunny.net')
  expect(wayInLabel('forwarded')).toBe('Through a proxy')
})

describe('runs', () => {
  const run = (overrides: Partial<RunView>): RunView => ({
    id: 1,
    audience: 'public',
    option: 'existing_tunnel',
    state: 'succeeded',
    steps: [],
    created: [{ type: 'custom_domain', id: 4, domain: 'app.example.com' }],
    journal: [],
    undo: [],
    created_at: '',
    updated_at: '',
    ...overrides,
  })

  test('undo results split into removed, kept on purpose, and failed', () => {
    const certificate = {
      type: 'certificate' as const,
      domain: 'app.example.com',
    }
    const domain = {
      type: 'custom_domain' as const,
      id: 4,
      domain: 'app.example.com',
    }
    const record = {
      type: 'dns_record' as const,
      hostname: 'app.example.com',
      label: 'app',
      record_type: 'A',
      content: '203.0.113.5',
    }
    // Undo removed some, kept one on purpose, and failed on one: the run
    // keeps its state until a retry settles the rest.
    const partly = run({
      state: 'failed',
      created: [],
      undo: [
        { resource: domain, label: 'Detached app.example.com', ok: true },
        {
          resource: certificate,
          label: 'Kept the certificate record for app.example.com',
          ok: true,
          kept: 'recorded before ids were kept',
        },
        {
          resource: record,
          label: 'Removed the record',
          ok: false,
          error: 'the provider is down',
        },
      ],
    })
    const { removed, kept, failed } = undoResultsByOutcome(partly)
    expect(removed.map((u) => u.label)).toEqual(['Detached app.example.com'])
    expect(kept.map((u) => u.kept)).toEqual(['recorded before ids were kept'])
    expect(failed.map((u) => u.error)).toEqual(['the provider is down'])
    // A run undone with a record kept on purpose offers no second undo.
    const undone = run({
      state: 'undone',
      created: [],
      undo: partly.undo.filter((u) => u.ok),
    })
    expect(undoResultsByOutcome(undone).kept).toHaveLength(1)
    expect(canUndoRun(undone)).toBe(false)
  })

  test('an undone run shows no failure an earlier attempt reported', () => {
    const record = {
      type: 'dns_record' as const,
      hostname: 'app.example.com',
      label: 'app',
      record_type: 'A',
      content: '203.0.113.5',
    }
    const failedFirst = {
      resource: record,
      label: 'Removed the record',
      ok: false,
      error: 'the provider timed out',
    }
    const stillFailing = run({
      state: 'failed',
      created: [],
      undo: [failedFirst],
    })
    expect(undoResultsByOutcome(stillFailing).failed).toHaveLength(1)
    const undone = run({ state: 'undone', created: [], undo: [failedFirst] })
    expect(undoResultsByOutcome(undone).failed).toEqual([])
  })

  test('the undone toast says when something was kept on purpose', () => {
    const domain = {
      type: 'custom_domain' as const,
      id: 4,
      domain: 'app.example.com',
    }
    const removed = {
      resource: domain,
      label: 'Detached app.example.com',
      ok: true,
    }
    expect(
      undoneMessage(run({ state: 'undone', created: [], undo: [removed] }))
    ).toBe('Undone: everything it created is removed')
    const kept = run({
      state: 'undone',
      created: [],
      undo: [
        removed,
        {
          resource: {
            type: 'custom_domain' as const,
            id: 5,
            domain: 'api.example.com',
          },
          label: 'Kept api.example.com',
          ok: true,
          kept: 'another setup still serves it',
        },
      ],
    })
    expect(undoneMessage(kept)).toBe(
      'Undone. Some items were kept on purpose: see below'
    )
  })

  test('a removal that failed and then succeeded shows only as removed', () => {
    const domain = {
      type: 'custom_domain' as const,
      id: 4,
      domain: 'app.example.com',
    }
    const retried = run({
      state: 'undone',
      created: [],
      undo: [
        {
          resource: domain,
          label: 'Removed custom domain app.example.com',
          ok: false,
          error: 'the database is down',
        },
        {
          resource: domain,
          label: 'Removed custom domain app.example.com',
          ok: true,
        },
      ],
    })
    const { removed, kept, failed } = undoResultsByOutcome(retried)
    expect(removed.map((u) => u.label)).toEqual([
      'Removed custom domain app.example.com',
    ])
    expect(kept).toEqual([])
    expect(failed).toEqual([])
  })

  test('undo is offered while something it created is left', () => {
    expect(canUndoRun(run({}))).toBe(true)
    expect(canUndoRun(run({ state: 'running' }))).toBe(false)
    expect(canUndoRun(run({ state: 'undone' }))).toBe(false)
    expect(canUndoRun(run({ created: [] }))).toBe(false)
    // Recovering after a restart: wait until Temps has checked.
    expect(canUndoRun(run({ state: 'recovering' }))).toBe(false)
    expect(
      canUndoRun(
        run({
          state: 'interrupted',
          journal: [
            {
              key: 'run-1/connector/t',
              intent: { type: 'connector', name: 't' },
              state: 'pending',
              at: '',
            },
          ],
        })
      )
    ).toBe(false)
    // What undo removed leaves the journal's done entries.
    expect(
      canUndoRun(
        run({
          state: 'failed',
          created: [],
          undo: [
            {
              resource: {
                type: 'custom_domain',
                id: 4,
                domain: 'app.example.com',
              },
              label: 'Domain app.example.com',
              ok: true,
            },
          ],
        })
      )
    ).toBe(false)
  })
})

test('waiting and interrupted runs resume, asking for the token only when needed', () => {
  const base: RunView = {
    id: 2,
    audience: 'public',
    option: 'new_tunnel_with_token',
    state: 'interrupted',
    steps: [
      { kind: 'check_token', label: 'Check', status: 'done' },
      { kind: 'save_dns_provider', label: 'Save', status: 'pending' },
    ],
    created: [],
    journal: [],
    undo: [],
    created_at: '',
    updated_at: '',
  }
  expect(canResumeRun(base)).toBe(true)
  expect(resumeNeedsToken(base)).toBe(true)
  expect(canResumeRun({ ...base, state: 'failed' })).toBe(false)
  expect(canResumeRun({ ...base, state: 'recovering' })).toBe(false)
  expect(
    resumeNeedsToken({
      ...base,
      steps: [{ kind: 'save_dns_provider', label: 'Save', status: 'done' }],
    })
  ).toBe(false)
})

test('a refused apply hands back the new plan', () => {
  const plan = { audience: 'public', options: [], plan_id: 'p2' }
  expect(stalePlan({ status: 409, detail: 'changed', plan })).toEqual(
    plan as never
  )
  expect(stalePlan({ status: 409, detail: 'busy' })).toBeNull()
  expect(stalePlan({ plan: { options: 'no' } })).toBeNull()
  expect(stalePlan(new Error('network'))).toBeNull()
})

describe('apply answers', () => {
  const fields: SetupField[] = [
    {
      key: 'address',
      label: 'Address',
      kind: { type: 'text' },
      required: true,
    },
    {
      key: 'dns_provider_id',
      label: 'Cloudflare account',
      kind: { type: 'dns_provider', provider_type: 'cloudflare' },
      required: true,
    },
    {
      key: 'cloudflare_api_token',
      label: 'API token',
      kind: { type: 'secret' },
      required: false,
    },
  ]

  test('carry provider ids as numbers and leave blanks out', () => {
    expect(
      applyValues(
        fields,
        {
          address: ' app.example.com ',
          dns_provider_id: '7',
          cloudflare_api_token: '',
        },
        null
      )
    ).toEqual({ address: 'app.example.com', dns_provider_id: 7 })
  })

  test('send who may sign in as lists of ids, and no list when empty', () => {
    const gateFields: SetupField[] = [
      {
        key: 'gate_teams',
        label: 'Only these teams',
        kind: { type: 'teams' },
        required: false,
      },
      {
        key: 'gate_users',
        label: 'Only these people',
        kind: { type: 'users' },
        required: false,
      },
    ]
    expect(
      applyValues(
        gateFields,
        { gate_teams: '3, 1,3', gate_users: '' },
        'team.example.com'
      )
    ).toEqual({ address: 'team.example.com', gate_teams: [3, 1] })
    expect(
      applyValues(gateFields, { gate_teams: 'x,,' }, 'team.example.com')
    ).toEqual({ address: 'team.example.com' })
  })

  test('id and text lists ignore junk and duplicates', () => {
    expect(idList('1,2,2, 0,-4,abc')).toEqual([1, 2])
    expect(idList(undefined)).toEqual([])
    expect(toggleId('1,2', 2)).toBe('1')
    expect(toggleId('1', 5)).toBe('1,5')
    expect(textList('a@example.com\n example.org,a@example.com')).toEqual([
      'a@example.com',
      'example.org',
    ])
  })

  test('send the planned address when the option does not ask for one', () => {
    expect(applyValues([], {}, 'app.example.com')).toEqual({
      address: 'app.example.com',
    })
  })

  test('name what is still missing', () => {
    expect(missingAnswers(fields, { address: 'x.example.com' })).toEqual([
      'Cloudflare account',
    ])
  })

  test('the recommended option is preselected', () => {
    const option = (recommended: boolean, title: string) => ({
      kind: 'existing_tunnel' as const,
      title,
      description: '',
      actions: 1,
      recommended,
      way_in: '',
      steps: [],
      fields: [],
      warnings: [],
      required_permissions: [],
    })
    expect(defaultOption([option(false, 'a'), option(true, 'b')])?.title).toBe(
      'b'
    )
    expect(defaultOption([option(false, 'a')])?.title).toBe('a')
    expect(defaultOption([])).toBeUndefined()
  })
})

describe('certificate choices', () => {
  test('HTTP-01 is recommended only when a direct ingress takes port 80', () => {
    expect(
      certificateChoices({
        coveringTunnels: 0,
        wildcard: false,
        http01Available: true,
      })
    ).toEqual({ showHttp01: true, recommended: 'http-01', http01Note: null })
    // Port forwarding can bring port 80 to a server Temps sees listening
    // elsewhere: HTTP-01 is still listed, DNS-01 is the recommendation, and
    // the note says why.
    const noPort80 = certificateChoices({
      coveringTunnels: 0,
      wildcard: false,
      http01Available: false,
    })
    expect(noPort80.showHttp01).toBe(true)
    expect(noPort80.recommended).toBe('dns-01')
    expect(noPort80.http01Note).toContain('port 80')
  })

  test('while Temps cannot tell, HTTP-01 is listed but not recommended', () => {
    expect(
      certificateChoices({
        coveringTunnels: 0,
        wildcard: false,
        http01Available: undefined,
      })
    ).toEqual({ showHttp01: true, recommended: null, http01Note: null })
  })

  test('a covering tunnel wins, and wildcards need DNS-01', () => {
    expect(
      certificateChoices({
        coveringTunnels: 1,
        wildcard: false,
        http01Available: true,
      }).recommended
    ).toBe('tunnel')
    expect(
      certificateChoices({
        coveringTunnels: 0,
        wildcard: true,
        http01Available: true,
      })
    ).toEqual({ showHttp01: false, recommended: 'dns-01', http01Note: null })
  })
})

describe('conflicts (ADR 064 D4)', () => {
  const entry = (
    overrides: Partial<JournalEntry> & Pick<JournalEntry, 'intent'>
  ): JournalEntry => ({
    key: 'run-1/dns_record/app.example.com/A',
    state: 'conflict',
    at: '',
    conflict: 'A 192.0.2.44 (not set by Temps)',
    ...overrides,
  })
  const record = entry({
    intent: {
      type: 'dns_record',
      hostname: 'app.example.com',
      label: '',
      record_type: 'A',
    },
  })
  const tunnel = entry({
    key: 'run-1/connector/homelab',
    intent: { type: 'connector', name: 'homelab' },
    conflict: 'other.example.com',
  })
  const accessApp = entry({
    key: 'run-1/access_app/3/app.example.com',
    intent: {
      type: 'access_app',
      provider_id: 3,
      name: 'temps-app.example.com-ab12',
      hostname: 'app.example.com',
    },
    conflict: 'its policies were changed',
  })
  const view = (state: RunView['state'], journal: JournalEntry[]): RunView => ({
    id: 1,
    audience: 'public',
    created: [],
    journal,
    created_at: '',
    updated_at: '',
    option: 'direct_managed_dns',
    state,
    steps: [],
    undo: [],
  })

  test('lists what waits for a decision, and only then', () => {
    expect(conflictsToDecide(view('conflict', [record]))).toHaveLength(1)
    expect(conflictsToDecide(view('failed', [record]))).toHaveLength(0)
    // While undoing, one Temps never wrote is not in the way.
    expect(
      conflictsToDecide(view('undo_paused', [{ ...record, unwritten: true }]))
    ).toHaveLength(0)
    expect(canUndoRun({ ...view('undo_paused', [tunnel]), created: [] })).toBe(
      false
    )
  })

  test('names the record or tunnel and offers what undo may do', () => {
    expect(conflictSubject(record)).toBe('The A record for app.example.com')
    expect(conflictSubject(tunnel)).toBe('Tunnel homelab')
    expect(conflictChoices(tunnel, true).map((c) => c.label)).toEqual([
      'Keep the tunnel',
      'Remove it anyway',
    ])
    // A record this run did not write is never deleted by undo.
    expect(conflictChoices(record, true).map((c) => c.decision)).toEqual([
      'keep',
    ])
    expect(conflictChoices(record, false).map((c) => c.decision)).toEqual([
      'keep',
      'overwrite',
    ])
  })

  test('an edited Cloudflare rule is kept unless they say delete it (ADR 070 D2)', () => {
    const rule = entry({
      key: 'run-1/edge_rule/app.example.com/https_redirect',
      intent: {
        type: 'edge_rule',
        hostname: 'app.example.com',
        purpose: 'https_redirect',
      },
      conflict: 'it is now `(http.host eq "app.example.com")`',
    })
    expect(conflictSubject(rule)).toBe(
      'The Cloudflare redirect rule for app.example.com'
    )
    expect(conflictChoices(rule, true)).toEqual([
      { decision: 'keep', label: 'Keep the rule' },
      { decision: 'overwrite', label: 'Delete it anyway' },
    ])
  })

  test('an edited Access app is kept unless they say delete it (ADR 065 D9)', () => {
    expect(conflictSubject(accessApp)).toBe(
      'Cloudflare Access app temps-app.example.com-ab12'
    )
    expect(conflictChoices(accessApp, true)).toEqual([
      { decision: 'keep', label: 'Keep the app' },
      { decision: 'overwrite', label: 'Delete it anyway' },
    ])
  })
})

describe('signed-in gate choice (ADR 065 D7, D9)', () => {
  const field = (key: string): SetupField =>
    ({ key, label: key, kind: { type: 'text' }, required: false }) as SetupField

  test('only a signed-in plan names a gate', () => {
    expect(planGate('signed_in', 'cloudflare_access')).toBe('cloudflare_access')
    expect(planGate('signed_in', 'temps')).toBe('temps')
    expect(planGate('public', 'cloudflare_access')).toBeNull()
    expect(planGate('private', 'temps')).toBeNull()
  })

  test('a new Access app needs someone to let in', () => {
    const fields = [field('access_emails'), field('access_email_domains')]
    expect(accessPolicyMissing(fields, {})).toMatch(/at least one email/)
    expect(accessPolicyMissing(fields, { access_emails: ' , ' })).toMatch(
      /at least one email/
    )
    expect(
      accessPolicyMissing(fields, { access_emails: 'ana@example.com' })
    ).toBeNull()
    expect(
      accessPolicyMissing(fields, { access_email_domains: 'example.com' })
    ).toBeNull()
  })

  test('an option that uses an existing app asks nothing', () => {
    expect(accessPolicyMissing([field('access_provider_id')], {})).toBeNull()
    expect(accessPolicyMissing([], {})).toBeNull()
  })
})

describe('private addresses (ADR 064 D5)', () => {
  test('the headline says private, with the network', () => {
    const headline = reachabilityHeadline(
      environment({
        state: 'reachable',
        addresses: [
          address({
            address: 'internal.example.com',
            audience: 'private',
            network: 'Tailscale',
            state: 'reachable',
            way_in: 'private:homelab',
          }),
        ],
      })
    )
    expect(headline).toEqual({
      kind: 'private',
      address: 'internal.example.com',
      url: 'https://internal.example.com',
      network: 'Tailscale',
    })
    expect(wayInLabel('private:homelab')).toBe('Private listener on homelab')
  })

  test('an address for listed tailnet users is private too, and a public one comes first', () => {
    const listed = address({
      address: 'app.tailnet.example.com',
      audience: 'tailnet_users',
      network: 'Tailscale',
      state: 'reachable',
      way_in: 'private:homelab',
      extent: 'network',
    })
    expect(
      reachabilityHeadline(
        environment({ state: 'reachable', addresses: [listed] })
      )
    ).toEqual({
      kind: 'private',
      address: 'app.tailnet.example.com',
      url: 'https://app.tailnet.example.com',
      network: 'Listed tailnet users',
    })
    const open = address({
      address: 'app-production.example.com',
      source: 'generated',
      state: 'reachable',
    })
    expect(
      bestAddress([{ ...listed, source: 'generated' }, open])?.address
    ).toBe('app-production.example.com')
  })

  test('Domains names the network a private address is for', () => {
    expect(audienceLabel({ audience: 'private', network: 'Tailscale' })).toBe(
      'Private: Tailscale only'
    )
    expect(
      audienceLabel({ audience: 'private', network: '192.168.0.0/16' })
    ).toBe('Private: 192.168.0.0/16 only')
    expect(audienceLabel({ audience: 'private', network: null })).toBe(
      'Private'
    )
    expect(audienceLabel({ audience: 'public' })).toBe('Anyone')
  })

  test('the private option warns that its DNS record reveals the name', () => {
    const option = {
      kind: 'private_worker' as const,
      title: 'Only my private network, through homelab',
      description: '',
      actions: 1,
      recommended: true,
      way_in: 'private:homelab',
      steps: [],
      fields: [],
      warnings: [
        'This adds a public DNS record: anyone can look up internal.example.com and see that it exists and that it points at 100.101.102.103.',
      ],
      required_permissions: [],
    }
    expect(privateDnsWarning(option)).toContain('100.101.102.103')
    expect(
      privateDnsWarning({ ...option, kind: 'direct_managed_dns' })
    ).toBeNull()
  })
})

describe('tailnet names (ADR 065)', () => {
  test('a Serve entry in conflict on undo can only be left', () => {
    const entry = {
      at: '2026-10-25T10:00:00Z',
      key: 'run-1:tailscale_serve',
      state: 'conflict' as const,
      intent: {
        type: 'tailscale_serve' as const,
        node_id: 2,
        node_name: 'homelab',
        address_id: 'custom:4',
        hostname: 'homelab.example.ts.net',
      },
    }
    expect(conflictSubject(entry)).toBe('homelab.example.ts.net on homelab')
    expect(conflictChoices(entry, true)).toEqual([
      { decision: 'keep', label: 'Leave the worker as it is' },
    ])
  })

  test('undo asks before deleting a Tailscale Service', () => {
    const entry = {
      at: '2026-10-25T10:00:00Z',
      key: 'run-1:tailscale_service/example.ts.net/svc:myapp',
      state: 'conflict' as const,
      intent: {
        type: 'tailscale_service' as const,
        tailnet: 'example.ts.net',
        name: 'svc:myapp',
        marker: 'temps:inst1:1',
      },
    }
    expect(conflictSubject(entry)).toBe('Tailscale Service `svc:myapp`')
    expect(conflictChoices(entry, true)).toEqual([
      { decision: 'keep', label: 'Keep it' },
      { decision: 'overwrite', label: 'Delete it' },
    ])
  })

  test('resuming asks for the OAuth client again only before it is saved', () => {
    const run: RunView = {
      id: 3,
      audience: 'private',
      option: 'tailscale_service_with_credential',
      state: 'interrupted',
      steps: [
        {
          kind: 'save_tailscale_credential',
          label: 'Save',
          status: 'pending',
        },
        {
          kind: 'define_tailscale_service',
          label: 'Define',
          status: 'pending',
        },
      ],
      created: [],
      journal: [],
      undo: [],
      created_at: '',
      updated_at: '',
    }
    expect(resumeNeedsTailscaleCredential(run)).toBe(true)
    expect(resumeNeedsToken(run)).toBe(false)
    expect(
      resumeNeedsTailscaleCredential({
        ...run,
        steps: [
          { kind: 'save_tailscale_credential', label: 'Save', status: 'done' },
        ],
      })
    ).toBe(false)
  })
})

describe('plan for the typed address', () => {
  test('is current once the address settled and its own plan arrived', () => {
    expect(
      planIsCurrent({
        typed: ' app.example.com ',
        requested: 'app.example.com',
        placeholder: false,
      })
    ).toBe(true)
  })

  test('is not while the typed address is still being debounced', () => {
    expect(
      planIsCurrent({
        typed: 'shop.example.com',
        requested: 'app.example.com',
        placeholder: false,
      })
    ).toBe(false)
  })

  test('is not while the previous plan stands in as placeholder data', () => {
    expect(
      planIsCurrent({
        typed: 'shop.example.com',
        requested: 'shop.example.com',
        placeholder: true,
      })
    ).toBe(false)
  })
})

describe('tailnet users (ADR 065 D6)', () => {
  test('logins and tags are split, lower-cased, sorted and deduplicated', () => {
    expect(
      parsePrincipals(
        'Bob@Example.com, tag:CI\nalice@example.com  bob@example.com'
      )
    ).toEqual({
      principals: [
        { kind: 'login', value: 'alice@example.com' },
        { kind: 'login', value: 'bob@example.com' },
        { kind: 'tag', value: 'tag:ci' },
      ],
      invalid: [],
    })
  })

  test('what is neither a login nor a tag is reported, never guessed', () => {
    expect(
      parsePrincipals('alice, tag:, tag:-x, tag:a_b, @example.com, a@')
    ).toEqual({
      principals: [],
      invalid: ['alice', 'tag:', 'tag:-x', 'tag:a_b', '@example.com', 'a@'],
    })
  })

  test('nothing typed is an empty list', () => {
    expect(parsePrincipals('  \n ,')).toEqual({ principals: [], invalid: [] })
  })

  test('the label names who it is for', () => {
    expect(audienceLabel({ audience: 'tailnet_users', network: null })).toBe(
      'Listed tailnet users'
    )
  })
})

describe('DNS provider setup', () => {
  test('names the account type that is missing', () => {
    expect(dnsProviderTypeLabel('cloudflare')).toBe('Cloudflare')
    expect(dnsProviderTypeLabel('Route53')).toBe('Route 53')
    expect(dnsProviderTypeLabel('unknown-kind')).toBe('unknown-kind')
    expect(dnsProviderTypeLabel(null)).toBe('')
  })

  test('links to adding one and comes back', () => {
    const back = '/projects/shop/environments/4/reachability?audience=public'
    const path = dnsProviderSetupPath('cloudflare', back)
    const url = new URL(path, 'http://console.test')
    expect(url.pathname).toBe('/dns-providers/add')
    expect(url.searchParams.get('provider')).toBe('cloudflare')
    expect(url.searchParams.get('return')).toBe(back)
    expect(
      new URL(
        dnsProviderSetupPath(null, back),
        'http://console.test'
      ).searchParams.has('provider')
    ).toBe(false)
  })
})

describe('Visit button', () => {
  const generated = 'http://hello-temps-production.localho.st'

  test('opens the reachable custom domain, not the generated address', () => {
    const url = visitUrl(
      environment({
        state: 'reachable',
        addresses: [
          address({
            address: 'hello-temps-production.localho.st',
            source: 'generated',
            state: 'reachable',
          }),
          address({
            address: 'app12.autoship.so',
            state: 'reachable',
            way_in: 'tunnel:autoship-so',
          }),
        ],
      }),
      generated
    )
    expect(url).toBe('https://app12.autoship.so')
  })

  test('opens a configured domain even before it reaches the app', () => {
    const url = visitUrl(
      environment({
        addresses: [
          address({
            address: 'hello-temps-production.localho.st',
            source: 'generated',
          }),
          address({ address: 'app12.autoship.so' }),
        ],
      }),
      generated
    )
    expect(url).toBe('https://app12.autoship.so')
  })

  test('offers no Visit when nothing reaches it and no domain is set', () => {
    const url = visitUrl(
      environment({
        addresses: [
          address({
            address: 'hello-temps-production.localho.st',
            source: 'generated',
          }),
        ],
      }),
      generated
    )
    expect(url).toBeUndefined()
  })

  test('uses the environment URL until the check answers', () => {
    expect(visitUrl(undefined, generated)).toBe(generated)
    expect(
      visitUrl(environment({ state: 'checking', addresses: [] }), generated)
    ).toBe(generated)
  })
})

describe('what Temps will do, as answered', () => {
  const option = {
    kind: 'direct_managed_dns' as const,
    title: 'Straight to control-plane',
    description: '',
    actions: 1,
    recommended: true,
    way_in: 'direct:control-plane',
    steps: [
      { kind: 'attach_domain' as const, label: 'Attach myapp.example.com' },
      {
        kind: 'set_dns_record' as const,
        label:
          "Point myapp.example.com at 203.0.113.10 in example.com (proxied by Cloudflare, as the zone's default)",
      },
    ],
    fields: [
      {
        key: 'dns_proxy',
        label: 'How the record is served',
        required: false,
        placeholder: 'proxied',
        kind: {
          type: 'choice' as const,
          choices: [
            { value: 'proxied', label: 'Proxied through Cloudflare' },
            { value: 'dns_only', label: 'DNS only' },
          ],
        },
      },
    ],
    warnings: [],
    required_permissions: [],
  }

  test('choosing DNS only changes the record step the preview shows', () => {
    const steps = stepsWithAnswers(option, { dns_proxy: 'dns_only' })
    expect(steps[1]?.label).toBe(
      'Point myapp.example.com at 203.0.113.10 in example.com (DNS only)'
    )
    expect(steps[0]).toEqual(option.steps[0])
  })

  test("no answer, or the default, keeps the plan's own wording", () => {
    for (const answers of [
      undefined,
      {},
      { dns_proxy: '' },
      { dns_proxy: 'proxied' },
    ]) {
      expect(stepsWithAnswers(option, answers)).toBe(option.steps)
    }
  })
})

describe('an address that only opens inside', () => {
  const inside = (
    extent: 'network' | 'this_computer',
    overrides: Partial<AddressReachability> = {}
  ) =>
    address({
      address: 'app.internal.example.com',
      state: 'unknown',
      extent,
      internal: {
        state: 'reachable',
        extent,
        url: 'http://app.internal.example.com:8080/',
        reason: '',
      },
      ...overrides,
    })

  test('is where Visit goes, at the URL that opened', () => {
    const lan = environment({ addresses: [inside('network')] })
    expect(visitUrl(lan, 'http://app.localho.st', false)).toBe(
      'http://app.internal.example.com:8080/'
    )
    // A public address still comes first.
    const both = environment({
      addresses: [
        inside('network'),
        address({ address: 'shop.example.com', state: 'reachable' }),
      ],
    })
    expect(visitUrl(both, null, false)).toBe('https://shop.example.com')
  })

  test('is no link when it opens only on the server and the reader is elsewhere', () => {
    const local = environment({
      addresses: [
        inside('this_computer', {
          address: 'app.localho.st',
          source: 'generated',
        }),
      ],
    })
    expect(visitUrl(local, 'http://app.localho.st:8080', false)).toBeUndefined()
    expect(visitUrl(local, 'http://app.localho.st:8080', true)).toBe(
      'http://app.internal.example.com:8080/'
    )
    // A configured domain that points at the server's loopback is not one
    // either, whatever its name; one that is still to be set up is.
    const domain = inside('this_computer', { address: 'shop.example.com' })
    for (const state of ['unknown', 'not_reachable'] as const)
      expect(
        visitUrl(
          environment({ state, addresses: [domain] }),
          'https://shop.example.com',
          false
        )
      ).toBeUndefined()
    expect(
      visitUrl(
        environment({
          addresses: [domain, address({ address: 'www.example.com' })],
        }),
        null,
        false
      )
    ).toBe('https://www.example.com')
    // It does not take the environment's own address with it.
    expect(
      visitUrl(
        environment({ state: 'unknown', addresses: [domain] }),
        'https://app.example.com',
        false
      )
    ).toBe('https://app.example.com')
    // Nor before the check has answered.
    expect(
      visitUrl(undefined, 'http://app.localho.st:8080', false)
    ).toBeUndefined()
    expect(visitUrl(undefined, 'http://app.localho.st:8080', true)).toBe(
      'http://app.localho.st:8080'
    )
  })

  test('is the headline, unless an address lost the internet', () => {
    expect(
      reachabilityHeadline(environment({ addresses: [inside('network')] }))
    ).toEqual({
      kind: 'inside',
      address: 'app.internal.example.com',
      url: 'http://app.internal.example.com:8080/',
      extent: 'network',
    })
    expect(
      reachabilityHeadline(
        environment({
          addresses: [
            inside('network', { lost_internet_at: '2026-12-01T10:00:00Z' }),
          ],
        })
      )
    ).toMatchObject({ kind: 'lost_internet', opens: 'network' })
    // A private address that works does not make up for it; a public one does.
    const lost = inside('network', { lost_internet_at: '2026-12-01T10:00:00Z' })
    const headline = (audience: AddressReachability['audience']) =>
      reachabilityHeadline(
        environment({
          addresses: [
            lost,
            address({
              address: 'tools.example.com',
              state: 'reachable',
              audience,
            }),
          ],
        })
      ).kind
    expect(headline('private')).toBe('lost_internet')
    expect(headline('public')).toBe('public')
  })
})
