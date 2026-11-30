// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { Command } from 'commander'
import { registerGlobalLogsEndpoints } from './endpoints.js'
import { runWithApi } from '../../lib/mock-api.js'

describe('logs project-search', () => {
  test('sends every filter in the body', async () => {
    const run = await runWithApi(
      registerGlobalLogsEndpoints,
      [
        'logs', 'project-search', '--project-id', '7', '--text', 'timeout', '--levels', 'ERROR', '--envs', 'production',
        '--container-ids', 'c1', '--node-ids', '2', '--deploy-id', '40', '--context-lines', '3', '--cursor', 'next', '--json',
      ],
      { 'POST /logs/search': { lines: [], next_cursor: null } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({
      project_id: 7,
      text: 'timeout',
      levels: ['ERROR'],
      envs: ['production'],
      container_ids: ['c1'],
      node_ids: [2],
      deploy_id: 40,
      context_lines: 3,
      cursor: 'next',
    })
  })

  // A page is not a total. A sweep read 50 lines plus a `next_cursor` as the
  // whole answer because the human output never mentioned either.
  const line = (message: string, level = 'INFO') => ({
    timestamp: '2026-11-29T21:36:00Z',
    level,
    service: 'api',
    container_id: 'abcdef0123456789',
    message,
    line_id: '1',
    stream: 'stdout',
    node_id: null,
    node_name: null,
    deploy_id: null,
    fields: {},
    context: null,
  })

  test('a page with a next_cursor says how to get the next one', async () => {
    const run = await runWithApi(
      registerGlobalLogsEndpoints,
      ['logs', 'project-search', '--project-id', '7'],
      {
        'POST /logs/search': {
          lines: [line('started'), line('disk nearly full', 'WARN')],
          next_cursor: 'eyJ0cyI6MX0',
          partial: false,
        },
      },
    )
    expect(run.error).toBeUndefined()
    const out = `${run.stdout}\n${run.stderr}`
    expect(out).toContain('--cursor eyJ0cyI6MX0')
    expect(out).toContain('More lines match')
    // The cursor keeps its window; the hint asks only for the same filters.
    expect(out).toContain('and the same filters')
    expect(out).not.toContain('Repeat the same --start-time')
    // The lines themselves are readable, not a single JSON blob.
    expect(out).toContain('disk nearly full')
    expect(out).not.toContain('"container_id"')
  })

  test('--context-lines output shows the neighbours around each match, in order', async () => {
    const ctx = (message: string) => ({
      timestamp: '2026-11-29T21:35:59Z',
      level: 'INFO',
      message,
      line_id: '0',
      is_match: false,
      fields: {},
    })
    const run = await runWithApi(
      registerGlobalLogsEndpoints,
      ['logs', 'project-search', '--project-id', '7', '--context-lines', '1'],
      {
        'POST /logs/search': {
          lines: [
            { ...line('upstream refused', 'ERROR'), context: { before: [ctx('retrying once')], after: [ctx('giving up')] } },
          ],
          next_cursor: null,
          partial: false,
        },
      },
    )
    expect(run.error).toBeUndefined()
    const out = `${run.stdout}\n${run.stderr}`
    const before = out.indexOf('retrying once')
    const match = out.indexOf('upstream refused')
    const after = out.indexOf('giving up')
    expect(before).toBeGreaterThan(-1)
    expect(match).toBeGreaterThan(before)
    expect(after).toBeGreaterThan(match)
    // The header still counts matches, not matches plus context.
    expect(out).toContain('1 line')
  })

  test('a partial page is reported as a lower bound, not a total', async () => {
    const run = await runWithApi(
      registerGlobalLogsEndpoints,
      ['logs', 'project-search', '--project-id', '7', '--levels', 'ERROR'],
      {
        'POST /logs/search': {
          lines: [line('upstream refused', 'ERROR')],
          next_cursor: 'cur2',
          partial: true,
          scanned_back_to: '2026-11-29T20:00:00Z',
        },
      },
    )
    expect(run.error).toBeUndefined()
    const out = `${run.stdout}\n${run.stderr}`
    expect(out).toContain('Partial result')
    expect(out).toContain('lower bound')
    expect(out).toContain('2026-11-29T20:00:00Z')
    expect(out).toContain('--cursor cur2')
  })

  test('a complete page says so instead of hinting at a next page', async () => {
    const run = await runWithApi(
      registerGlobalLogsEndpoints,
      ['logs', 'project-search', '--project-id', '7'],
      {
        'POST /logs/search': {
          lines: [line('started')],
          next_cursor: null,
          partial: false,
        },
      },
    )
    expect(run.error).toBeUndefined()
    const out = `${run.stdout}\n${run.stderr}`
    expect(out).toContain('End of results for this window')
    expect(out).not.toContain('--cursor')
  })

  test('an empty page points at the window rather than looking like zero matches', async () => {
    const run = await runWithApi(
      registerGlobalLogsEndpoints,
      ['logs', 'project-search', '--project-id', '7'],
      { 'POST /logs/search': { lines: [], next_cursor: null, partial: false } },
    )
    expect(run.error).toBeUndefined()
    const out = `${run.stdout}\n${run.stderr}`
    expect(out).toContain('No log lines matched')
    expect(out).toContain('--start-time')
  })

  test('--json still prints the reply verbatim', async () => {
    const run = await runWithApi(
      registerGlobalLogsEndpoints,
      ['logs', 'project-search', '--project-id', '7', '--json'],
      {
        'POST /logs/search': {
          lines: [line('started')],
          next_cursor: 'cur3',
          partial: true,
        },
      },
    )
    expect(run.error).toBeUndefined()
    const parsed = JSON.parse(run.stdout)
    expect(parsed.next_cursor).toBe('cur3')
    expect(parsed.partial).toBe(true)
    expect(parsed.lines).toHaveLength(1)
  })

  test('--start-time help states the window the server actually defaults to', () => {
    // The server defaults `start_time` to one hour ago; the help used to
    // promise 24, so a search that omitted the flag quietly covered 1/24th of
    // the window the operator believed they had asked for.
    const program = new Command()
    registerGlobalLogsEndpoints(program)
    const search = program.commands
      .find((c) => c.name() === 'logs')
      ?.commands.find((c) => c.name() === 'project-search')
    const help = search?.helpInformation() ?? ''
    expect(help).toContain('default: 1 hour ago')
    expect(help).not.toContain('24 hours ago')
  })
})
