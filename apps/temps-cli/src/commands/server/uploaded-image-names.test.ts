// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { ServerImageNamesResponse } from '../../api/types.gen.js'
import { runWithApi } from '../../lib/mock-api.js'
import { registerServerCommands } from './index.js'
import { serverLines } from './uploaded-image-names.js'

const done: ServerImageNamesResponse = {
  node_id: 0,
  completed_at: '2026-01-01T00:00:00Z',
  removed_count: 2,
  removed: [{ name: 'web:1', image_id: 'sha256:aa' }],
  kept_count: 1,
  kept: [{ name: 'tool:1', image_id: 'sha256:aa', reason: 'container', container: 'helper' }],
}
const away: ServerImageNamesResponse = {
  node_id: 3,
  node_name: 'worker-3',
  last_error: 'worker-3 is offline',
  removed_count: 0,
  removed: [],
  kept_count: 0,
  kept: [],
}

describe('serverLines', () => {
  test('lists removed and kept names, and what only the log has', () => {
    expect(serverLines(done)).toEqual([
      'Control plane (done 2026-01-01T00:00:00Z)',
      '  Removed 2 names',
      '    web:1  sha256:aa',
      '    1 name more in the server log',
      '  Kept 1 name',
      '    tool:1: the container helper was created from it',
    ])
  })

  test('says why a server is not finished', () => {
    expect(serverLines(away)).toEqual([
      'worker-3 (not finished, tried again later: worker-3 is offline)',
    ])
  })
})

describe('temps server uploaded-image-names', () => {
  test.each([
    [['--json'], '', '"worker-3 is offline"'],
    [[], '', 'web:1  sha256:aa'],
    [['--node', '3'], '?node_id=3', 'worker-3 is offline'],
  ])('reads what was done %p', async (flags, query, expected) => {
    const run = await runWithApi(registerServerCommands, ['server', 'uploaded-image-names', ...flags], {
      'GET /docker/uploaded-image-names': { servers: [done, away] },
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual([`GET /docker/uploaded-image-names${query}`])
    expect(run.stdout).toContain(expected)
  })
})
