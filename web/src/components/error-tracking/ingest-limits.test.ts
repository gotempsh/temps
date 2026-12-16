// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  ingestLimitsBody,
  ingestLimitsFormValues,
  ingestLimitsSchema,
  restartPendingLine,
} from './ingest-limits'

const MIB = 1024 * 1024

const stored = {
  spool_max_bytes: 256 * MIB,
  spool_max_inflight_bytes: 64 * 1024,
  spool_min_free_disk_bytes: 512 * MIB,
  batch_events: 200,
  batch_max_age_ms: 500,
  concurrency: 4,
  max_attempts: 5,
}

describe('ingest limits form', () => {
  test('sizes show in MiB and round-trip to the same bytes', () => {
    const values = ingestLimitsFormValues(stored)
    expect(values.spool_max_mib).toBe(256)
    expect(values.spool_max_inflight_mib).toBe(0.0625)
    expect(ingestLimitsBody(ingestLimitsSchema.parse(values))).toEqual(stored)
  })

  test('a missing field shows the server default', () => {
    expect(ingestLimitsFormValues({})).toEqual({
      ...ingestLimitsFormValues(stored),
      spool_max_inflight_mib: 32,
    })
  })

  test('values the server would refuse are refused here', () => {
    const base = ingestLimitsFormValues(stored)
    const refused = [
      { spool_max_mib: 0.5 },
      { spool_max_inflight_mib: 0.01 },
      { spool_min_free_disk_mib: -1 },
      { batch_events: 0 },
      { batch_events: 5001 },
      { batch_max_age_ms: 49 },
      { concurrency: 33 },
      { max_attempts: 1.5 },
      { max_attempts: Number.NaN },
    ]
    for (const change of refused) {
      expect(ingestLimitsSchema.safeParse({ ...base, ...change }).success).toBe(
        false
      )
    }
  })
})

describe('restart pending', () => {
  test('a saved backlog size the server does not run with asks for a restart', () => {
    expect(restartPendingLine(stored, 256 * MIB)).toBeNull()
    expect(restartPendingLine(stored, undefined)).toBeNull()
    expect(restartPendingLine(stored, 128 * MIB)).toBe(
      'The server is running with a 128 MiB backlog. Restart it to apply the saved limits.'
    )
  })
})
