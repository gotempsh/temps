// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  extentDetail,
  extentLabel,
  isLocalOnlyAddress,
  isOnServerComputer,
  reachNote,
  reachStatus,
  shortReachLabel,
} from './reach-summary'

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
  const local = reachStatus(
    { state: 'local_only', reachable: 0, total: 1 },
    true
  )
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
    reachNote({ state: 'local_only', reachable: 0, total: 1 }, true)?.label
  ).toBe('this computer only')
  // Read from another computer, "this computer" would be the wrong one.
  expect(
    reachNote({ state: 'local_only', reachable: 0, total: 1 }, false)?.label
  ).toBe('the server only')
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

test('an address on the network is reachable, and says how far', () => {
  for (const state of ['unknown', 'not_reachable']) {
    const inside = {
      state,
      reachable: 0,
      total: 1,
      internal: 1,
      extent: 'network' as const,
    }
    expect(reachStatus(inside)).toMatchObject({
      tone: 'ok',
      label: 'Reachable on your network',
    })
    expect(reachStatus(inside)?.detail).toContain(
      'VPN clients were not checked'
    )
    expect(reachNote(inside)?.label).toBe('reachable on your network')
  }
})

test('an address on the server only is no use from another computer', () => {
  const local = {
    state: 'local_only',
    reachable: 0,
    total: 1,
    internal: 1,
    extent: 'this_computer' as const,
  }
  expect(reachStatus(local, true)).toMatchObject({
    tone: 'ok',
    label: 'Reachable on this computer',
  })
  expect(reachStatus(local, false)).toMatchObject({
    tone: 'idle',
    label: 'Reachable on the server only',
  })
  expect(extentLabel('this_computer', false)).not.toContain('your network')
})

test('says others were not checked, never that nobody else can open it', () => {
  for (const onServer of [true, false]) {
    const detail = extentDetail('this_computer', onServer)
    expect(detail).toContain('not checked')
    expect(detail).not.toMatch(/nowhere else|not on yours|\bonly\b/)
  }
})

test('an app that lost the internet is broken, whatever still opens', () => {
  const lost = {
    state: 'unknown',
    reachable: 0,
    total: 1,
    internal: 1,
    extent: 'network' as const,
    lost_internet: true,
    reason: 'DNS points it at a private address.',
  }
  expect(reachStatus(lost)).toMatchObject({
    tone: 'bad',
    label: 'Not reachable from the internet',
  })
  expect(reachStatus(lost)?.detail).toContain('Reachable on your network.')
  expect(reachStatus(lost)?.detail).toContain('DNS points it')
})

test('a lost address is said while another still lets the internet in', () => {
  // The lost one opens on the server only, so the count leaves it out.
  const lost = {
    state: 'reachable',
    reachable: 1,
    total: 1,
    internal: 0,
    extent: 'internet' as const,
    lost_internet: true,
    reason: null,
  }
  expect(reachStatus(lost)).toMatchObject({
    tone: 'warn',
    label: 'Partly reachable',
  })
  expect(reachNote(lost)?.detail).toContain(
    'was open from the internet and no longer is'
  )
  expect(reachNote({ ...lost, lost_internet: false })).toBeUndefined()
})

test('addresses are counted for the people each is for', () => {
  // One public, one internal, both open: nothing is wrong.
  const both = {
    state: 'partly_reachable',
    reachable: 1,
    total: 2,
    internal: 1,
    extent: 'internet' as const,
  }
  expect(reachNote(both)).toBeUndefined()
  // Unless the internal one used to be public.
  expect(reachNote({ ...both, lost_internet: true })).toMatchObject({
    tone: 'warn',
    label: '1 of 2 reachable',
  })
  // One opens on the network, and one is broken for everyone.
  expect(
    reachStatus({
      state: 'not_reachable',
      reachable: 0,
      total: 2,
      internal: 1,
      extent: 'network',
      reason: 'shop.example.com has no DNS record.',
    })
  ).toMatchObject({ tone: 'warn', label: '1 of 2 reachable on your network' })
})

test('this computer is the server only when the console was opened at a local name', () => {
  for (const host of [
    'localhost',
    '127.0.0.1',
    '127.4.0.1',
    '[::1]',
    'temps.localho.st',
  ])
    expect(isOnServerComputer(host)).toBe(true)
  for (const host of [
    '192.168.1.20',
    'temps.example.com',
    '127.0.0.1.example.com',
    '',
  ])
    expect(isOnServerComputer(host)).toBe(false)
})

test('a narrow row says how far an app reaches in fewer words, and never less', () => {
  expect(shortReachLabel('Reachable on your network')).toBe('On your network')
  expect(shortReachLabel('Reachable on the server only')).toBe('Server only')
  expect(shortReachLabel('Not reachable from the internet')).toBe(
    'Not reachable'
  )
  expect(shortReachLabel('Live')).toBe('Live')
})

test('a network-only summary never claims the internet, nor hides a broken address', () => {
  // A private address that works, and one that opens on the network.
  const network = {
    state: 'partly_reachable',
    reachable: 1,
    total: 2,
    internal: 1,
    extent: 'network' as const,
  }
  expect(reachStatus(network)).toMatchObject({
    tone: 'ok',
    label: 'Reachable on your network',
  })
  expect(reachStatus(network)?.detail).not.toContain('from the internet, and')
  // A private address that works, beside a public one that is broken.
  for (const state of ['partly_reachable', 'unknown']) {
    const broken = {
      ...network,
      state,
      internal: 0,
      reason: 'shop.example.com has no DNS record.',
    }
    expect(reachStatus(broken)).toMatchObject({
      tone: 'warn',
      label: '1 of 2 reachable on your network',
    })
    expect(reachStatus(broken)?.detail).toContain('no DNS record')
  }
  // `reachable` counts private addresses too, so it is no internet count.
  const mixed = reachStatus({
    ...network,
    total: 3,
    reachable: 2,
    extent: 'internet',
  })
  expect(mixed).toMatchObject({ tone: 'ok', label: 'Reachable' })
  expect(mixed?.detail).toContain('1 of 3 on your network only')
  expect(mixed?.detail).not.toContain('2 ')
})

test('a local address that opens does not hide a broken one beside it', () => {
  const broken = {
    state: 'not_reachable',
    reachable: 0,
    total: 1,
    internal: 0,
    extent: 'this_computer' as const,
    reason: 'shop.example.com has no DNS record.',
  }
  for (const onServer of [true, false]) {
    expect(reachStatus(broken, onServer)).toMatchObject({
      tone: 'bad',
      label: 'Not reachable',
    })
    expect(reachStatus(broken, onServer)?.detail).toContain('no DNS record')
  }
})

test('a local address that opens is no success while the others are undecided', () => {
  const undecided = {
    state: 'unknown',
    reachable: 0,
    total: 2,
    internal: 0,
    extent: 'this_computer' as const,
    reason: 'shop.example.com has no DNS record.',
  }
  for (const onServer of [true, false]) {
    for (const said of [
      reachStatus(undecided, onServer),
      reachNote(undecided, onServer),
    ]) {
      expect(said?.tone).toBe('idle')
      expect(said?.detail).toContain('no DNS record')
    }
  }
  // An app with no other address is one that simply works here.
  expect(
    reachStatus({ ...undecided, state: 'local_only', total: 1 }, true)
  ).toMatchObject({ tone: 'ok', label: 'Reachable on this computer' })
})
