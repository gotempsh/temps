// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import { sandboxRowActions } from './sandbox-row-actions'

describe('sandboxRowActions', () => {
  test('a running or stopped sandbox has a countdown and can be deleted', () => {
    for (const status of ['running', 'stopped']) {
      expect(sandboxRowActions(status)).toEqual({
        showCountdown: true,
        canDelete: true,
      })
    }
  })

  test('a removal in progress has no countdown but can be deleted again to retry it', () => {
    for (const status of ['stopping', 'removal_pending']) {
      expect(sandboxRowActions(status)).toEqual({
        showCountdown: false,
        canDelete: true,
      })
    }
  })

  test('a destroyed sandbox offers neither', () => {
    expect(sandboxRowActions('destroyed')).toEqual({
      showCountdown: false,
      canDelete: false,
    })
  })
})
