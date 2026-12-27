// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentResponse } from '@/api/client'
import { isLocalOnlyUrl } from '@/lib/reachability'
import { isOnServerComputer } from '@/lib/reach-summary'

/**
 * Resolve the URL a user should be sent to when they click "Visit" for a
 * deployment.
 *
 * A deployment's own `url` is derived from its slug (`{project}-{n}`), so it is
 * ephemeral: it changes on every deploy and points at that specific build. The
 * environment's stable URL comes through `environment.domains`, ordered best
 * first by the backend: active custom domains, then hostnames bound to the
 * environment, then the generated preview URL. `domains[0]` is the link.
 *
 * The current deployment is the one actually served at the environment's stable
 * domain, so surface that; older deployments have no stable domain of their own
 * and fall back to their deployment-specific URL.
 */
export function resolvePrimaryUrl(
  deployment: DeploymentResponse,
  onServer: boolean = isOnServerComputer()
): string | null {
  const envUrl =
    deployment.environment.primary_url ?? deployment.environment.domains?.[0]
  // An address that opens only on the server's computer is no link for a
  // reader who sits at another one.
  const serverOnly = opensOnServerOnly(deployment, onServer)
  // Ordered candidates; the first that resolves to a usable http(s) URL wins.
  // A rejected candidate falls through rather than yielding null, so one bad
  // stored domain cannot suppress an otherwise valid link.
  const candidates = deployment.is_current
    ? [envUrl, deployment.url]
    : [deployment.url, envUrl]

  for (const candidate of candidates) {
    if (!candidate) continue
    if (serverOnly && candidate === envUrl) continue
    const url = normalizeUrl(candidate)
    if (url && (onServer || !isLocalOnlyUrl(url))) return url
  }
  return null
}

/**
 * Resolve the URL for a *project-level* "Visit" affordance.
 *
 * Unlike {@link resolvePrimaryUrl}, this never falls back to a deployment's own
 * slug-derived host. The project header is about the project's live site, not
 * about one build — and the newest deployment is not necessarily the current
 * one: `get_last_deployment` orders by `created_at` with no status filter, so
 * while a deploy is running, or after one fails, `is_current` is false. Falling
 * back to that build's ephemeral host would hand the user a link that was never
 * routed, in exactly the situation this helper exists to avoid.
 */
export function resolveStableUrl(
  deployment: DeploymentResponse
): string | null {
  return resolveStableLink(deployment).url
}

/**
 * Whether the environment's address opens only on the computer Temps runs
 * on while the reader is at another one. The backend says so in
 * `primary_extent`; before it has checked, the name itself does.
 */
export function opensOnServerOnly(
  deployment: DeploymentResponse,
  onServer: boolean = isOnServerComputer()
): boolean {
  if (onServer) return false
  const environment = deployment.environment
  if (environment.primary_extent)
    return environment.primary_extent === 'this_computer'
  const url = environment.primary_url ?? environment.domains?.[0]
  return !!url && isLocalOnlyUrl(url)
}

/** The project-level link, or why there is none to open. */
export interface StableLink {
  url: string | null
  /** Set when the backend knows nobody can reach the environment yet. */
  unavailableReason: string | null
}

/**
 * {@link resolveStableUrl} with its reason. The backend names the primary
 * address (ADR 068 D4) in `primary_url` and leads `domains` with it; when it
 * knows nobody can reach the environment it says why in `no_address_reason`,
 * and the console disables the button with that reason rather than linking
 * to a host that cannot load.
 */
export function resolveStableLink(deployment: DeploymentResponse): StableLink {
  const environment = deployment.environment
  if (environment.no_address_reason) {
    return { url: null, unavailableReason: environment.no_address_reason }
  }
  const candidate = environment.primary_url ?? environment.domains?.[0]
  if (candidate && opensOnServerOnly(deployment)) {
    return {
      url: null,
      unavailableReason: `${displayUrl(candidate)} is not known to open outside the computer Temps runs on.`,
    }
  }
  return {
    url: candidate ? normalizeUrl(candidate) : null,
    unavailableReason: null,
  }
}

/**
 * Accept both bare hostnames and absolute URLs from the API, and resolve to an
 * `http:`/`https:` URL or nothing.
 *
 * The result is rendered as a user-followable link, so the scheme is checked by
 * parsing rather than by prefix. A `startsWith('http')` test would pass
 * `httpfoo://evil.com` through verbatim, and would prepend `https://` to a
 * protocol-relative `//evil.com` — which the URL parser then reads as origin
 * `evil.com`. Environment domains are partly user-supplied (custom domains), so
 * this must not rely on the server having sanitized them.
 */
export function normalizeUrl(value: string): string | null {
  // The `//` is required: without it a bare `app.example.com:8080` is read as
  // scheme `app.example.com:` and rejected, dropping a legitimate host:port.
  const hasScheme = /^[a-z][a-z0-9+.-]*:\/\//i.test(value)
  // A schemeless value must be a bare hostname. Leading `/` or `\` is
  // protocol-relative or a path, and for special schemes the URL parser treats
  // `\` as `/` and ignores any number of them — so `//evil.com`, `\\evil.com`
  // and `/\evil.com` would all resolve to origin `evil.com` once prefixed.
  //
  // C0 controls are stripped before the test because the URL parser removes
  // tab/LF/CR from anywhere in the input *after* this point, so `"\t//evil.com"`
  // would otherwise slip past a raw prefix check and still parse as `//evil.com`.
  // This is tidiness rather than a boundary — the scheme check below is what
  // actually constrains the result, and a bare `evil.com` is accepted by design
  // (custom domains are user-supplied hostnames).
  let prefixEnd = 0
  while (prefixEnd < value.length && value.charCodeAt(prefixEnd) <= 0x20) {
    prefixEnd += 1
  }
  if (!hasScheme && /^[/\\]/.test(value.slice(prefixEnd))) return null
  const candidate = hasScheme ? value : `https://${value}`
  try {
    const { protocol } = new URL(candidate)
    // Parse to validate, but return the candidate verbatim — `URL.toString()`
    // re-serializes (appending a trailing slash to a bare origin), which would
    // change the URL we display and link to.
    return protocol === 'http:' || protocol === 'https:' ? candidate : null
  } catch {
    return null
  }
}

/**
 * Compact form of a URL for display: drops the `http(s)://` scheme and a
 * trailing slash. A non-default port stays, because the host is not reachable
 * without it. Always link to the full URL; this is for the visible label only.
 */
export function displayUrl(url: string): string {
  return url.replace(/^https?:\/\//i, '').replace(/\/$/, '')
}

/** One link of a deployment, as its page lists them. */
export interface UrlEntry {
  url: string
  display: string
  kind: 'primary' | 'preview' | 'service'
  /** Compose service and port, for `service` entries. */
  service?: { name: string; port: number }
}

/** Every link of a deployment that opens for this reader, `primaryUrl` first. */
export function buildUrlEntries(
  deployment: DeploymentResponse,
  primaryUrl: string | null,
  onServer: boolean = isOnServerComputer()
): UrlEntry[] {
  const entries: UrlEntry[] = []
  const seen = new Set<string>()
  // An address that opens only on the server's own computer is no link here
  // unless the reader sits at it. The name says so for some; for the
  // environment's own address, which may be any name, the backend does.
  const environment = deployment.environment
  const environmentUrl = environment.primary_url ?? environment.domains?.[0]
  const serverOnlyHost =
    environmentUrl && opensOnServerOnly(deployment, onServer)
      ? displayUrl(environmentUrl)
      : null
  const opensHere = (url: string) =>
    onServer || (!isLocalOnlyUrl(url) && displayUrl(url) !== serverOnlyHost)
  if (primaryUrl) {
    entries.push({
      url: primaryUrl,
      display: displayUrl(primaryUrl),
      kind: 'primary',
    })
    seen.add(primaryUrl)
  }
  deployment.environment.domains?.forEach((domain) => {
    // Same scheme validation as the primary URL. These entries are rendered as
    // links too, and custom domains reach this array as raw user-supplied
    // strings, so the weaker `startsWith('http')` test used to let
    // `httpfoo://` and `//evil.com` through to an href.
    const url = normalizeUrl(domain)
    if (!url || seen.has(url) || !opensHere(url)) return
    seen.add(url)
    entries.push({ url, display: displayUrl(domain), kind: 'preview' })
  })
  // Public Docker Compose service ports. The first one is normally served at
  // the environment URL itself (already listed above); every other public port
  // has its own hostname and is only reachable through these links.
  deployment.environment.service_urls?.forEach((route) => {
    const url = normalizeUrl(route.url)
    if (!url || !opensHere(url)) return
    if (seen.has(url)) {
      // Name the service behind an already-listed URL (normally the primary).
      const existing = entries.find((entry) => entry.url === url)
      if (existing && !existing.service) {
        existing.service = { name: route.service, port: route.port }
      }
      return
    }
    seen.add(url)
    entries.push({
      url,
      display: displayUrl(route.url),
      kind: 'service',
      service: { name: route.service, port: route.port },
    })
  })
  return entries
}
