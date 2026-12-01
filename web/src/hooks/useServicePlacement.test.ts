// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { NodeInfoResponse } from '@/api/client/types.gen'
import { activeWorkers } from './useServicePlacement'

const node = (id: number, role: string, status: string): NodeInfoResponse =>
  ({ id, name: `node-${id}`, role, status }) as NodeInfoResponse

describe('activeWorkers', () => {
  test('keeps only active workers, in order', () => {
    const nodes = [
      node(1, 'control_plane', 'active'),
      node(2, 'worker', 'active'),
      node(3, 'worker', 'draining'),
      node(4, 'worker', 'offline'),
      node(5, 'worker', 'active'),
    ]
    expect(activeWorkers(nodes).map((n) => n.id)).toEqual([2, 5])
  })

  test('no node list yet means no workers', () => {
    expect(activeWorkers(undefined)).toEqual([])
  })
})
