// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { registerGlobalLogsEndpoints } from './endpoints.js'
import { runWithApi } from '../../lib/mock-api.js'

describe('logs ingest', () => {
  test('sends newline-delimited JSON to the NDJSON receiver, not the OTLP collector', async () => {
    const lines = '{"message":"started"}\n{"message":"ready"}\n'
    const run = await runWithApi(
      registerGlobalLogsEndpoints,
      ['logs', 'ingest', '--input', '-'],
      { 'POST /logs/ingest': Response.json({ accepted: 2 }, { status: 202 }) },
      { stdin: lines },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['POST /logs/ingest'])
  })
})
