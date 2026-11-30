// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { WorkerOs } from './worker-join-script'

export interface WorkerIngressState {
  status: string
  last_heartbeat?: string | null
  public_ingress_enabled: boolean
  public_ingress_running?: boolean | null
  public_ingress_last_error?: string | null
  public_ingress_certificate_count?: number | null
  public_ingress_route_count?: number | null
  public_ingress_unsupported_route_count?: number | null
  /** The lease the node is granted with its snapshots, in seconds. */
  public_ingress_effective_lease_secs?: number
}

/** How old a heartbeat may be before the worker counts as unreachable. */
const HEARTBEAT_STALE_MS = 90_000

/** The prefix of the agent's own line while it serves a stale snapshot. */
const AGENT_STALE_PREFIX = 'serving last snapshot from '

/** Seconds precision, as the agent writes it: `2026-11-01T00:00:00Z`. */
function instant(ms: number): string {
  return new Date(ms).toISOString().replace(/\.\d{3}Z$/, 'Z')
}

/** Whether `line` is the agent's report of serving a stale snapshot. */
export function isStaleSnapshotReport(line?: string | null): boolean {
  return !!line?.startsWith(AGENT_STALE_PREFIX)
}

/**
 * What a worker that takes public traffic is serving while it cannot reach
 * the control plane (ADR-080 D7, ADR-119 D4), or null when it is not in
 * that state. The agent reports it once its snapshot is older than one sync
 * interval; that reaches us only with a heartbeat that gets through. With
 * none, the same line is said from here: the last heartbeat, and the lease
 * it was granted, counted from it.
 */
export function staleSnapshotLine(
  node: WorkerIngressState,
  now = Date.now()
): string | null {
  if (!node.public_ingress_enabled) return null
  const heartbeat = node.last_heartbeat ? Date.parse(node.last_heartbeat) : NaN
  const silent =
    node.status === 'offline' ||
    !Number.isFinite(heartbeat) ||
    now - heartbeat > HEARTBEAT_STALE_MS
  if (isStaleSnapshotReport(node.public_ingress_last_error)) {
    // The agent's own times are exact. Silent since, it is still the best
    // account of what the worker serves.
    return node.public_ingress_last_error ?? null
  }
  // Only a worker last seen serving can be serving now.
  if (!silent || !Number.isFinite(heartbeat) || !node.public_ingress_running)
    return null
  const lease = node.public_ingress_effective_lease_secs
  if (!lease) return null
  const ends = heartbeat + lease * 1000
  if (now >= ends) {
    return `No heartbeat since ${instant(heartbeat)}, and its lease ended at ${instant(ends)}: it no longer serves public traffic until it reconnects.`
  }
  return `${AGENT_STALE_PREFIX}${instant(heartbeat)}; control plane unreachable. If the worker is still up, it keeps serving until ${instant(ends)} unless it reconnects first.`
}

export function workerIngressStatus(
  node: WorkerIngressState,
  now = Date.now()
) {
  if (!node.public_ingress_enabled) {
    return {
      label: 'Disabled',
      description:
        'Enable public ingress to receive application traffic on this worker.',
    }
  }
  // Ahead of every healthy-looking state: what the worker serves is not
  // what the control plane holds now.
  const stale = staleSnapshotLine(node, now)
  if (stale) {
    return { label: 'Serving last snapshot', description: stale }
  }
  const heartbeat = node.last_heartbeat ? Date.parse(node.last_heartbeat) : NaN
  if (
    node.status === 'offline' ||
    !Number.isFinite(heartbeat) ||
    now - heartbeat > HEARTBEAT_STALE_MS
  ) {
    return {
      label: 'Unconfirmed',
      description:
        'No recent worker heartbeat. Check worker connectivity before pointing DNS here.',
    }
  }
  if (node.public_ingress_last_error) {
    return {
      label: 'Needs attention',
      description: node.public_ingress_last_error,
    }
  }
  if (node.public_ingress_running == null) {
    return {
      label: 'Waiting for worker',
      description:
        'This worker has not reported ingress support yet. Choose where it listens below; a worker on an older Temps needs an upgrade first.',
    }
  }
  if (!node.public_ingress_running) {
    return {
      label: 'Starting',
      description:
        'Waiting for the worker to start its public listeners and apply configuration.',
    }
  }
  if (node.public_ingress_route_count === 0) {
    return {
      label: 'No public routes',
      description:
        'The listeners are running, but no supported application routes have synchronized. Check your deployment and domain before changing DNS.',
    }
  }
  if (!node.public_ingress_certificate_count) {
    return {
      label: 'Waiting for certificates',
      description:
        'Public listeners are running. Configure a domain and certificate before sending HTTPS traffic.',
    }
  }
  if ((node.public_ingress_unsupported_route_count ?? 0) > 0) {
    return {
      label: 'Some routes unavailable',
      description:
        'The worker has public listeners, but some application routes require features it cannot serve. Review the exclusions below before changing DNS.',
    }
  }
  return {
    label: 'Listeners running',
    description:
      'The worker reports public listeners and certificates. Verify your domain from outside the cluster before switching production traffic.',
  }
}

export type AddressScope = 'public' | 'private' | 'cgnat' | 'local'

/** Who can reach an address; mirrors `temps_core::worker_ingress::address_scope`. */
export function addressScope(address: string): AddressScope | undefined {
  const v4 = address
    .trim()
    .match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/)
  if (v4) {
    const [a, b, c] = v4.slice(1, 4).map(Number)
    if (v4.slice(1).some((part) => Number(part) > 255)) return undefined
    if (
      a === 0 ||
      a === 127 ||
      (a === 169 && b === 254) ||
      a >= 224 ||
      (a === 192 && b === 0 && c === 2) ||
      (a === 198 && b === 51 && c === 100) ||
      (a === 203 && b === 0 && c === 113)
    )
      return 'local'
    if (a === 100 && b >= 64 && b < 128) return 'cgnat'
    if (
      a === 10 ||
      (a === 172 && b >= 16 && b < 32) ||
      (a === 192 && b === 168)
    )
      return 'private'
    return 'public'
  }
  if (!address.includes(':')) return undefined
  const lower = address.trim().toLowerCase()
  if (lower === '::1' || lower === '::' || lower.startsWith('ff'))
    return 'local'
  if (/^fe[89ab]/.test(lower) || lower.startsWith('2001:db8')) return 'local'
  if (/^f[cd]/.test(lower)) return 'private'
  return 'public'
}

export function scopeLabel(scope: AddressScope): string {
  switch (scope) {
    case 'public':
      return 'public'
    case 'private':
      return 'private (behind NAT)'
    case 'cgnat':
      return 'carrier-grade NAT'
    case 'local':
      return 'local only'
  }
}

/**
 * What a new worker allows, chosen in Add worker and passed to `temps join`.
 * Only the worker can change it afterwards (`temps agent ingress`).
 */
export type JoinIngressChoice = 'off' | 'delegated' | 'fixed' | 'private'

export function joinIngressFlag(choice: JoinIngressChoice): string {
  if (choice === 'off') return ''
  // Private mode serves only the tailnet (ADR 064 D5); the listen address
  // is the worker's `tailscale0` one.
  if (choice === 'private') return ' --ingress private --listen tailscale'
  return ` --ingress ${choice}`
}

/**
 * Why a Mac worker (ADR 090) cannot take `choice`, or null when it can. The
 * agent runs as the user, so it cannot bind ports 80 and 443 on a specific
 * address, and Tailscale on macOS has no `tailscale0` interface to listen on.
 */
export function joinIngressUnavailable(
  os: WorkerOs,
  choice: JoinIngressChoice
): string | null {
  if (os !== 'macos') return null
  if (choice === 'fixed') {
    return 'Not on a Mac: its agent runs as you and cannot open ports 80 and 443. Choose "managed from this console" and use a tunnel.'
  }
  if (choice === 'private') {
    return 'Not on a Mac yet: Tailscale on macOS has no tailscale0 interface for the agent to listen on.'
  }
  return null
}

/** The command, run on the worker, that serves only its private network. */
export const PRIVATE_INGRESS_COMMAND =
  'temps agent ingress private --listen tailscale'

/**
 * A private-mode worker's listener in words: where it listens and whether
 * that is its Tailscale address (ADR 064 D5).
 */
export function privateIngressSummary(settings: {
  mode?: string | null
  private_listener?: string | null
  private_on_tailscale?: boolean
  listener_error?: string | null
}): string | null {
  if (settings.mode !== 'private') return null
  if (!settings.private_listener) {
    return settings.listener_error
      ? `Private network only, not listening: ${settings.listener_error}`
      : 'Private network only, not listening yet.'
  }
  const where = settings.private_on_tailscale
    ? `${settings.private_listener} (Tailscale)`
    : settings.private_listener
  return `Private network only: listening on ${where}, port 443; port 80 redirects to HTTPS.`
}

/** The commands, run on the worker, that let it take public traffic. */
export const ALLOW_INGRESS_COMMANDS = {
  delegated: 'temps agent ingress delegated',
  fixed: 'temps agent ingress fixed --listen auto',
} as const

/** How visitors get into a worker, at a glance: the node list and header. */
export type WorkerIngressWay =
  | { kind: 'tunnel'; providers: string[] }
  | { kind: 'direct'; running: boolean }
  | { kind: 'none' }

/**
 * Tunnels first: with one carrying the worker, open ports are a second way
 * in. `connectors` is every tunnel in the cluster (`allTunnelsOptions`).
 */
export function workerIngressWay(
  node: {
    id: number
    public_ingress_enabled: boolean
    public_ingress_running?: boolean | null
  },
  connectors: { provider: string; nodes: { node_id: number }[] }[]
): WorkerIngressWay {
  const providers = [
    ...new Set(
      connectors
        .filter((c) => c.nodes.some((n) => n.node_id === node.id))
        .map((c) => c.provider)
    ),
  ]
  if (providers.length > 0) return { kind: 'tunnel', providers }
  if (node.public_ingress_enabled) {
    return { kind: 'direct', running: node.public_ingress_running === true }
  }
  return { kind: 'none' }
}
