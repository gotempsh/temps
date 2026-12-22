// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  createRule,
  deleteRule,
  getEffectivePolicy as getEffectivePolicyOperation,
  getEnvironmentNetworkPolicy as getEnvironmentNetworkPolicyOperation,
  getNetworkPolicySettings as getNetworkPolicySettingsOperation,
  getRule,
  listNodeModes,
  listRules,
  setNodeMode,
  setProfile,
  updateNetworkPolicySettings as updateNetworkPolicySettingsOperation,
} from '@/api/client'
import type {
  CreateNetworkPolicyRuleRequest as CreateNetworkPolicyRuleBody,
  EffectivePolicyResponse,
  EnforcementResponse,
  ListRulesData,
  NetworkPolicyRuleListResponse,
  NetworkPolicyRuleResponse,
  NetworkPolicySettingsResponse,
  NodeNetworkPolicyModeListResponse,
  NodeNetworkPolicyModeResponse,
  ProfileResponse,
  SetProfileRequest as SetProfileBody,
  ProfileChangeResponse,
} from '@/api/client'

/** What a rule is attached to (ADR-052 §4 / ADR-055 §9). */
export type SubjectKind =
  'deployment' | 'sandbox' | 'service' | 'function' | 'job'
export const SUBJECT_KINDS: readonly SubjectKind[] = [
  'deployment',
  'sandbox',
  'service',
  'function',
  'job',
]
export type Direction = 'egress' | 'ingress'
export type PeerKind = 'service' | 'workload' | 'cidr' | 'host'
export const PEER_KINDS: readonly PeerKind[] = [
  'service',
  'workload',
  'cidr',
  'host',
]
export type Protocol = 'tcp' | 'udp' | 'any'
export type RuleAction = 'allow' | 'deny'
export type RuleOrigin = 'link' | 'operator' | 'system'
export type Profile = 'open' | 'restricted' | 'none'
/**
 * A node's network policy mode. `off` was called `legacy`; a server of
 * either age is read (`normalizeNodeNetworkPolicyMode`).
 */
export type NodeNetworkPolicyMode = 'off' | 'shadow' | 'enforce'

/** The mode under its current name: `legacy` reads as `off`. */
export function normalizeNodeNetworkPolicyMode(value: string): string {
  return value === 'legacy' ? 'off' : value
}

/**
 * A rule, as the server returns it (enums arrive as plain strings). `link`
 * rules are removed by unlinking, not deleted directly.
 */
export type NetworkPolicyRule = NetworkPolicyRuleResponse

/** A page of rules. */
export type NetworkPolicyRuleList = NetworkPolicyRuleListResponse

/** The list filters. `subject_kind` and `subject_id` go together. */
export interface ListRulesParams {
  subject_kind?: SubjectKind
  subject_id?: number
  origin?: RuleOrigin
  page?: number
  page_size?: number
}

/** The create request, with its enum fields narrowed to the known values. */
export type CreateNetworkPolicyRuleRequest = CreateNetworkPolicyRuleBody & {
  subject_kind: SubjectKind
  direction: Direction
  peer_kind: PeerKind
  protocol?: Protocol
  action: RuleAction
}

/** A subject's profile per direction, and whether it is the kind's default. */
export type ProfileSettings = ProfileResponse

/** Everything that applies to one subject. */
export type EffectivePolicy = EffectivePolicyResponse

/**
 * Whether a policy is applied where the workload runs: `configured`, and when
 * it is not, the `reason` and the console path (`setup_path`) that fixes it.
 */
export type Enforcement = EnforcementResponse

/** The profile now in effect after a change, and whether it is enforced. */
export type ProfileChange = ProfileChangeResponse

/** Instance-wide network policy settings. */
export type NetworkPolicySettings = NetworkPolicySettingsResponse

/** The egress profiles a new environment can start with. */
export type DefaultEnvironmentEgress = 'open' | 'restricted'

/** Omit a direction for the kind's default. */
export type SetProfileRequest = SetProfileBody & {
  egress?: Profile
  ingress?: Profile
}

/** One node's enforcement mode. Node 0 is the control plane. */
export type NodeNetworkPolicyModeEntry = NodeNetworkPolicyModeResponse

/** Every node's enforcement mode. */
export type NodeNetworkPolicyModeList = NodeNetworkPolicyModeListResponse

// ── Query keys ─────────────────────────────────────────────────────────────

export const networkPolicyKeys = {
  all: ['network-policy'] as const,
  rules: (params: ListRulesParams) =>
    ['network-policy', 'rules', params] as const,
  rule: (ruleId: number) => ['network-policy', 'rule', ruleId] as const,
  subject: (kind: string, id: number) =>
    ['network-policy', 'subject', kind, id] as const,
  nodes: ['network-policy', 'nodes'] as const,
  settings: ['network-policy', 'settings'] as const,
  environment: (projectId: number, environmentId: number) =>
    ['network-policy', 'environment', projectId, environmentId] as const,
}

// ── Requests ───────────────────────────────────────────────────────────────

/** The query object sent for a list; empty filters are omitted. */
export function rulesQuery(
  params: ListRulesParams
): NonNullable<ListRulesData['query']> {
  const query: NonNullable<ListRulesData['query']> = {}
  if (params.subject_kind && params.subject_id !== undefined) {
    query.subject_kind = params.subject_kind
    query.subject_id = params.subject_id
  }
  if (params.origin) query.origin = params.origin
  if (params.page !== undefined) query.page = params.page
  if (params.page_size !== undefined) query.page_size = params.page_size
  return query
}

export async function listNetworkPolicyRules(
  params: ListRulesParams
): Promise<NetworkPolicyRuleList> {
  const { data } = await listRules({
    query: rulesQuery(params),
    throwOnError: true,
  })
  return data
}

export async function getNetworkPolicyRule(
  ruleId: number
): Promise<NetworkPolicyRule> {
  const { data } = await getRule({
    path: { rule_id: ruleId },
    throwOnError: true,
  })
  return data
}

export async function createNetworkPolicyRule(
  request: CreateNetworkPolicyRuleRequest
): Promise<NetworkPolicyRule> {
  const { data } = await createRule({ body: request, throwOnError: true })
  return data
}

export async function deleteNetworkPolicyRule(ruleId: number): Promise<void> {
  await deleteRule({ path: { rule_id: ruleId }, throwOnError: true })
}

export async function getEffectivePolicy(
  subjectKind: SubjectKind,
  subjectId: number
): Promise<EffectivePolicy> {
  const { data } = await getEffectivePolicyOperation({
    path: { subject_kind: subjectKind, subject_id: subjectId },
    throwOnError: true,
  })
  return withEnforcementReport(data)
}

export async function setSubjectProfile(
  subjectKind: SubjectKind,
  subjectId: number,
  request: SetProfileRequest
): Promise<ProfileChange> {
  const { data } = await setProfile({
    path: { subject_kind: subjectKind, subject_id: subjectId },
    body: request,
    throwOnError: true,
  })
  return data
}

/**
 * An environment's policy, readable by anyone who can read the environment
 * (the per-subject read above is for instance settings readers).
 */
export async function getEnvironmentNetworkPolicy(
  projectId: number,
  environmentId: number
): Promise<EffectivePolicy> {
  const { data } = await getEnvironmentNetworkPolicyOperation({
    path: { project_id: projectId, environment_id: environmentId },
    throwOnError: true,
  })
  return withEnforcementReport(data)
}

export async function getNetworkPolicySettings(): Promise<NetworkPolicySettings> {
  const { data } = await getNetworkPolicySettingsOperation({
    throwOnError: true,
  })
  return data
}

export async function updateNetworkPolicySettings(
  defaultEnvironmentEgress: DefaultEnvironmentEgress
): Promise<NetworkPolicySettings> {
  const { data } = await updateNetworkPolicySettingsOperation({
    body: { default_environment_egress: defaultEnvironmentEgress },
    throwOnError: true,
  })
  return data
}

export async function listNodeNetworkPolicyModes(): Promise<NodeNetworkPolicyModeList> {
  const { data } = await listNodeModes({ throwOnError: true })
  return data
}

export async function setNodeNetworkPolicyMode(
  nodeId: number,
  mode: NodeNetworkPolicyMode
): Promise<NodeNetworkPolicyModeEntry> {
  const { data } = await setNodeMode({
    path: { node_id: nodeId },
    body: { mode },
    throwOnError: true,
  })
  return data
}

// ── Pure helpers ───────────────────────────────────────────────────────────

/** The raw values of the create form. */
export interface RuleFormValues {
  subject_kind: SubjectKind
  subject_id: string
  direction: Direction
  peer_kind: PeerKind
  peer_ref: string
  port_start: string
  port_end: string
  protocol: Protocol
  action: RuleAction
  description: string
}

/**
 * Why a hostname peer cannot be chosen. The server refuses such rules (409)
 * because nothing would enforce them; the form says so before sending.
 */
export const HOST_RULES_UNAVAILABLE =
  'Hostname rules are not available yet: no node runs the egress proxy that would enforce them. Use a CIDR block for the addresses instead.'

/**
 * Turn the create form into the request body, or the sentence explaining
 * what is wrong. The server validates again and its detail is shown verbatim.
 */
export function buildCreateRuleRequest(
  form: RuleFormValues
):
  | { ok: true; value: CreateNetworkPolicyRuleRequest }
  | { ok: false; error: string; field: keyof RuleFormValues } {
  const subjectId = Number(form.subject_id.trim())
  if (!Number.isInteger(subjectId) || subjectId <= 0) {
    return {
      ok: false,
      error:
        form.subject_kind === 'deployment'
          ? 'Subject ID must be the environment ID (a positive whole number).'
          : `Subject ID must be the ${form.subject_kind} ID (a positive whole number).`,
      field: 'subject_id',
    }
  }
  const peerRef = form.peer_ref.trim()
  if (peerRef === '') {
    return { ok: false, error: peerRefHint(form.peer_kind), field: 'peer_ref' }
  }
  if (form.peer_kind === 'host') {
    return { ok: false, error: HOST_RULES_UNAVAILABLE, field: 'peer_kind' }
  }
  const startText = form.port_start.trim()
  const endText = form.port_end.trim()
  let portStart: number | undefined
  let portEnd: number | undefined
  if (startText === '' && endText !== '') {
    return {
      ok: false,
      error: 'Set the first port when setting the last port.',
      field: 'port_start',
    }
  }
  if (startText !== '') {
    portStart = Number(startText)
    if (!isPort(portStart)) {
      return {
        ok: false,
        error: `Port ${startText} is not within 1-65535.`,
        field: 'port_start',
      }
    }
    if (endText !== '') {
      portEnd = Number(endText)
      if (!isPort(portEnd)) {
        return {
          ok: false,
          error: `Port ${endText} is not within 1-65535.`,
          field: 'port_end',
        }
      }
      if (portEnd < portStart) {
        return {
          ok: false,
          error: `Port range ${portStart}-${portEnd} ends before it starts.`,
          field: 'port_end',
        }
      }
    }
  }
  const description = form.description.trim()
  const value: CreateNetworkPolicyRuleRequest = {
    subject_kind: form.subject_kind,
    subject_id: subjectId,
    direction: form.direction,
    peer_kind: form.peer_kind,
    peer_ref: peerRef,
    protocol: form.protocol,
    action: form.action,
  }
  if (portStart !== undefined) value.port_start = portStart
  if (portEnd !== undefined) value.port_end = portEnd
  if (description !== '') value.description = description
  return { ok: true, value }
}

function isPort(value: number): boolean {
  return Number.isInteger(value) && value >= 1 && value <= 65535
}

/** What to type as the peer for each kind, with a concrete example. */
export function peerRefHint(kind: PeerKind): string {
  switch (kind) {
    case 'service':
      return 'Enter the service ID, e.g. 12.'
    case 'workload':
      return 'Enter the workload as <kind>/<id>, e.g. sandbox/42.'
    case 'cidr':
      return 'Enter a CIDR block, e.g. 10.0.0.0/8.'
    case 'host':
      return 'Enter a hostname, e.g. registry.example.test.'
  }
}

/** "every port", "443", "8000-8100", with the protocol. */
export function describePorts(rule: {
  port_start?: number | null
  port_end?: number | null
  protocol: string
  peer_kind?: string
}): string {
  const protocol = rule.protocol === 'any' ? '' : `/${rule.protocol}`
  if (rule.port_start == null) {
    return rule.peer_kind === 'host'
      ? `80, 443${protocol}`
      : `every port${protocol}`
  }
  if (rule.port_end == null || rule.port_end === rule.port_start) {
    return `${rule.port_start}${protocol}`
  }
  return `${rule.port_start}-${rule.port_end}${protocol}`
}

/** `sandbox 42`, `environment 7`: the subject the way an operator reads it. */
export function describeSubject(kind: string, id: number): string {
  return kind === 'deployment' ? `environment ${id}` : `${kind} ${id}`
}

/** Why a rule cannot be deleted from here, or `null` when it can. */
export function ruleDeleteBlockedReason(
  rule: NetworkPolicyRule
): string | null {
  if (rule.origin === 'link') {
    return 'This rule was created by a link; remove the link to remove it.'
  }
  return null
}

/** Why a stored rule is shown but not enforced, or `null` when it is. */
export function ruleNotEnforcedReason(rule: NetworkPolicyRule): string | null {
  return rule.enforceable
    ? null
    : 'Not enforced: hostname rules need the egress proxy, which no node runs yet.'
}

/**
 * Why `mode` cannot be selected on this node, or `null` when it can. Off
 * is always selectable, so a stale stored mode can be cleared.
 */
export function networkPolicyModeUnavailableReason(
  entry: NodeNetworkPolicyModeEntry,
  mode: NodeNetworkPolicyMode
): string | null {
  if (mode === 'off' || entry.supports_enforcement) return null
  return (
    entry.enforcement_unavailable_reason ??
    'This node cannot compute or apply network policies.'
  )
}

/** The node's network policy mode from the list, or `undefined`. */
export function nodeNetworkPolicyMode(
  list: NodeNetworkPolicyModeList | undefined,
  nodeId: number
): NodeNetworkPolicyModeEntry | undefined {
  return list?.nodes.find((node) => node.node_id === nodeId)
}

export function isNodeNetworkPolicyMode(
  value: string
): value is NodeNetworkPolicyMode {
  const mode = normalizeNodeNetworkPolicyMode(value)
  return mode === 'off' || mode === 'shadow' || mode === 'enforce'
}

/** What enforcement status means for one subject's effective policy. */
export function effectivePolicyEnforcementText(
  policy: EffectivePolicy
): string {
  const enforcement = policy.enforcement
  if (!enforcement.configured) {
    return (
      enforcement.reason ??
      'Stored but not enforced where this workload runs: the node is in Off or Shadow mode.'
    )
  }
  if (!enforcement.placed) {
    return 'Enforced: every node that can run this workload is in Enforce mode.'
  }
  // The node names are withheld without instance settings access.
  if (enforcement.nodes.length === 0) {
    return 'Enforced on every node this workload runs on.'
  }
  return `Enforced on ${enforcement.nodes.map((node) => node.name).join(', ')}.`
}

/** Why the enforcement report is missing after a saved change. */
export const ENFORCEMENT_NOT_CHECKED =
  'The change was saved, but whether it is enforced where the workload runs could not be checked. It is shown again once the policy reloads.'

/** Why there is no report from a server older than this console. */
export const ENFORCEMENT_NOT_REPORTED =
  'This Temps server does not report whether the policy is enforced where the workload runs. Update the server to see it here.'

/** How often to ask again while nodes are applying a change: one pass. */
const APPLYING_REFETCH_MS = 15_000

/**
 * `refetchInterval` for a query that shows an enforcement report: while the
 * nodes are only applying the latest change the answer changes by itself.
 */
export function applyingRefetchInterval(
  enforcement: Enforcement | null | undefined
): number | false {
  return enforcement?.applying ? APPLYING_REFETCH_MS : false
}

/** Stands in for a report the server did not give: never "enforced". */
function missingEnforcement(reason: string, placed: boolean): Enforcement {
  return {
    configured: false,
    reason,
    setup_path: null,
    placed,
    applying: false,
    nodes: [],
    nodes_withheld: false,
  }
}

/**
 * A policy as this console reads it. A server from before enforcement was
 * reported leaves `enforcement` out, and its `enforced` meant "some node
 * enforces", so the policy reads as not checked instead of breaking the page
 * or claiming protection.
 */
export function withEnforcementReport(
  policy: EffectivePolicy
): EffectivePolicy {
  const reported: Enforcement | undefined = policy.enforcement
  if (reported) return policy
  return {
    ...policy,
    enforced: false,
    enforcement: missingEnforcement(ENFORCEMENT_NOT_REPORTED, false),
  }
}

/**
 * Whether `enforcement` is the placeholder for a report the server did not
 * give (it could not read the nodes after a saved change, or is too old to
 * have one), rather than a report.
 */
export function enforcementNotChecked(
  enforcement: EffectivePolicy['enforcement']
): boolean {
  return (
    !enforcement.configured &&
    (enforcement.reason === ENFORCEMENT_NOT_CHECKED ||
      enforcement.reason === ENFORCEMENT_NOT_REPORTED)
  )
}

/**
 * The policy as it reads after a profile change: the new profile, and
 * whether it is enforced where the workload runs.
 *
 * The server leaves `enforcement` out (`null`) when the profile was saved
 * but reading the nodes then failed, and an older server never sends it. The
 * report loaded earlier may be out of
 * date (a node can have changed mode since), so it is not reused: the policy
 * reads as not checked, never as enforced, until it is fetched again.
 */
export function applyProfileChange(
  policy: EffectivePolicy,
  change: ProfileChange
): EffectivePolicy {
  const enforcement =
    change.enforcement ??
    missingEnforcement(
      change.enforcement === null
        ? ENFORCEMENT_NOT_CHECKED
        : ENFORCEMENT_NOT_REPORTED,
      policy.enforcement.placed
    )
  return {
    ...policy,
    profile: {
      egress: change.egress,
      ingress: change.ingress,
      egress_source: change.egress_source,
      ingress_source: change.ingress_source,
    },
    enforcement,
    enforced: enforcement.configured,
  }
}

/**
 * What a node in Enforce mode does not filter yet. Shown wherever a
 * restriction is chosen or reported, so "enforced" is not read as more than
 * it is.
 */
export const ENFORCEMENT_LIMITS =
  "Not covered yet: on a node that filters with nftables, a new container is unfiltered until the node's next pass, up to about 15 seconds after it starts, and connections it opens before that stay open. A port a workload publishes can also be reached by others on the same Docker network past its inbound rules."

/** What an egress profile lets a workload reach once a node enforces it. */
export function egressProfileSummary(profile: string): string {
  switch (profile) {
    case 'open':
      return 'Reaches any address, on any port.'
    case 'restricted':
      return 'Reaches its linked services and the destinations its rules allow. On a node that enforces it, other new connections are refused, the public internet included.'
    case 'none':
      return 'Reaches nothing: a node that enforces it refuses every new connection.'
    default:
      return `Unknown profile "${profile}".`
  }
}

/** One egress rule of a policy, as one readable line. */
export interface EgressRuleLine {
  id: number
  origin: string
  text: string
  /** `false` for a rule stored but not enforced (a hostname rule). */
  enforceable: boolean
}

function egressRuleLines(
  policy: Pick<EffectivePolicy, 'rules'>,
  action: 'allow' | 'deny'
): EgressRuleLine[] {
  return policy.rules
    .filter((rule) => rule.direction === 'egress' && rule.action === action)
    .map((rule) => ({
      id: rule.id,
      origin: rule.origin,
      text: `${rule.peer_kind} ${rule.peer_ref} on ${describePorts(rule)}`,
      enforceable: rule.enforceable,
    }))
}

/**
 * The egress allow rules of a policy, the only destinations a restricted
 * workload reaches, each as one readable line. A deny rule is checked before
 * every allow, so with {@link egressDenyRules} present an entry here is reachable
 * only where no deny matches it.
 */
export function allowedEgressDestinations(
  policy: Pick<EffectivePolicy, 'rules'>
): EgressRuleLine[] {
  return egressRuleLines(policy, 'allow')
}

/**
 * The egress deny rules of a policy. The enforcer evaluates them before any
 * allow, so they block matching connections an allow rule also matches.
 */
export function egressDenyRules(
  policy: Pick<EffectivePolicy, 'rules'>
): EgressRuleLine[] {
  return egressRuleLines(policy, 'deny')
}

/**
 * Whether a policy blocks anything once enforced: a profile other than
 * `open` in either direction, or a deny rule, which an open profile keeps.
 */
export function policyRestrictsSomething(
  policy: Pick<EffectivePolicy, 'profile' | 'rules'>
): boolean {
  return (
    policy.profile.egress !== 'open' ||
    policy.profile.ingress !== 'open' ||
    policy.rules.some((rule) => rule.action === 'deny')
  )
}

/**
 * What to tell the operator about a policy that is stored but not applied:
 * the server's reason, only when the policy restricts something. An open
 * profile with no deny rule has nothing to enforce, so a node that is not
 * enforcing changes nothing for it.
 */
export function unenforcedRestrictionReason(
  policy: Pick<EffectivePolicy, 'profile' | 'enforcement' | 'rules'>
): string | null {
  if (policy.enforcement.configured) return null
  // Not a report: the caller says it could not be checked instead.
  if (enforcementNotChecked(policy.enforcement)) return null
  if (!policyRestrictsSomething(policy)) return null
  return (
    policy.enforcement.reason ??
    'This policy is stored but not enforced where the workload runs.'
  )
}

/**
 * The profile request that changes one direction and keeps the other.
 * The server replaces both fields on every call (an omitted field means the
 * kind's default), so the other direction's override must be sent again.
 */
export function profileUpdate(
  current: ProfileSettings,
  direction: Direction,
  value: Profile | undefined
): SetProfileRequest {
  const kept = (profile: string, source: string): Profile | undefined =>
    source === 'override' && isProfile(profile) ? profile : undefined
  const request: SetProfileRequest = {}
  const egress =
    direction === 'egress' ? value : kept(current.egress, current.egress_source)
  const ingress =
    direction === 'ingress'
      ? value
      : kept(current.ingress, current.ingress_source)
  if (egress !== undefined) request.egress = egress
  if (ingress !== undefined) request.ingress = ingress
  return request
}

export function isProfile(value: string): value is Profile {
  return value === 'open' || value === 'restricted' || value === 'none'
}
