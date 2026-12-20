// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Security headers and rate limiting of a service or an environment
 * (`deployment_config.security`), between the API shape and the forms.
 *
 * Each feature has its own `enabled`. `security.enabled` is the older switch
 * both shared; it still answers for a feature whose own is not set, so these
 * functions read it the way the proxy does and never write it.
 */
import type { SecurityConfig, SecurityHeadersConfig } from '@/api/client'

/** 'inherit' is "not set": the level above decides. */
export type FeatureSwitch = 'inherit' | 'on' | 'off'

/**
 * States of an environment's rate limiting that no switch position says, so
 * none is shown as chosen:
 * - 'instance' is what the older shared `false` leaves: not the service's
 *   limits, but still the instance's, whatever the service chooses.
 * - 'custom' is limits stored with no switch: the service's choice decides
 *   whether they apply, and while it is on they replace the service's.
 */
export type RateLimitState = FeatureSwitch | 'instance' | 'custom'

/** Whether a state is one of the switch positions. */
export const isFeatureSwitch = (
  state: RateLimitState
): state is FeatureSwitch => state !== 'instance' && state !== 'custom'

/** Which level a `security` is saved for. */
export type SecurityLevel = 'service' | 'environment'

export interface SecurityFormValues {
  headers: {
    state: FeatureSwitch
    /** '' is "Inherit from global". */
    preset: string
    contentSecurityPolicy: string
    xFrameOptions: string
    strictTransportSecurity: string
    referrerPolicy: string
  }
  rateLimiting: {
    state: RateLimitState
    maxRequestsPerMinute?: number
    maxRequestsPerHour?: number
    whitelistIps: string[]
    blacklistIps: string[]
  }
}

const OWN_HEADERS = [
  'contentSecurityPolicy',
  'xFrameOptions',
  'strictTransportSecurity',
  'referrerPolicy',
] as const

const fromFlag = (enabled: boolean): FeatureSwitch => (enabled ? 'on' : 'off')

function headersState(security: SecurityConfig): FeatureSwitch {
  const headers = security.headers
  if (headers?.preset?.toLowerCase() === 'disabled') return 'off'
  if (headers?.enabled != null) return fromFlag(headers.enabled)
  if (security.enabled === false) return 'off'
  if (!headers) return 'inherit'
  // Saved as "Inherit from global" before headers had their own switch. The
  // proxy adds none for it, so it must not read as on.
  const unset =
    headers.preset == null && OWN_HEADERS.every((key) => headers[key] == null)
  return unset ? 'off' : 'on'
}

/** Whether a `rateLimiting` holds a limit or a list of its own. */
const holdsLimits = (rateLimiting: SecurityConfig['rateLimiting']) =>
  rateLimiting != null &&
  (rateLimiting.maxRequestsPerMinute != null ||
    rateLimiting.maxRequestsPerHour != null ||
    (rateLimiting.whitelistIps?.length ?? 0) > 0 ||
    (rateLimiting.blacklistIps?.length ?? 0) > 0)

function rateLimitState(
  security: SecurityConfig,
  parent: SecurityConfig | null | undefined,
  level: SecurityLevel
): RateLimitState {
  const own = security.rateLimiting?.enabled
  if (own != null) return fromFlag(own)
  if (security.enabled === true) {
    return security.rateLimiting || parent?.rateLimiting ? 'on' : 'inherit'
  }
  // A service's shared `false` withheld only its own limits, which is what
  // inheriting from the instance does.
  if (level === 'service') return 'inherit'
  // An environment's withholds the service's limits whatever the service
  // chooses later, even where it chooses nothing now: the instance's apply.
  if (security.enabled === false) return 'instance'
  // Limits stored with no switch replace the service's while it limits.
  return holdsLimits(security.rateLimiting) ? 'custom' : 'inherit'
}

/**
 * The form values for a stored configuration at `level`. `parent` is the
 * service's, for an environment.
 */
export function securityToForm(
  stored: SecurityConfig | null | undefined,
  level: SecurityLevel,
  parent?: SecurityConfig | null
): SecurityFormValues {
  const security = stored ?? {}
  const headers = security.headers
  const ownHeaders = OWN_HEADERS.some((key) => headers?.[key])
  const preset = headers?.preset?.toLowerCase() ?? ''
  return {
    headers: {
      state: headersState(security),
      // Headers of its own replace the preset, whatever its name.
      preset: ownHeaders ? 'custom' : preset === 'disabled' ? '' : preset,
      contentSecurityPolicy: headers?.contentSecurityPolicy ?? '',
      xFrameOptions: headers?.xFrameOptions ?? '',
      strictTransportSecurity: headers?.strictTransportSecurity ?? '',
      referrerPolicy: headers?.referrerPolicy ?? '',
    },
    rateLimiting: {
      state: rateLimitState(security, parent, level),
      maxRequestsPerMinute:
        security.rateLimiting?.maxRequestsPerMinute ?? undefined,
      maxRequestsPerHour:
        security.rateLimiting?.maxRequestsPerHour ?? undefined,
      whitelistIps: security.rateLimiting?.whitelistIps ?? [],
      blacklistIps: security.rateLimiting?.blacklistIps ?? [],
    },
  }
}

/** What to store for the headers, or undefined to store nothing. */
function headersConfig({
  state,
  preset,
  ...own
}: SecurityFormValues['headers']): SecurityHeadersConfig | undefined {
  if (state === 'inherit') return undefined
  const config: SecurityHeadersConfig = { enabled: state === 'on' }
  if (preset) config.preset = preset
  if (preset === 'custom') {
    for (const key of OWN_HEADERS) {
      if (own[key]) config[key] = own[key]
    }
  }
  return config
}

/** A number input left empty holds NaN. */
const limit = (value: number | undefined) =>
  Number.isFinite(value) ? value : undefined

function rateLimitConfig({
  state,
  ...limits
}: SecurityFormValues['rateLimiting']): SecurityConfig['rateLimiting'] {
  if (state === 'inherit' || state === 'instance') return undefined
  return {
    // Limits stored with no switch keep following the service's.
    enabled: state === 'custom' ? undefined : state === 'on',
    maxRequestsPerMinute: limit(limits.maxRequestsPerMinute),
    maxRequestsPerHour: limit(limits.maxRequestsPerHour),
    whitelistIps: limits.whitelistIps,
    blacklistIps: limits.blacklistIps,
  }
}

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b)

/**
 * A draft whose untouched feature follows what is stored now. `started` is
 * what the draft was made from and `current` the stored configuration read
 * against the service's current settings: a feature the draft left as it
 * started takes its current state, so a change of the service's settings
 * meanwhile is neither saved as an edit nor hidden from the checks before
 * saving.
 */
export function rebaseSecurityDraft(
  draft: SecurityFormValues,
  started: SecurityFormValues,
  current: SecurityFormValues
): SecurityFormValues {
  return {
    headers: same(draft.headers, started.headers)
      ? current.headers
      : draft.headers,
    rateLimiting: same(draft.rateLimiting, started.rateLimiting)
      ? current.rateLimiting
      : draft.rateLimiting,
  }
}

/**
 * An ISO 8601 timestamp as [milliseconds since the epoch for its whole
 * seconds, nanoseconds], so fractions finer than a millisecond still order it.
 * NaN when it cannot be read.
 */
function instant(timestamp: string): [number, number] {
  const match = /^(.*T\d{2}:\d{2}:\d{2})(?:\.(\d+))?(.*)$/.exec(timestamp)
  if (!match) return [NaN, 0]
  const [, whole, fraction = '', zone] = match
  return [Date.parse(whole + zone), Number(fraction.slice(0, 9).padEnd(9, '0'))]
}

/** Whether `a` is not after `b`; false when either cannot be read. */
function notAfter(a: string, b: string): boolean {
  const [aSeconds, aNanos] = instant(a)
  const [bSeconds, bNanos] = instant(b)
  return aSeconds < bSeconds || (aSeconds === bSeconds && aNanos <= bNanos)
}

/**
 * What the server holds: the last save's answer, until a newer snapshot of the
 * same record arrives. A refetch that started while the save was on its way
 * can bring an older one, so snapshots are ordered by `updated_at`, at its full
 * precision, not by being a new object.
 */
export function latestStored<T extends { id: number; updated_at: string }>(
  snapshot: T,
  saved: { over: T; updated: T } | undefined
): T {
  if (!saved || saved.updated.id !== snapshot.id) return snapshot
  if (saved.over === snapshot) return saved.updated
  return notAfter(snapshot.updated_at, saved.updated.updated_at)
    ? saved.updated
    : snapshot
}

/**
 * Whether saving needs a choice for rate limiting first. Headers can only go
 * back to inheriting once the older shared switch is gone, and nothing else
 * can store the 'instance' state it stands for.
 */
export const needsRateLimitChoice = (form: SecurityFormValues) =>
  form.headers.state === 'inherit' && form.rateLimiting.state === 'instance'

/**
 * Whether going back to "not set" drops the older shared switch at `level`.
 *
 * A shared `false` has to go: it turns a level's headers off even with none
 * stored. A service's shared `true` stays. Nothing of the service's needs it
 * gone, since a feature it does not store inherits either way, but its
 * environments may: the proxy merges it into theirs, and it is what still
 * switches on limits an environment stored before the switches were split.
 * An environment's `true` goes, because it would switch the service's limits
 * back on where the environment now inherits the service's choice.
 */
const dropsSharedSwitch = (shared: boolean, level: SecurityLevel) =>
  !shared || level === 'environment'

/**
 * The `security` to save, or undefined when the form changed neither feature,
 * so saving another setting leaves both alone. `baseline` is what the form
 * started from and `stored` what the server holds. A feature that was not
 * changed keeps its stored configuration as it is.
 */
export function securityToPayload(
  stored: SecurityConfig | null | undefined,
  baseline: SecurityFormValues,
  form: SecurityFormValues,
  level: SecurityLevel
): SecurityConfig | undefined {
  const headers = headersConfig(form.headers)
  const rateLimiting = rateLimitConfig(form.rateLimiting)
  const headersChanged = !same(headers, headersConfig(baseline.headers))
  const rateLimitChanged =
    form.rateLimiting.state !== baseline.rateLimiting.state ||
    !same(rateLimiting, rateLimitConfig(baseline.rateLimiting))
  if (!headersChanged && !rateLimitChanged) return undefined

  const next: SecurityConfig = { ...stored }
  if (headersChanged) next.headers = headers
  if (rateLimitChanged) next.rateLimiting = rateLimiting

  // Storing nothing means "inherit" only once the older shared switch is gone.
  // The other feature may still be reading it, so write down what it said.
  const inherits =
    (headersChanged && !headers) || (rateLimitChanged && !rateLimiting)
  if (
    inherits &&
    next.enabled != null &&
    dropsSharedSwitch(next.enabled, level) &&
    !needsRateLimitChoice(form)
  ) {
    delete next.enabled
    if (
      !headersChanged &&
      next.headers?.enabled == null &&
      baseline.headers.state !== 'inherit'
    ) {
      next.headers = {
        ...next.headers,
        enabled: baseline.headers.state === 'on',
      }
    }
    if (
      !rateLimitChanged &&
      next.rateLimiting?.enabled == null &&
      isFeatureSwitch(baseline.rateLimiting.state) &&
      baseline.rateLimiting.state !== 'inherit'
    ) {
      next.rateLimiting = {
        ...next.rateLimiting,
        enabled: baseline.rateLimiting.state === 'on',
      }
    }
  }
  return next
}
