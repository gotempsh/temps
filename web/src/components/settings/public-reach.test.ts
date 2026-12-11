// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  measurementVerdict,
  observerBody,
  observerUrlSchema,
  portHeadline,
} from './public-reach'

test('only an https observer URL or an empty field is accepted', () => {
  expect(
    observerUrlSchema.safeParse({
      observer_url: 'https://observer.example.com',
    }).success
  ).toBe(true)
  expect(observerUrlSchema.safeParse({ observer_url: '' }).success).toBe(true)
  expect(
    observerUrlSchema.safeParse({ observer_url: 'http://observer.example.com' })
      .success
  ).toBe(false)
  expect(
    observerUrlSchema.safeParse({ observer_url: 'https://' }).success
  ).toBe(false)
})

test('an empty field clears the observer', () => {
  expect(observerBody({ observer_url: '  ' })).toEqual({ observer_url: null })
  expect(observerBody({ observer_url: ' https://o.example.com ' })).toEqual({
    observer_url: 'https://o.example.com',
  })
})

test('each port state has its own headline', () => {
  expect(portHeadline(80, 'reachable')).toBe('Port 80 reachable')
  expect(portHeadline(443, 'not_reachable')).toBe('Port 443 not reachable')
  expect(portHeadline(443, 'unmeasured')).toBe('Port 443 not measured')
})

test('a port the observer could not measure makes the result incomplete, never unreachable', () => {
  const port = (state: 'reachable' | 'not_reachable' | 'unmeasured') => ({
    state,
  })
  expect(
    measurementVerdict({
      measured: true,
      ports: [port('reachable'), port('reachable')],
    })
  ).toBe('reachable')
  expect(
    measurementVerdict({
      measured: true,
      ports: [port('reachable'), port('unmeasured')],
    })
  ).toBe('incomplete')
  expect(measurementVerdict({ measured: true, ports: [] })).toBe('incomplete')
  // A definite negative is reported even when another port was not measured.
  expect(
    measurementVerdict({
      measured: true,
      ports: [port('not_reachable'), port('unmeasured')],
    })
  ).toBe('not_reachable')
  expect(
    measurementVerdict({
      measured: false,
      ports: [port('unmeasured'), port('unmeasured')],
    })
  ).toBe('unmeasured')
})
