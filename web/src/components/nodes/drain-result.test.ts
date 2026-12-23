// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { drainResultToast } from './drain-result'

describe('drainResultToast', () => {
  test('a drain that moved everything apart is a plain success', () => {
    expect(drainResultToast({ warnings: [], replica_shortfall: 0 })).toEqual({
      tone: 'success',
      title: 'Node is now draining',
    })
    expect(drainResultToast(undefined).tone).toBe('success')
  })

  test('a replacement sharing a node is shown as a warning', () => {
    const toast = drainResultToast({
      warnings: [
        'deployment 3 of project 1: the replacement shares a node with one',
      ],
      replica_shortfall: 0,
    })
    expect(toast.tone).toBe('warning')
    expect(toast.description).toContain('shares a node')
  })

  test('a redeploy whose image platforms are unknown is shown as a warning', () => {
    const toast = drainResultToast({
      warnings: [
        'Could not verify image platforms for shop/production (deployment 3); the redeploy may be refused.',
      ],
      replica_shortfall: 0,
    })
    expect(toast.tone).toBe('warning')
    expect(toast.description).toContain(
      'Could not verify image platforms for shop/production'
    )
  })

  test('a shortfall is reported with its count', () => {
    const toast = drainResultToast({ warnings: [], replica_shortfall: 2 })
    expect(toast.tone).toBe('warning')
    expect(toast.description).toContain('2 replica(s)')
  })
})
