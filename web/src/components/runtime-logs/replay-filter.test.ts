// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { createReplayFilter } from './replay-filter'

const at = (second: number, text = `line ${second}`, fraction = '000000000') =>
  `2026-01-01T00:00:${String(second).padStart(2, '0')}.${fraction}Z ${text}`

/** The lines left on screen, with `|` where lines may be missing. */
function shown(
  filter: ReturnType<typeof createReplayFilter>,
  lines: string[]
): string[] {
  return lines.flatMap((line) => {
    const verdict = filter.verdict(line)
    if (verdict === 'repeated') return []
    return verdict === 'after-gap' ? ['|', line] : [line]
  })
}

test('a first connection shows everything', () => {
  const filter = createReplayFilter()
  filter.replayStarts(100)
  expect(shown(filter, [at(1), at(2)])).toEqual([at(1), at(2)])
})

test('a reopened stream adds only the lines written meanwhile', () => {
  const filter = createReplayFilter()
  filter.replayStarts(100)
  shown(filter, [at(1), at(2), at(3)])
  filter.replayStarts(100)
  expect(shown(filter, [at(2), at(3), at(4), at(5)])).toEqual([at(4), at(5)])
  // And again, after nothing new was written.
  filter.replayStarts(100)
  expect(shown(filter, [at(4), at(5)])).toEqual([])
})

test('lines sharing the newest timestamp are told apart by their text', () => {
  const filter = createReplayFilter()
  shown(filter, [at(1), at(2, 'a')])
  filter.replayStarts(100)
  expect(shown(filter, [at(2, 'a'), at(2, 'b'), at(3)])).toEqual([
    at(2, 'b'),
    at(3),
  ])
})

test('identical lines at the same instant while live are all kept', () => {
  const filter = createReplayFilter()
  expect(shown(filter, [at(1, 'tick'), at(1, 'tick')])).toHaveLength(2)
})

test('fractions of different length compare by value', () => {
  const filter = createReplayFilter()
  shown(filter, [at(1, 'x', '5')])
  filter.replayStarts(100)
  expect(shown(filter, [at(1, 'x', '45'), at(1, 'y', '500000001')])).toEqual([
    at(1, 'y', '500000001'),
  ])
})

test('a replay that starts after the newest line says lines may be missing', () => {
  const filter = createReplayFilter()
  shown(filter, [at(1)])
  filter.replayStarts(2)
  expect(shown(filter, [at(8), at(9), at(10)])).toEqual([
    '|',
    at(8),
    at(9),
    at(10),
  ])
})

test("the server's own messages pass and do not count as the replay's start", () => {
  const filter = createReplayFilter()
  shown(filter, [at(1)])
  filter.replayStarts(100)
  const error = '{"error":"Failed to get container logs"}'
  expect(shown(filter, [error, at(1), at(2)])).toEqual([error, at(2)])
})

test('the second half of a line cut in two goes with the first', () => {
  const filter = createReplayFilter()
  shown(filter, [at(1, 'long line'), at(2)])
  filter.replayStarts(100)
  expect(
    shown(filter, [
      at(1, 'long'),
      ' line',
      at(2),
      '{"detail":"no such container","error":"Failed"}',
      'ERROR: stream reset',
      at(3, 'long'),
      ' line',
    ])
  ).toEqual([
    '{"detail":"no such container","error":"Failed"}',
    'ERROR: stream reset',
    at(3, 'long'),
    ' line',
  ])
})

test('a clock set back hides at most one tail of lines', () => {
  const filter = createReplayFilter()
  shown(filter, [at(50)])
  filter.replayStarts(3)
  expect(shown(filter, [at(10), at(11), at(12), at(13), at(14)])).toEqual([
    at(13),
    at(14),
  ])
})

test('a cleared buffer shows the same lines again', () => {
  const filter = createReplayFilter()
  shown(filter, [at(1), at(2)])
  filter.reset()
  filter.replayStarts(100)
  expect(shown(filter, [at(1), at(2)])).toEqual([at(1), at(2)])
})
