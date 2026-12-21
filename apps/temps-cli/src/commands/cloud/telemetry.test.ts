// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import type { Command } from 'commander'
import {
  describeDelivery,
  discardDecision,
  formatAge,
  formatBytes,
  queuedMetricsToConfirm,
  registerCloudTelemetryCommands,
} from './telemetry.js'
import { runWithApi } from '../../lib/mock-api.js'

// ---------------------------------------------------------------------------
// formatBytes
// ---------------------------------------------------------------------------
//
// NOTE: `describeMode` and the validation branches inside `writeModeSet` are
// not exported from telemetry.ts, so they cannot be covered here without
// modifying production code.  Both functions should be exported (matching the
// pattern in bulk-activation.ts where all helpers are `export function`) so
// that future tests can cover them.  This is flagged for the implementer.

describe('formatBytes', () => {
  test('returns plain bytes below 1 KiB', () => {
    expect(formatBytes(0)).toBe('0 B')
    expect(formatBytes(1)).toBe('1 B')
    expect(formatBytes(1023)).toBe('1023 B')
  })

  test('crosses into KiB at exactly 1024 bytes', () => {
    expect(formatBytes(1024)).toBe('1.0 KiB')
  })

  test('renders KiB values up to the MiB threshold', () => {
    // 2 KiB
    expect(formatBytes(2048)).toBe('2.0 KiB')
    // 512 KiB
    expect(formatBytes(524288)).toBe('512.0 KiB')
  })

  test('crosses into MiB at exactly 1 MiB (1024 * 1024)', () => {
    expect(formatBytes(1048576)).toBe('1.0 MiB')
  })

  test('renders MiB values up to the GiB threshold', () => {
    // 10 MiB
    expect(formatBytes(10485760)).toBe('10.0 MiB')
  })

  test('crosses into GiB at exactly 1 GiB (1024 ^ 3)', () => {
    expect(formatBytes(1073741824)).toBe('1.0 GiB')
  })

  test('renders GiB for large values below TiB', () => {
    // 2 GiB
    expect(formatBytes(2147483648)).toBe('2.0 GiB')
  })
})

// ---------------------------------------------------------------------------
// formatAge
// ---------------------------------------------------------------------------

describe('formatAge', () => {
  test('an absent age is not zero', () => {
    // `undefined` means the queue is empty; "0s" would imply everything ships
    // immediately, which is misleading.
    expect(formatAge(undefined)).toBe('—')
  })

  test('renders whole seconds below the minute threshold', () => {
    expect(formatAge(0)).toBe('0s')
    expect(formatAge(1)).toBe('1s')
    expect(formatAge(59)).toBe('59s')
  })

  test('crosses into minutes at exactly 60 seconds', () => {
    expect(formatAge(60)).toBe('1m')
  })

  test('renders minutes up to the hour threshold', () => {
    expect(formatAge(61)).toBe('1m')
    expect(formatAge(3599)).toBe('60m')
  })

  test('crosses into hours at exactly 3600 seconds', () => {
    expect(formatAge(3600)).toBe('1.0h')
  })

  test('renders hours up to the day threshold', () => {
    expect(formatAge(7200)).toBe('2.0h')
    // 86399 s = 23.9997… h → rounds to 24.0h
    expect(formatAge(86399)).toBe('24.0h')
  })

  test('crosses into days at exactly 86400 seconds', () => {
    expect(formatAge(86400)).toBe('1.0d')
  })

  test('renders days for very old spans', () => {
    // 7 days
    expect(formatAge(604800)).toBe('7.0d')
  })
})

// ---------------------------------------------------------------------------
// describeDelivery
// ---------------------------------------------------------------------------

describe('describeDelivery', () => {
  const recovered = {
    delivery_failing: false,
    retrying_spans: 0,
    dead_lettered_spans: 1234,
    delivery_gaps: [
      {
        first_span_at: '2026-09-24T09:00:00Z',
        last_span_at: '2026-09-24T15:00:00Z',
        undelivered_spans: 1234,
        gave_up_at: '2026-09-24T17:00:00Z',
        last_error: 'Credential rejected by the backend — re-enroll this instance',
      },
    ],
  }

  test('a recovered instance gets no alert, only dated history', () => {
    // Dead letters never go away. If they raised the alert, an instance that
    // recovered days ago would keep telling its operator to re-enroll.
    const { alert, history } = describeDelivery(recovered)
    expect(alert).toBeNull()
    expect(history[0]).toContain('1,234 span(s) never delivered')
    expect(history[1]).toContain('Credential rejected')
  })

  test('a failing delivery alerts and names the fix when there is one', () => {
    const { alert } = describeDelivery({
      ...recovered,
      delivery_failing: true,
      retrying_spans: 42,
      delivery_failure_error: 'Credential rejected by the backend',
      delivery_failure_action: 'Re-enroll the instance in Temps Cloud settings.',
      delivery_failure_setup_path: '/settings/cloud',
    })
    expect(alert?.[0]).toContain('failing: 42 span(s) waiting to be delivered')
    expect(alert).toContain('Re-enroll the instance in Temps Cloud settings.')
    expect(alert).toContain('Fix it at: /settings/cloud')
  })

  test('a failure with no operator fix does not invent one', () => {
    const { alert } = describeDelivery({
      delivery_failing: true,
      retrying_spans: 1,
      dead_lettered_spans: 0,
      delivery_gaps: [],
    })
    expect(alert).toHaveLength(1)
  })

  test('an older server without dated gaps still reports lost spans', () => {
    // Such a server sends neither `delivery_failing` nor `delivery_gaps`.
    // Dropping its dead-letter total would make the loss invisible.
    const { alert, history } = describeDelivery({
      dead_lettered_spans: 500,
      last_dead_letter_error: 'Backend returned 503',
      last_dead_letter_at: '2026-09-24T17:00:00Z',
    } as Parameters<typeof describeDelivery>[0])
    expect(alert).toBeNull()
    expect(history[0]).toContain('500 span(s) never delivered')
    expect(history[1]).toContain('Backend returned 503')
  })

  test('a truncated gap list says how many older spans it leaves out', () => {
    const { history } = describeDelivery({
      ...recovered,
      dead_lettered_spans: 5000,
      delivery_gaps_truncated: true,
    })
    expect(history.at(-1)).toContain('3,766 older undelivered span(s)')
  })
})

// ---------------------------------------------------------------------------
// Confirming the discard of queued analytics on a fidelity downgrade
// ---------------------------------------------------------------------------

const discardRefusal = {
  title: 'Queued analytics would be discarded',
  status: 409,
  detail: 'Lowering the fidelity discards 3 queued analytics points.',
  blocked_by: 'queued_metrics_discard',
  queued_metrics: 3,
  confirm_with: 'discard_queued_metrics',
}

const savedSettings = {
  project_id: 7,
  fidelity: 'metered',
  attribute_allowlist: [],
  write_mode: 'local',
  effective_write_mode: 'local',
  cloud_write_mode_available: true,
  queued_spans: 0,
  dead_lettered_spans: 0,
  delivery_failing: false,
  retrying_spans: 0,
  gap_windows: [],
  discarded_queued_metrics: 3,
}

/** The server: refuses the downgrade unless the discard is confirmed. */
const downgradeRoutes = {
  'GET /projects/by-slug/web': { id: 7, slug: 'web', name: 'web' },
  'PATCH /otel/cloud-telemetry/projects/7': (_url: URL, body: unknown) =>
    (body as { discard_queued_metrics?: boolean }).discard_queued_metrics === true
      ? savedSettings
      : Response.json(discardRefusal, { status: 409 }),
}

const register = (program: Command) => registerCloudTelemetryCommands(program.command('cloud'))
const downgrade = ['cloud', 'telemetry', 'write-mode', 'set', 'local', '--analytics', 'local', '--fidelity', 'metered', '-p', 'web']

describe('queuedMetricsToConfirm', () => {
  test('reads the count only from a refusal that asks for the discard', () => {
    expect(queuedMetricsToConfirm(discardRefusal)).toBe(3)
    expect(queuedMetricsToConfirm({ ...discardRefusal, blocked_by: 'queued_metrics' })).toBeNull()
    expect(queuedMetricsToConfirm({ blocked_by: 'queued_metrics_discard' })).toBeNull()
    expect(queuedMetricsToConfirm(undefined)).toBeNull()
  })
})

describe('discardDecision', () => {
  test('an interactive terminal is asked, naming the count', () => {
    const decision = discardDecision(3, 'web', { interactive: true })
    expect(decision.kind).toBe('ask')
    expect(decision.message).toContain('3 analytics points')
    expect(decision.message).toContain('never be delivered')
  })

  test('a script or --json is told which flag to pass instead', () => {
    for (const context of [{ interactive: false }, { interactive: true, json: true }]) {
      const decision = discardDecision(1, 'web', context)
      expect(decision.kind).toBe('refuse')
      expect(decision.message).toContain('1 analytics point ')
      expect(decision.message).toContain('--discard-queued-metrics')
    }
  })
})

describe('write-mode set lowering the fidelity with analytics queued', () => {
  test('--yes alone does not discard: a script is refused and told the flag', async () => {
    const run = await runWithApi(register, [...downgrade, '--yes'], downgradeRoutes, { stdin: '' })
    expect(run.error?.message).toContain('--discard-queued-metrics')
    const patches = run.bodies.filter((b) => b.request.startsWith('PATCH'))
    expect(patches).toHaveLength(1)
    expect(patches[0]?.body).not.toHaveProperty('discard_queued_metrics')
  })

  test('--json in a terminal is not prompted and is refused the same way', async () => {
    const run = await runWithApi(register, [...downgrade, '--json'], downgradeRoutes, { stdin: 'tty' })
    expect(run.error?.message).toContain('--discard-queued-metrics')
    expect(run.bodies.filter((b) => b.request.startsWith('PATCH'))).toHaveLength(1)
  })

  test('--discard-queued-metrics sends the confirmation and reports the discard', async () => {
    const run = await runWithApi(register, [...downgrade, '--discard-queued-metrics'], downgradeRoutes, { stdin: '' })
    expect(run.error).toBeUndefined()
    expect(run.bodies).toContainEqual({
      request: 'PATCH /otel/cloud-telemetry/projects/7',
      body: { write_mode: 'local', analytics_write_mode: 'local', fidelity: 'metered', discard_queued_metrics: true },
    })
    expect(`${run.stdout}\n${run.stderr}`).toContain('Discarded 3 analytics points')
  })
})
