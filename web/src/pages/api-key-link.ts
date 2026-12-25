// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Links that prefill the "Create API key" page, so docs, the CLI and other
 * pages can open it with a configuration ready to review:
 *
 *   /settings/keys/new?name=ci-runner&expires_in=30d&scope=project:7
 *     &access=custom&permissions=projects:read,deployments:read
 *     &networks=203.0.113.0/24,2001:db8::/32
 *
 * A link only prefills the form. It never creates a key: the user still
 * presses Create. Every value is checked against the server's permission
 * catalogue and the signed-in user's own permissions, and whatever is dropped
 * is reported back so a crafted link cannot grant more than the user sees.
 */

import { canGrantPermission, canGrantRole } from './api-key-ceiling'
import { isNetwork, MAX_ALLOWED_NETWORKS } from './api-key-networks'

/** How long a new key lasts. API keys always expire, so there is no "never". */
export const API_KEY_EXPIRY_PRESETS = ['1d', '7d', '30d', '90d', '1y'] as const
export type ApiKeyExpiryPreset = (typeof API_KEY_EXPIRY_PRESETS)[number]
/** What the server gives a key created without an expiry (ADR-137). */
export const DEFAULT_API_KEY_EXPIRY: ApiKeyExpiryPreset = '90d'

export const API_KEY_EXPIRY_LABELS: Record<ApiKeyExpiryPreset, string> = {
  '1d': '1 day',
  '7d': '7 days',
  '30d': '30 days',
  '90d': '90 days',
  '1y': '1 year',
}

/** The most days each preset can come to (a year may be a leap year). */
export const API_KEY_EXPIRY_DAYS: Record<ApiKeyExpiryPreset, number> = {
  '1d': 1,
  '7d': 7,
  '30d': 30,
  '90d': 90,
  '1y': 366,
}

/** A longer query string is ignored as a whole rather than parsed. */
export const MAX_LINK_QUERY_LENGTH = 8192
/** The server's limit on a key name, in characters. */
export const MAX_API_KEY_NAME_LENGTH = 255
/** Longer than any real permission name; longer entries are reported cut. */
const MAX_PERMISSION_NAME_LENGTH = 100
/** At most this many entries of a `permissions=` list are looked at. */
const MAX_LINK_PERMISSIONS = 500
/** The largest id Postgres `integer` holds. */
const MAX_ID = 2_147_483_647

/** `access=full` asks for the role with every permission. */
export const FULL_ACCESS_ROLE = 'admin'
/** Roles that can administer the instance: always called out before Create. */
const HIGH_RISK_ROLES = new Set(['admin', 'platform_admin'])

export type ApiKeyLinkScope =
  | { kind: 'account' }
  | { kind: 'project'; projectId: number; environmentId: number | null }

export type ApiKeyLinkAccess =
  { kind: 'role'; role: string } | { kind: 'custom' }

export interface ApiKeyLinkCatalog {
  permissions: readonly { name: string }[]
  roles: readonly { name: string; permissions: string[] }[]
}

/** What a link asked for that the form did not take, to show the user. */
export interface ApiKeyLinkIgnored {
  /** The query string was too long and nothing in it was used. */
  tooLong: boolean
  /** The query string had broken percent-encoding and nothing in it was used. */
  malformed: boolean
  /** Not a permission the server knows. Shown cut to a safe length. */
  unknownPermissions: string[]
  /** A real permission the signed-in user does not hold, so cannot grant. */
  notHeldPermissions: string[]
  /** `permissions=` given together with a role, which carries its own. */
  permissionsWithRole: boolean
  /** A role the user cannot grant, or one that does not exist. */
  role: string | null
  /** Parameters whose value was not one the page accepts. */
  invalid: { param: string; reason: string }[]
  /** The name was longer than the server accepts and was cut. */
  nameCut: boolean
}

export interface ApiKeyLinkPrefill {
  /** Whether the link carried any configuration at all. */
  fromLink: boolean
  name: string
  expiresIn: ApiKeyExpiryPreset | null
  scope: ApiKeyLinkScope | null
  access: ApiKeyLinkAccess | null
  permissions: string[]
  /** Source networks the key may be used from: a link can only narrow. */
  networks: string[]
  ignored: ApiKeyLinkIgnored
}

const CONFIG_PARAMS = [
  'name',
  'expires_in',
  'scope',
  'environment',
  'access',
  'role',
  'permissions',
  'networks',
]

function emptyIgnored(): ApiKeyLinkIgnored {
  return {
    tooLong: false,
    malformed: false,
    unknownPermissions: [],
    notHeldPermissions: [],
    permissionsWithRole: false,
    role: null,
    invalid: [],
    nameCut: false,
  }
}

export function emptyPrefill(): ApiKeyLinkPrefill {
  return {
    fromLink: false,
    name: '',
    expiresIn: null,
    scope: null,
    access: null,
    permissions: [],
    networks: [],
    ignored: emptyIgnored(),
  }
}

/** Cuts text to `max` characters (not UTF-16 units), marking a cut with "…". */
export function cutText(value: string, max: number): string {
  const chars = Array.from(value)
  return chars.length <= max ? value : `${chars.slice(0, max).join('')}…`
}

/** Drops control and invisible formatting characters from untrusted text. */
function stripControl(value: string): string {
  return value.replace(/[\p{Cc}\p{Cf}]/gu, '')
}

function parseId(raw: string): number | null {
  if (!/^\d{1,10}$/.test(raw)) return null
  const id = Number(raw)
  return id >= 1 && id <= MAX_ID ? id : null
}

function parseScope(
  raw: string,
  environment: string | null,
  ignored: ApiKeyLinkIgnored
): ApiKeyLinkScope | null {
  if (raw === 'account') {
    if (environment !== null)
      ignored.invalid.push({
        param: 'environment',
        reason: 'only applies to a project scope',
      })
    return { kind: 'account' }
  }
  const match = /^project:(\d{1,10})$/.exec(raw)
  const projectId = match ? parseId(match[1]) : null
  if (projectId === null) {
    ignored.invalid.push({
      param: 'scope',
      reason: 'use "account" or "project:<id>"',
    })
    return null
  }
  let environmentId: number | null = null
  if (environment !== null) {
    environmentId = parseId(environment)
    if (environmentId === null)
      ignored.invalid.push({
        param: 'environment',
        reason: 'use a numeric environment id',
      })
  }
  return { kind: 'project', projectId, environmentId }
}

/**
 * Reads a link's query string into a form prefill, keeping only values the
 * page accepts and that the signed-in user may grant (`ceiling`, from
 * `permissionCeiling`; `undefined` when unknown, in which case the server
 * remains the judge). Never throws: anything malformed is reported in
 * `ignored` and the rest of the form stays at its defaults.
 */
export function parseApiKeyLink(
  search: string,
  catalog: ApiKeyLinkCatalog,
  ceiling: ReadonlySet<string> | undefined
): ApiKeyLinkPrefill {
  const prefill = emptyPrefill()
  if (search.length > MAX_LINK_QUERY_LENGTH) {
    prefill.fromLink = true
    prefill.ignored.tooLong = true
    return prefill
  }
  // URLSearchParams decodes a broken `%` escape leniently instead of
  // failing, so check every component first: a link that is partly garbled
  // is not trusted for any of its fields.
  if (!isWellEncoded(search)) {
    prefill.fromLink = true
    prefill.ignored.malformed = true
    return prefill
  }
  const params = new URLSearchParams(search)
  prefill.fromLink = CONFIG_PARAMS.some((param) => params.has(param))
  const ignored = prefill.ignored

  const rawName = params.get('name')
  if (rawName !== null) {
    const name = stripControl(rawName).trim()
    const chars = Array.from(name)
    prefill.name =
      chars.length > MAX_API_KEY_NAME_LENGTH
        ? chars.slice(0, MAX_API_KEY_NAME_LENGTH).join('')
        : name
    ignored.nameCut = chars.length > MAX_API_KEY_NAME_LENGTH
  }

  const expiresIn = params.get('expires_in')
  if (expiresIn !== null) {
    if ((API_KEY_EXPIRY_PRESETS as readonly string[]).includes(expiresIn)) {
      prefill.expiresIn = expiresIn as ApiKeyExpiryPreset
    } else {
      ignored.invalid.push({
        param: 'expires_in',
        reason:
          expiresIn === 'never'
            ? 'API keys always expire'
            : `use one of ${API_KEY_EXPIRY_PRESETS.join(', ')}`,
      })
    }
  }

  const scope = params.get('scope')
  if (scope !== null) {
    prefill.scope = parseScope(scope, params.get('environment'), ignored)
  } else if (params.has('environment')) {
    ignored.invalid.push({
      param: 'environment',
      reason: 'only applies to a project scope',
    })
  }

  // `role=` is the older name for `access=<role>` and still works.
  const access = params.get('access') ?? params.get('role')
  if (access !== null) {
    if (access === 'custom') {
      prefill.access = { kind: 'custom' }
    } else {
      const roleName = access === 'full' ? FULL_ACCESS_ROLE : access
      const role = catalog.roles.find((r) => r.name === roleName)
      if (role && canGrantRole(role, ceiling)) {
        prefill.access = { kind: 'role', role: role.name }
      } else {
        ignored.role = cutText(stripControl(access), 40)
      }
    }
  }

  const rawPermissions = params.getAll('permissions')
  if (rawPermissions.length > 0) {
    if (prefill.access?.kind === 'role') {
      ignored.permissionsWithRole = true
    } else {
      const known = new Set(catalog.permissions.map((p) => p.name))
      const seen = new Set<string>()
      const entries = rawPermissions
        .join(',')
        .split(',')
        .map((entry) => stripControl(entry).trim())
        .filter((entry) => entry !== '')
        .slice(0, MAX_LINK_PERMISSIONS)
      for (const entry of entries) {
        if (seen.has(entry)) continue
        seen.add(entry)
        if (entry.length > MAX_PERMISSION_NAME_LENGTH || !known.has(entry)) {
          ignored.unknownPermissions.push(cutText(entry, 60))
        } else if (!canGrantPermission(entry, ceiling)) {
          ignored.notHeldPermissions.push(entry)
        } else {
          prefill.permissions.push(entry)
        }
      }
      if (prefill.access === null) prefill.access = { kind: 'custom' }
    }
  }

  const rawNetworks = params.getAll('networks')
  if (rawNetworks.length > 0) {
    const entries = [
      ...new Set(
        rawNetworks
          .join(',')
          .split(/[\s,]+/)
          .map((entry) => stripControl(entry).trim())
          .filter((entry) => entry !== '')
      ),
    ]
    // Kept even when not all are valid: dropping the list would leave a
    // key that works from anywhere. The form shows the field's error and
    // blocks Create until the user fixes the entries or clears the field.
    prefill.networks = entries
    const invalid = entries.filter((entry) => !isNetwork(entry))
    if (invalid.length > 0) {
      ignored.invalid.push({
        param: 'networks',
        reason: `not an IP address or CIDR: ${invalid
          .slice(0, 3)
          .map((entry) => cutText(entry, 50))
          .join(', ')}; fix or clear Allowed networks to create the key`,
      })
    } else if (entries.length > MAX_ALLOWED_NETWORKS) {
      ignored.invalid.push({
        param: 'networks',
        reason: `a key lists at most ${MAX_ALLOWED_NETWORKS} networks; fix or clear Allowed networks to create the key`,
      })
    }
  }

  return prefill
}

/**
 * Whether every key and value of a query string is valid percent-encoding
 * of UTF-8 (`%ZZ`, a cut-off `%E0%A4%A` and `%FF` are not).
 */
function isWellEncoded(search: string): boolean {
  const query = search.startsWith('?') ? search.slice(1) : search
  for (const pair of query.split('&')) {
    for (const part of pair.split('=')) {
      try {
        decodeURIComponent(part.replace(/\+/g, ' '))
      } catch {
        return false
      }
    }
  }
  return true
}

/** Whether a link dropped anything the user should know about. */
export function hasIgnored(ignored: ApiKeyLinkIgnored): boolean {
  return (
    ignored.tooLong ||
    ignored.malformed ||
    ignored.nameCut ||
    ignored.permissionsWithRole ||
    ignored.role !== null ||
    ignored.unknownPermissions.length > 0 ||
    ignored.notHeldPermissions.length > 0 ||
    ignored.invalid.length > 0
  )
}

export interface ApiKeyLinkConfig {
  name: string
  expiresIn: ApiKeyExpiryPreset | null
  scope: ApiKeyLinkScope
  access: ApiKeyLinkAccess | null
  permissions: readonly string[]
  /** Allowed source networks; a link that drops them would widen the key. */
  networks: readonly string[]
}

/** Permission names are `domain:action`; keep the colon readable in links. */
function encodeValue(value: string): string {
  return encodeURIComponent(value).replace(/%3A/gi, ':')
}

/**
 * The query string that reopens the form with `config`, without a leading
 * `?`. The name is left out when empty; permissions are one comma-separated
 * `permissions=` value and only for custom access.
 */
export function buildApiKeyLinkQuery(config: ApiKeyLinkConfig): string {
  const parts: string[] = []
  const name = config.name.trim()
  if (name) parts.push(`name=${encodeValue(name)}`)
  if (config.expiresIn) parts.push(`expires_in=${config.expiresIn}`)
  if (config.scope.kind === 'account') {
    parts.push('scope=account')
  } else {
    parts.push(`scope=project:${config.scope.projectId}`)
    if (config.scope.environmentId !== null)
      parts.push(`environment=${config.scope.environmentId}`)
  }
  if (config.access?.kind === 'role') {
    parts.push(
      `access=${config.access.role === FULL_ACCESS_ROLE ? 'full' : encodeValue(config.access.role)}`
    )
  } else if (config.access?.kind === 'custom') {
    parts.push('access=custom')
    if (config.permissions.length > 0)
      parts.push(
        `permissions=${[...config.permissions].sort().map(encodeValue).join(',')}`
      )
  }
  if (config.networks.length > 0)
    parts.push(`networks=${config.networks.map(encodeValue).join(',')}`)
  return parts.join('&')
}

/** Anything beyond reading: write, create, delete, execute, connect and the like. */
export function isHighRiskPermission(permission: string): boolean {
  const action = permission.split(':').pop() ?? ''
  return action !== 'read'
}

/**
 * What a configuration grants beyond read access, to name before Create: the
 * role itself when it administers the instance, and every non-read permission.
 */
export function highRiskGrants(
  access: ApiKeyLinkAccess | null,
  permissions: readonly string[]
): { role: string | null; permissions: string[] } {
  const role =
    access?.kind === 'role' && HIGH_RISK_ROLES.has(access.role)
      ? access.role
      : null
  return {
    role,
    permissions: [...new Set(permissions)].filter(isHighRiskPermission).sort(),
  }
}

/** When a key created now with `preset` expires. */
export function expiryFromPreset(
  preset: ApiKeyExpiryPreset,
  now: Date = new Date()
): string {
  const at = new Date(now.getTime())
  switch (preset) {
    case '1d':
      at.setUTCDate(at.getUTCDate() + 1)
      break
    case '7d':
      at.setUTCDate(at.getUTCDate() + 7)
      break
    case '30d':
      at.setUTCDate(at.getUTCDate() + 30)
      break
    case '90d':
      at.setUTCDate(at.getUTCDate() + 90)
      break
    case '1y':
      at.setUTCFullYear(at.getUTCFullYear() + 1)
      break
  }
  return at.toISOString()
}
