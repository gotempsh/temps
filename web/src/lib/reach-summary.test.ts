// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { isLocalOnlyAddress, reachNote, reachStatus } from './reach-summary'

test('a reach summary is said in words, with the reason it gave', () => {
  expect(
    reachStatus({ state: 'reachable', reachable: 2, total: 2 })
  ).toMatchObject({ tone: 'ok', label: 'Reachable' })

  const partly = reachStatus({
    state: 'partly_reachable',
    reachable: 1,
    total: 2,
    reason: 'shop.example.com has no DNS record.',
  })
  expect(partly).toMatchObject({ tone: 'warn', label: '1 of 2 reachable' })
  expect(partly?.detail).toContain('shop.example.com has no DNS record.')

  expect(
    reachStatus({ state: 'not_reachable', reachable: 0, total: 1 })
  ).toMatchObject({ tone: 'bad', label: 'Not reachable' })
})

test('an app with only a local address is not a failure', () => {
  const local = reachStatus({ state: 'local_only', reachable: 0, total: 1 })
  expect(local).toMatchObject({ tone: 'idle', label: 'This computer only' })
  expect(local?.detail).toContain('Add a domain')
})

test('nothing is claimed about an app reachability has not judged', () => {
  expect(reachStatus(undefined)).toBeUndefined()
  expect(reachStatus(null)).toBeUndefined()
  expect(
    reachStatus({ state: 'unknown', reachable: 0, total: 1 })
  ).toBeUndefined()
  // A state a newer server adds is not guessed at either.
  expect(
    reachStatus({ state: 'something_new', reachable: 0, total: 1 })
  ).toBeUndefined()
})

test('the second status is only said when there is something to say', () => {
  expect(
    reachNote({ state: 'reachable', reachable: 1, total: 1 })
  ).toBeUndefined()
  expect(
    reachNote({ state: 'not_reachable', reachable: 0, total: 1 })?.label
  ).toBe('not reachable')
  expect(
    reachNote({ state: 'partly_reachable', reachable: 1, total: 3 })?.label
  ).toBe('1 of 3 reachable')
  expect(
    reachNote({ state: 'local_only', reachable: 0, total: 1 })?.label
  ).toBe('this computer only')
})

test('local names are the ones that only open on this computer', () => {
  for (const local of [
    'localhost',
    'shop-production.localho.st',
    'LOCALHO.ST.',
    'app.localhost',
  ])
    expect(isLocalOnlyAddress(local)).toBe(true)
  for (const other of [
    'shop.example.com',
    'notlocalho.st',
    'localhost.example.com',
  ])
    expect(isLocalOnlyAddress(other)).toBe(false)
})
