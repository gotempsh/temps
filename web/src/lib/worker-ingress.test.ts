// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  joinIngressUnavailable,
  joinIngressFlag,
  privateIngressSummary,
  staleSnapshotLine,
  workerIngressStatus,
  workerIngressWay,
  type WorkerIngressState,
} from './worker-ingress'

const now = Date.parse('2026-09-21T12:00:00Z')
const running: WorkerIngressState = {
  status: 'active',
  last_heartbeat: new Date(now).toISOString(),
  public_ingress_enabled: true,
  public_ingress_running: true,
  public_ingress_certificate_count: 1,
}

describe('worker ingress status', () => {
  test('does not present requested configuration as runtime readiness', () => {
    expect(
      workerIngressStatus({ ...running, public_ingress_running: null }, now)
        .label
    ).toBe('Waiting for worker')
    expect(
      workerIngressStatus({ ...running, public_ingress_running: false }, now)
        .label
    ).toBe('Starting')
  })
  test('stale and missing heartbeats override historical success', () => {
    for (const last_heartbeat of [
      null,
      'invalid',
      new Date(now - 91_000).toISOString(),
    ]) {
      expect(
        workerIngressStatus({ ...running, last_heartbeat }, now).label
      ).toBe('Unconfirmed')
    }
  })
  test('shows binding errors and missing certificates', () => {
    expect(
      workerIngressStatus(
        { ...running, public_ingress_last_error: 'Port 443 is occupied' },
        now
      ).description
    ).toBe('Port 443 is occupied')
    expect(
      workerIngressStatus(
        { ...running, public_ingress_certificate_count: 0 },
        now
      ).label
    ).toBe('Waiting for certificates')
  })
  test('a disabled worker does not retain a ready badge', () => {
    expect(
      workerIngressStatus({ ...running, public_ingress_enabled: false }, now)
        .label
    ).toBe('Disabled')
  })
  test('certificates alone do not imply an application route exists', () => {
    expect(
      workerIngressStatus({ ...running, public_ingress_route_count: 0 }, now)
        .label
    ).toBe('No public routes')
  })
  test('describes listeners without promising external reachability', () => {
    expect(workerIngressStatus(running, now).label).toBe('Listeners running')
  })
  test('does not imply all applications work when routes are excluded', () => {
    expect(
      workerIngressStatus(
        { ...running, public_ingress_unsupported_route_count: 2 },
        now
      ).label
    ).toBe('Some routes unavailable')
  })
})

describe('workerIngressWay', () => {
  const worker = { id: 7, public_ingress_enabled: false }
  const cloudflare = { provider: 'cloudflare', nodes: [{ node_id: 7 }] }
  const elsewhere = { provider: 'cloudflare', nodes: [{ node_id: 8 }] }

  test('a worker with no tunnel and no open ports has no way in', () => {
    expect(workerIngressWay(worker, [elsewhere])).toEqual({ kind: 'none' })
  })

  test('a tunnel carrying the worker wins over open ports', () => {
    expect(
      workerIngressWay({ ...worker, public_ingress_enabled: true }, [
        cloudflare,
        { ...cloudflare },
      ])
    ).toEqual({ kind: 'tunnel', providers: ['cloudflare'] })
  })

  test('open ports report whether their listeners run', () => {
    expect(
      workerIngressWay(
        {
          ...worker,
          public_ingress_enabled: true,
          public_ingress_running: null,
        },
        []
      )
    ).toEqual({ kind: 'direct', running: false })
    expect(
      workerIngressWay(
        {
          ...worker,
          public_ingress_enabled: true,
          public_ingress_running: true,
        },
        []
      )
    ).toEqual({ kind: 'direct', running: true })
  })
})

describe('private ingress (ADR 064 D5)', () => {
  test('the join command can serve only the tailnet', () => {
    expect(joinIngressFlag('private')).toBe(
      ' --ingress private --listen tailscale'
    )
    expect(joinIngressFlag('off')).toBe('')
    expect(joinIngressFlag('delegated')).toBe(' --ingress delegated')
  })

  test('the worker card names the listener and Tailscale', () => {
    expect(
      privateIngressSummary({
        mode: 'private',
        private_listener: '100.101.102.103',
        private_on_tailscale: true,
      })
    ).toContain('100.101.102.103 (Tailscale)')
    expect(
      privateIngressSummary({
        mode: 'private',
        private_listener: null,
        listener_error: 'Start Tailscale (`tailscale up`) on this worker.',
      })
    ).toContain('Start Tailscale')
    expect(privateIngressSummary({ mode: 'delegated' })).toBeNull()
  })
})

describe('join ingress on a Mac (ADR 090)', () => {
  test('a Mac cannot listen on its main address or on Tailscale', () => {
    expect(joinIngressUnavailable('macos', 'fixed')).toContain('80 and 443')
    expect(joinIngressUnavailable('macos', 'private')).toContain('tailscale0')
  })

  test('a Mac can be managed from the console or take no traffic', () => {
    expect(joinIngressUnavailable('macos', 'delegated')).toBeNull()
    expect(joinIngressUnavailable('macos', 'off')).toBeNull()
  })

  test('Linux workers keep every choice', () => {
    for (const choice of ['off', 'delegated', 'fixed', 'private'] as const) {
      expect(joinIngressUnavailable('linux', choice)).toBeNull()
    }
  })
})

describe('a worker serving a snapshot it could not refresh', () => {
  const day = 24 * 60 * 60
  const agentLine =
    'serving last snapshot from 2026-09-21T11:50:00Z; control plane unreachable. Serving stops at 2026-09-28T11:50:00Z unless a sync succeeds first'

  test('shows the line the agent reported instead of a healthy state', () => {
    const state = workerIngressStatus(
      { ...running, public_ingress_last_error: agentLine },
      now
    )
    expect(state.label).toBe('Serving last snapshot')
    expect(state.description).toBe(agentLine)
  })

  test('keeps the agent line once the worker goes silent too', () => {
    const silent = {
      ...running,
      last_heartbeat: new Date(now - 3600_000).toISOString(),
      public_ingress_last_error: agentLine,
      public_ingress_effective_lease_secs: 7 * day,
    }
    expect(staleSnapshotLine(silent, now)).toBe(agentLine)
  })

  test('says it from the control plane side when no heartbeat gets through', () => {
    const silent = {
      ...running,
      last_heartbeat: '2026-09-21T10:00:00Z',
      public_ingress_effective_lease_secs: day,
    }
    const state = workerIngressStatus(silent, now)
    expect(state.label).toBe('Serving last snapshot')
    expect(state.description).toBe(
      'serving last snapshot from 2026-09-21T10:00:00Z; control plane unreachable. If the worker is still up, it keeps serving until 2026-09-22T10:00:00Z unless it reconnects first.'
    )
  })

  test('says the lease ended once it has', () => {
    const line = staleSnapshotLine(
      {
        ...running,
        status: 'offline',
        last_heartbeat: '2026-09-21T11:00:00Z',
        public_ingress_effective_lease_secs: 300,
      },
      now
    )
    expect(line).toBe(
      'No heartbeat since 2026-09-21T11:00:00Z, and its lease ended at 2026-09-21T11:05:00Z: it no longer serves public traffic until it reconnects.'
    )
  })

  test('is not claimed for a healthy, never-serving or disabled worker', () => {
    const lease = { public_ingress_effective_lease_secs: 7 * day }
    // Heartbeat fresh, no report: healthy.
    expect(staleSnapshotLine({ ...running, ...lease }, now)).toBeNull()
    // Silent, but it never served: nothing to keep serving.
    const silent = new Date(now - 3600_000).toISOString()
    expect(
      staleSnapshotLine(
        {
          ...running,
          ...lease,
          last_heartbeat: silent,
          public_ingress_running: false,
        },
        now
      )
    ).toBeNull()
    // Never reported at all.
    expect(
      staleSnapshotLine({ ...running, ...lease, last_heartbeat: null }, now)
    ).toBeNull()
    // Ingress off.
    expect(
      staleSnapshotLine(
        {
          ...running,
          ...lease,
          last_heartbeat: silent,
          public_ingress_enabled: false,
          public_ingress_last_error: agentLine,
        },
        now
      )
    ).toBeNull()
  })
})
