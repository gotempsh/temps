// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  buildCreateRuleRequest,
  describePorts,
  describeSubject,
  allowedEgressDestinations,
  applyProfileChange,
  egressDenyRules,
  enforcementNotChecked,
  applyingRefetchInterval,
  effectivePolicyEnforcementText,
  ENFORCEMENT_NOT_REPORTED,
  withEnforcementReport,
  egressProfileSummary,
  ENFORCEMENT_LIMITS,
  HOST_RULES_UNAVAILABLE,
  isNodeNetworkPolicyMode,
  networkPolicyModeUnavailableReason,
  normalizeNodeNetworkPolicyMode,
  profileUpdate,
  nodeNetworkPolicyMode,
  ruleDeleteBlockedReason,
  ruleNotEnforcedReason,
  rulesQuery,
  unenforcedRestrictionReason,
  type EffectivePolicy,
  type NetworkPolicyRule,
  type RuleFormValues,
} from './network-policy'

function form(overrides: Partial<RuleFormValues>): RuleFormValues {
  return {
    subject_kind: 'sandbox',
    subject_id: '42',
    direction: 'egress',
    peer_kind: 'cidr',
    peer_ref: '10.20.0.0/16',
    port_start: '',
    port_end: '',
    protocol: 'tcp',
    action: 'allow',
    description: '',
    ...overrides,
  }
}

function rule(overrides: Partial<NetworkPolicyRule>): NetworkPolicyRule {
  return {
    id: 1,
    subject_kind: 'sandbox',
    subject_id: 42,
    direction: 'egress',
    peer_kind: 'service',
    peer_ref: '12',
    port_start: null,
    port_end: null,
    protocol: 'tcp',
    action: 'allow',
    origin: 'operator',
    link_table: null,
    link_id: null,
    description: null,
    created_by: 1,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    enforceable: true,
    ...overrides,
  }
}

describe('rulesQuery', () => {
  test('sends the subject filter only as a pair', () => {
    expect(rulesQuery({ subject_kind: 'sandbox', page: 1 })).toEqual({
      page: 1,
    })
    expect(
      rulesQuery({ subject_kind: 'service', subject_id: 3, origin: 'link' })
    ).toEqual({ subject_kind: 'service', subject_id: 3, origin: 'link' })
  })
})

describe('buildCreateRuleRequest', () => {
  test('omits empty optional fields', () => {
    expect(buildCreateRuleRequest(form({}))).toEqual({
      ok: true,
      value: {
        subject_kind: 'sandbox',
        subject_id: 42,
        direction: 'egress',
        peer_kind: 'cidr',
        peer_ref: '10.20.0.0/16',
        protocol: 'tcp',
        action: 'allow',
      },
    })
  })

  test('sends a port range and description', () => {
    const result = buildCreateRuleRequest(
      form({
        peer_kind: 'cidr',
        peer_ref: '10.0.0.0/8',
        port_start: '8000',
        port_end: '8100',
        description: ' internal APIs ',
      })
    )
    expect(result.ok && result.value).toMatchObject({
      port_start: 8000,
      port_end: 8100,
      description: 'internal APIs',
    })
  })

  test('refuses a hostname peer until something enforces it', () => {
    for (const direction of ['egress', 'ingress'] as const) {
      const result = buildCreateRuleRequest(
        form({
          direction,
          peer_kind: 'host',
          peer_ref: 'registry.example.test',
        })
      )
      expect(result).toEqual({
        ok: false,
        error: HOST_RULES_UNAVAILABLE,
        field: 'peer_kind',
      })
    }
  })

  test('refuses a last port without a first, and bad ranges', () => {
    expect(buildCreateRuleRequest(form({ port_end: '80' })).ok).toBe(false)
    expect(buildCreateRuleRequest(form({ port_start: '70000' })).ok).toBe(false)
    expect(
      buildCreateRuleRequest(form({ port_start: '90', port_end: '80' })).ok
    ).toBe(false)
  })

  test('names the environment for a deployment subject', () => {
    const result = buildCreateRuleRequest(
      form({ subject_kind: 'deployment', subject_id: '0' })
    )
    expect(!result.ok && result.error).toContain('environment ID')
  })
})

describe('display helpers', () => {
  test('describePorts', () => {
    expect(describePorts(rule({}))).toBe('every port/tcp')
    expect(describePorts(rule({ peer_kind: 'host', protocol: 'any' }))).toBe(
      '80, 443'
    )
    expect(describePorts(rule({ port_start: 443, port_end: 443 }))).toBe(
      '443/tcp'
    )
    expect(
      describePorts(rule({ port_start: 1, port_end: 9, protocol: 'udp' }))
    ).toBe('1-9/udp')
  })

  test('describeSubject calls a deployment an environment', () => {
    expect(describeSubject('deployment', 7)).toBe('environment 7')
    expect(describeSubject('sandbox', 7)).toBe('sandbox 7')
  })

  test('link rules are not deleted directly', () => {
    expect(ruleDeleteBlockedReason(rule({ origin: 'link' }))).toContain(
      'remove the link'
    )
    expect(ruleDeleteBlockedReason(rule({}))).toBeNull()
  })

  test('nodeNetworkPolicyMode finds the node', () => {
    const list = {
      nodes: [
        {
          node_id: 0,
          name: 'control-plane',
          role: 'control',
          status: 'online',
          mode: 'shadow',
          supports_enforcement: true,
          enforcement_unavailable_reason: null,
        },
      ],
    }
    expect(nodeNetworkPolicyMode(list, 0)?.mode).toBe('shadow')
    expect(nodeNetworkPolicyMode(list, 5)).toBeUndefined()
  })

  test('a mode named legacy, by an older server, reads as off', () => {
    expect(normalizeNodeNetworkPolicyMode('legacy')).toBe('off')
    expect(normalizeNodeNetworkPolicyMode('enforce')).toBe('enforce')
    expect(isNodeNetworkPolicyMode('legacy')).toBe(true)
    expect(isNodeNetworkPolicyMode('off')).toBe(true)
    expect(isNodeNetworkPolicyMode('paused')).toBe(false)
  })

  test('stored hostname rules are flagged as not enforced', () => {
    expect(ruleNotEnforcedReason(rule({}))).toBeNull()
    expect(
      ruleNotEnforcedReason(rule({ peer_kind: 'host', enforceable: false }))
    ).toContain('egress proxy')
  })

  test('workers offer only Off, with the reason', () => {
    const worker = {
      node_id: 3,
      name: 'worker-3',
      role: 'worker',
      status: 'online',
      mode: 'enforce',
      supports_enforcement: false,
      enforcement_unavailable_reason: 'No enforcer runs on worker nodes yet.',
    }
    expect(networkPolicyModeUnavailableReason(worker, 'off')).toBeNull()
    expect(networkPolicyModeUnavailableReason(worker, 'shadow')).toBe(
      'No enforcer runs on worker nodes yet.'
    )
    expect(
      networkPolicyModeUnavailableReason(
        { ...worker, enforcement_unavailable_reason: null },
        'enforce'
      )
    ).toContain('cannot')
    expect(
      networkPolicyModeUnavailableReason(
        { ...worker, node_id: 0, supports_enforcement: true },
        'enforce'
      )
    ).toBeNull()
  })

  test('enforcement text names the nodes the workload runs on', () => {
    expect(effectivePolicyEnforcementText(policy())).toBe(
      'Enforced on control-plane, worker-3.'
    )
  })

  test('enforcement text gives the reason when a node does not enforce', () => {
    const reason =
      'This environment runs on worker-3 (off), which is not in Enforce mode.'
    expect(
      effectivePolicyEnforcementText(
        policy({
          enforced: false,
          enforcement: {
            configured: false,
            placed: true,
            reason,
            setup_path: '/settings/network-policy',
            nodes: [
              {
                node_id: 3,
                name: 'worker-3',
                mode: 'off',
                enforcing: false,
                applying: false,
              },
            ],
            applying: false,
            nodes_withheld: false,
          },
        })
      )
    ).toBe(reason)
  })

  test('a workload that runs nowhere yet is enforced when every node is', () => {
    expect(
      effectivePolicyEnforcementText(
        policy({
          enforcement: {
            configured: true,
            placed: false,
            applying: false,
            nodes: [],
            nodes_withheld: false,
          },
        })
      )
    ).toBe(
      'Enforced: every node that can run this workload is in Enforce mode.'
    )
  })

  test('a reader without instance settings is told it is enforced, not where', () => {
    expect(
      effectivePolicyEnforcementText(
        policy({
          enforcement: {
            configured: true,
            placed: true,
            applying: false,
            nodes: [],
            nodes_withheld: true,
          },
        })
      )
    ).toBe('Enforced on every node this workload runs on.')
  })
})

describe('withEnforcementReport', () => {
  test('a server that reports enforcement is taken as it is', () => {
    const reported = policy()
    expect(withEnforcementReport(reported)).toBe(reported)
  })

  test('an older server without a report reads as not checked, never enforced', () => {
    // Its `enforced` meant that some node, anywhere, enforces.
    const { enforcement: _absent, ...older } = policy({ enforced: true })
    const read = withEnforcementReport(older as EffectivePolicy)
    expect(read.enforced).toBe(false)
    expect(enforcementNotChecked(read.enforcement)).toBe(true)
    expect(effectivePolicyEnforcementText(read)).toBe(ENFORCEMENT_NOT_REPORTED)
    expect(unenforcedRestrictionReason(read)).toBeNull()
    // Its answer to a change has no report either.
    const changed = applyProfileChange(read, {
      egress: 'none',
      ingress: 'open',
      egress_source: 'override',
      ingress_source: 'default',
    })
    expect(changed.profile.egress).toBe('none')
    expect(changed.enforced).toBe(false)
    expect(changed.enforcement.reason).toBe(ENFORCEMENT_NOT_REPORTED)
  })

  test('a report is asked for again only while nodes are applying a change', () => {
    const applying = { ...policy().enforcement, configured: false }
    expect(applyingRefetchInterval({ ...applying, applying: true })).toBe(
      15_000
    )
    expect(applyingRefetchInterval(applying)).toBe(false)
    expect(applyingRefetchInterval(null)).toBe(false)
  })
})

/** A restricted sandbox enforced on the two nodes it runs on. */
function policy(overrides: Partial<EffectivePolicy> = {}): EffectivePolicy {
  return {
    subject_kind: 'sandbox',
    subject_id: 1,
    profile: {
      egress: 'restricted',
      ingress: 'open',
      egress_source: 'default',
      ingress_source: 'default',
    },
    rules: [],
    inbound_links: [],
    enforcing_nodes: [0, 3],
    enforced: true,
    enforcement: {
      configured: true,
      placed: true,
      nodes: [
        {
          node_id: 0,
          name: 'control-plane',
          mode: 'enforce',
          enforcing: true,
          applying: false,
        },
        {
          node_id: 3,
          name: 'worker-3',
          mode: 'enforce',
          enforcing: true,
          applying: false,
        },
      ],
      applying: false,
      nodes_withheld: false,
    },
    ...overrides,
  }
}

describe('applyProfileChange', () => {
  test('takes the new profile and what the server says is enforced', () => {
    const next = applyProfileChange(policy(), {
      egress: 'open',
      ingress: 'open',
      egress_source: 'override',
      ingress_source: 'default',
      enforcement: {
        configured: false,
        placed: true,
        reason: 'worker-3 is in Off mode.',
        setup_path: '/settings/network-policy',
        applying: false,
        nodes: [],
        nodes_withheld: false,
      },
    })
    expect(next.profile).toEqual({
      egress: 'open',
      ingress: 'open',
      egress_source: 'override',
      ingress_source: 'default',
    })
    expect(next.enforced).toBe(false)
    expect(next.enforcement.reason).toBe('worker-3 is in Off mode.')
    // Everything else about the policy is kept.
    expect(next.subject_id).toBe(1)
  })
  test('reads as not checked, never enforced, when the server could not read it', () => {
    const before = policy()
    const next = applyProfileChange(before, {
      egress: 'open',
      ingress: 'open',
      egress_source: 'override',
      ingress_source: 'default',
      enforcement: null,
    })
    expect(next.profile.egress).toBe('open')
    // The earlier report may be out of date; it is not reused.
    expect(next.enforced).toBe(false)
    expect(enforcementNotChecked(next.enforcement)).toBe(true)
    expect(next.enforcement.nodes).toEqual([])
    expect(enforcementNotChecked(before.enforcement)).toBe(false)
    // Not reported as an unenforced restriction either: it is unknown.
    expect(
      unenforcedRestrictionReason({ ...next, profile: before.profile })
    ).toBeNull()
  })
})

describe('egressProfileSummary', () => {
  test('says what each profile blocks', () => {
    expect(egressProfileSummary('open')).toBe(
      'Reaches any address, on any port.'
    )
    // Neither promises more than a node does: it refuses new connections,
    // and only where it enforces.
    for (const profile of ['restricted', 'none']) {
      const summary = egressProfileSummary(profile)
      expect(summary).toContain('node that enforces it')
      expect(summary).toContain('new connection')
      expect(summary).not.toContain('is blocked')
    }
    expect(egressProfileSummary('none')).toContain('Reaches nothing')
    expect(egressProfileSummary('sideways')).toBe('Unknown profile "sideways".')
  })
})

test('the limits of enforcement are named plainly', () => {
  expect(ENFORCEMENT_LIMITS).toContain('15 seconds after it starts')
  expect(ENFORCEMENT_LIMITS).toContain('stay open')
  expect(ENFORCEMENT_LIMITS).toContain('A port a workload publishes')
})

describe('allowedEgressDestinations', () => {
  test('lists egress allow rules only, with their ports and origin', () => {
    const destinations = allowedEgressDestinations(
      policy({
        rules: [
          rule({ id: 1, port_start: 5432, origin: 'link' }),
          rule({
            id: 2,
            peer_kind: 'cidr',
            peer_ref: '10.20.0.0/16',
            port_start: null,
            protocol: 'any',
            origin: 'operator',
          }),
          rule({
            id: 3,
            action: 'deny',
            peer_kind: 'cidr',
            peer_ref: '0.0.0.0/0',
          }),
          rule({ id: 4, direction: 'ingress' }),
        ],
      })
    )
    expect(destinations).toEqual([
      {
        id: 1,
        origin: 'link',
        text: 'service 12 on 5432/tcp',
        enforceable: true,
      },
      {
        id: 2,
        origin: 'operator',
        text: 'cidr 10.20.0.0/16 on every port',
        enforceable: true,
      },
    ])
  })
})

describe('egressDenyRules', () => {
  test('lists the egress denies that win over a matching allow', () => {
    const both = policy({
      rules: [
        rule({
          id: 1,
          peer_kind: 'cidr',
          peer_ref: '10.20.0.0/16',
          port_start: 5432,
        }),
        rule({
          id: 2,
          action: 'deny',
          peer_kind: 'cidr',
          peer_ref: '10.20.0.0/16',
          port_start: 5432,
        }),
        rule({ id: 3, action: 'deny', direction: 'ingress' }),
        rule({
          id: 4,
          action: 'deny',
          peer_kind: 'hostname',
          peer_ref: 'example.test',
          enforceable: false,
        }),
      ],
    })
    expect(egressDenyRules(both)).toEqual([
      {
        id: 2,
        origin: 'operator',
        text: 'cidr 10.20.0.0/16 on 5432/tcp',
        enforceable: true,
      },
      {
        id: 4,
        origin: 'operator',
        text: 'hostname example.test on every port/tcp',
        enforceable: false,
      },
    ])
    expect(egressDenyRules(policy())).toEqual([])
  })
})

describe('unenforcedRestrictionReason', () => {
  const unenforced = {
    configured: false,
    placed: true,
    reason: 'This environment runs on worker-3 (off).',
    setup_path: '/settings/network-policy',
    applying: false,
    nodes: [],
    nodes_withheld: false,
  }
  test('a restricted profile on a node that does not enforce says why', () => {
    expect(
      unenforcedRestrictionReason(policy({ enforcement: unenforced }))
    ).toBe('This environment runs on worker-3 (off).')
  })
  test('an open profile has nothing to enforce', () => {
    expect(
      unenforcedRestrictionReason(
        policy({
          profile: {
            egress: 'open',
            ingress: 'open',
            egress_source: 'default',
            ingress_source: 'default',
          },
          enforcement: unenforced,
        })
      )
    ).toBeNull()
  })
  test('an open profile with a deny rule still has something to enforce', () => {
    expect(
      unenforcedRestrictionReason(
        policy({
          profile: {
            egress: 'open',
            ingress: 'open',
            egress_source: 'default',
            ingress_source: 'default',
          },
          rules: [
            rule({ action: 'deny', peer_kind: 'cidr', peer_ref: '10.0.0.0/8' }),
          ],
          enforcement: unenforced,
        })
      )
    ).toBe('This environment runs on worker-3 (off).')
  })
  test('an enforced restriction has no warning', () => {
    expect(unenforcedRestrictionReason(policy())).toBeNull()
  })
  test('a missing reason still says the restriction is not applied', () => {
    expect(
      unenforcedRestrictionReason(
        policy({ enforcement: { ...unenforced, reason: null } })
      )
    ).toContain('not enforced')
  })
})

describe('profileUpdate', () => {
  const current = {
    egress: 'restricted',
    ingress: 'none',
    egress_source: 'default',
    ingress_source: 'override',
  }
  test('keeps the other direction override', () => {
    expect(profileUpdate(current, 'egress', 'open')).toEqual({
      egress: 'open',
      ingress: 'none',
    })
  })
  test('resetting a direction omits it and drops a defaulted one', () => {
    expect(profileUpdate(current, 'ingress', undefined)).toEqual({})
  })
})
