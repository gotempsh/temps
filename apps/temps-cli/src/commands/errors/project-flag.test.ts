// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { Command } from 'commander'
import { registerErrorsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'
import { createProgram } from '../../cli.js'

const project = { 'GET /projects/by-slug/web': { id: 7, slug: 'web', name: 'web' } }
const group = { id: 9, title: 'PaymentFailed: Card declined', error_type: 'PaymentFailed', status: 'unresolved' }
const SDK_EVENT_ID = '0123456789abcdef0123456789abcdef'

describe('errors commands take the project like every other command', () => {
  test('-p takes a slug', async () => {
    const run = await runWithApi(registerErrorsCommands, ['errors', 'show', '-p', 'web', '--group-id', '9', '--json'], {
      ...project,
      'GET /projects/7/error-groups/9': group,
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /projects/by-slug/web', 'GET /projects/7/error-groups/9'])
  })

  test('--project-id still takes an ID, with no lookup, and now a slug too', async () => {
    const byId = await runWithApi(registerErrorsCommands, ['errors', 'show', '--project-id', '7', '--group-id', '9', '--json'], {
      'GET /projects/7/error-groups/9': group,
    })
    expect(byId.error).toBeUndefined()
    expect(byId.requests).toEqual(['GET /projects/7/error-groups/9'])

    const bySlug = await runWithApi(
      registerErrorsCommands,
      ['errors', 'event', '--project-id', 'web', '--event-id', SDK_EVENT_ID, '--json'],
      {
        ...project,
        [`GET /projects/7/errors/events/by-sentry-id/${SDK_EVENT_ID}`]: { event: { id: 3 }, group },
      },
    )
    expect(bySlug.error).toBeUndefined()
    expect(bySlug.requests.at(-1)).toBe(`GET /projects/7/errors/events/by-sentry-id/${SDK_EVENT_ID}`)
  })

  test('two different projects are refused before any request', async () => {
    const run = await runWithApi(
      registerErrorsCommands,
      ['errors', 'show', '-p', 'web', '--project-id', '8', '--group-id', '9', '--json'],
      {},
    )
    expect(run.error?.message).toBe('Pass -p/--project or --project-id, not both')
    expect(run.requests).toEqual([])
  })
})

describe('errors output names the project', () => {
  test('by its slug once -p resolved one, by number only when a number is all it got', async () => {
    const groups = { 'GET /projects/7/error-groups': { data: [], pagination: { total_count: 0 } } }
    const bySlug = await runWithApi(registerErrorsCommands, ['errors', 'list', '-p', 'web'], { ...project, ...groups })
    expect(bySlug.error).toBeUndefined()
    expect(bySlug.stdout).toContain('Error Groups for web (0)')
    expect(bySlug.stdout).not.toContain('Project 7')

    const byId = await runWithApi(registerErrorsCommands, ['errors', 'list', '--project-id', '7'], groups)
    expect(byId.stdout).toContain('Error Groups for project 7 (0)')
  })
})

describe('errors commands take a group short ID', () => {
  test('--group-id SHOP-12 is looked up, exact match only', async () => {
    const run = await runWithApi(registerErrorsCommands, ['errors', 'show', '-p', 'web', '--group-id', 'r3-web-9', '--json'], {
      ...project,
      'GET /projects/7/error-groups': {
        data: [
          { id: 90, short_id: 'R3-WEB-90' },
          { id: 9, short_id: 'R3-WEB-9' },
        ],
        page: 1,
        page_size: 5,
        total_count: 2,
      },
      'GET /projects/7/error-groups/9': group,
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual([
      'GET /projects/by-slug/web',
      'GET /projects/7/error-groups?search=r3-web-9&page_size=5',
      'GET /projects/7/error-groups/9',
    ])
  })

  test('an unknown short ID says so; a number needs no lookup', async () => {
    const missing = await runWithApi(registerErrorsCommands, ['errors', 'show', '--project-id', '7', '--group-id', 'WEB-12', '--json'], {
      'GET /projects/7/error-groups': { data: [], page: 1, page_size: 5, total_count: 0 },
    })
    expect(missing.error?.message).toBe('No error group WEB-12 in project 7')
    const bad = await runWithApi(registerErrorsCommands, ['errors', 'show', '--project-id', '7', '--group-id', 'twelve', '--json'], {})
    expect(bad.error?.message).toContain('--group-id takes a group number or a short ID')
    expect(bad.requests).toEqual([])
  })
})

describe('errors help', () => {
  test('every flag a command description names is one of its own options', async () => {
    const errors = (await createProgram()).commands.find((c) => c.name() === 'errors') as Command
    const walk = (command: Command): Command[] => command.commands.flatMap((c) => [c, ...walk(c)])
    const wrong: string[] = []
    for (const leaf of walk(errors).filter((c) => c.commands.length === 0)) {
      const longs = new Set(leaf.options.map((option) => option.long))
      for (const [flag] of leaf.description().matchAll(/--[a-z][a-z0-9-]*/g)) {
        if (!longs.has(flag)) wrong.push(`errors ${leaf.name()}: ${flag}`)
      }
    }
    expect(wrong).toEqual([])
  })
})
