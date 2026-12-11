// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { PublicReachMeasurement, PublicReachStatus } from '../../api/types.gen.js'
import { registerSettingsCommands } from './index.js'
import { measurementLines, statusLines } from './reachability.js'
import { runWithApi } from '../../lib/mock-api.js'

const measurement: PublicReachMeasurement = {
  measured_at: '2026-12-10T10:00:00Z',
  measured: true,
  reason: null,
  ports: [
    { port: 80, state: 'reachable', outcome: 'reachable', detail: 'The internet reaches this server on port 80.' },
    { port: 443, state: 'not_reachable', outcome: 'refused', detail: 'Connections to port 443 were refused.' },
  ],
}

const configured: PublicReachStatus = {
  configured: true,
  reason: null,
  setup_path: null,
  observer_url: 'https://observer.example.com/',
  last_measurement: measurement,
}

describe('settings reachability output', () => {
  test('without an observer it says what is missing and how to set one', () => {
    const lines = statusLines({
      configured: false,
      reason: 'no reachability observer is configured',
      setup_path: '/settings#public-reach',
      observer_url: null,
      last_measurement: null,
    })
    expect(lines).toContain('Observer: not configured')
    expect(lines).toContain('no reachability observer is configured')
    expect(lines.join('\n')).toContain('temps settings reachability set-observer')
  })

  test('a split proxy gives the server reason and no setup hint', () => {
    const lines = statusLines({
      configured: false,
      reason: 'this process does not run the proxy that serves ports 80 and 443',
      setup_path: null,
      observer_url: 'https://observer.example.com/',
      last_measurement: null,
    })
    expect(lines.join('\n')).toContain('does not run the proxy')
    expect(lines.join('\n')).not.toContain('set-observer')
  })

  test('a measurement lists each port with what it means', () => {
    expect(statusLines(configured)).toEqual([
      'Observer: https://observer.example.com/',
      'Measured at 2026-12-10T10:00:00Z',
      'Port 80 reachable: The internet reaches this server on port 80.',
      'Port 443 not reachable: Connections to port 443 were refused.',
    ])
  })

  test('an unmeasured result shows its reason and never calls a port reachable', () => {
    const lines = measurementLines({
      measured_at: '2026-12-10T10:00:00Z',
      measured: false,
      reason: 'The reachability observer is rate limiting this server',
      ports: [
        { port: 80, state: 'unmeasured', outcome: null, detail: 'x' },
        { port: 443, state: 'unmeasured', outcome: null, detail: 'x' },
      ],
    })
    expect(lines).toContain('The reachability observer is rate limiting this server')
    expect(lines).toContain('Port 80 not measured')
    expect(lines.join('\n')).not.toContain('reachable:')
    expect(measurementLines(null)[0]).toContain('Not measured since this server started')
  })
})

describe('settings reachability commands', () => {
  test('show prints the status, and --json prints it in full', async () => {
    const text = await runWithApi(registerSettingsCommands, ['settings', 'reachability'], {
      'GET /system/public-reach': configured,
    })
    expect(text.error).toBeUndefined()
    expect(text.requests).toEqual(['GET /system/public-reach'])
    const asJson = await runWithApi(registerSettingsCommands, ['settings', 'reachability', '--json'], {
      'GET /system/public-reach': configured,
    })
    expect(JSON.parse(asJson.stdout)).toEqual(configured)
  })

  test('measure posts once and prints the measurement as JSON', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'reachability', 'measure', '--json'], {
      'POST /system/public-reach/measure': measurement,
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['POST /system/public-reach/measure'])
    expect(JSON.parse(run.stdout)).toEqual(measurement)
  })

  test('set-observer sends the URL, and --clear sends null', async () => {
    const set = await runWithApi(
      registerSettingsCommands,
      ['settings', 'reachability', 'set-observer', 'https://observer.example.com'],
      { 'PUT /system/public-reach/observer': configured },
    )
    expect(set.error).toBeUndefined()
    expect(set.bodies).toEqual([
      { request: 'PUT /system/public-reach/observer', body: { observer_url: 'https://observer.example.com' } },
    ])
    const clear = await runWithApi(registerSettingsCommands, ['settings', 'reachability', 'set-observer', '--clear'], {
      'PUT /system/public-reach/observer': { ...configured, configured: false, observer_url: null },
    })
    expect(clear.error).toBeUndefined()
    expect(clear.bodies).toEqual([{ request: 'PUT /system/public-reach/observer', body: { observer_url: null } }])
  })

  test('set-observer needs exactly one of a URL or --clear, and sends nothing otherwise', async () => {
    for (const argv of [
      ['settings', 'reachability', 'set-observer'],
      ['settings', 'reachability', 'set-observer', 'https://observer.example.com', '--clear'],
    ]) {
      const run = await runWithApi(registerSettingsCommands, argv, {})
      expect(run.error?.message).toMatch(/--clear/)
      expect(run.requests).toEqual([])
    }
  })

  test('a server refusal is reported, not printed as a result', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'reachability', 'measure'], {
      'POST /system/public-reach/measure': new Response(
        JSON.stringify({ title: 'Conflict', status: 409, detail: 'this process does not run the proxy' }),
        { status: 409, headers: { 'content-type': 'application/problem+json' } },
      ),
    })
    expect(run.error?.message ?? run.stderr).toContain('does not run the proxy')
  })
})
