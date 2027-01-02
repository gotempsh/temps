// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** Shown where a replay starts after the newest line already on screen. */
export const REPLAY_GAP_LINE =
  'WARN Some lines written while the stream was closed are not shown here. Search them in History.'

const TIMESTAMP = /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d+))?Z(?:\s|$)/

/** Sortable form of the timestamp the server puts before a line, if any. */
function timestampKey(line: string): string | undefined {
  const match = TIMESTAMP.exec(line)
  // Runtimes differ in how many fraction digits they send.
  return match ? `${match[1]}.${(match[2] ?? '').padEnd(9, '0')}` : undefined
}

const STAMP_SHAPE = '0000-00-00T00:00:00'

/** Whether a piece of text ends before the timestamp it starts with does. */
function endsInsideTimestamp(piece: string): boolean {
  if (piece === '' || TIMESTAMP.test(piece)) return false
  const rest =
    piece.length < STAMP_SHAPE.length ? STAMP_SHAPE.slice(piece.length) : '.0'
  return TIMESTAMP.test(`${piece}${rest}Z`) || TIMESTAMP.test(`${piece}0Z`)
}

/** What the server itself writes into the stream: why it failed. */
const SERVER_MESSAGE = /^(?:ERROR: |\{.*"error":)/

export type ReplayVerdict = 'show' | 'repeated' | 'after-gap'

/**
 * Keeps one container's lines from repeating when its stream is reopened.
 *
 * Every socket starts by replaying the last `tail` lines, most of which are
 * already on screen. They are recognised by the timestamp the container
 * runtime gave them, so the buffer keeps its older lines and the reader keeps
 * their place. A replay that starts after the newest line seen means more was
 * written meanwhile than the tail holds: `after-gap` marks that line.
 */
export function createReplayFilter() {
  let newest = ''
  // Lines sharing the newest timestamp: one of them being known says nothing
  // about the others.
  let atNewest = new Set<string>()
  let replayLeft = 0
  let firstOfReplay = false
  let droppedLast = false
  let cutStamp = ''

  return {
    /**
     * The lines one frame completes, without their line ends. A stream relayed
     * from another node carries whatever the network read: several lines, or a
     * piece of one. A piece that ends inside its timestamp waits for the rest,
     * because until then nothing tells a new line from a replayed one.
     */
    linesOf(frame: string): string[] {
      const held = cutStamp
      cutStamp = ''
      const joined = held + frame
      // Something else came next, such as the server saying the stream failed.
      const continues =
        timestampKey(joined) !== undefined || endsInsideTimestamp(joined)
      const lines = (continues ? joined : `${held}\n${frame}`).split(/\r?\n/)
      if (endsInsideTimestamp(lines[lines.length - 1]!)) {
        cutStamp = lines.pop()!
      }
      return lines.filter((line) => line !== '')
    },
    /** A new socket is about to replay up to `tail` lines. */
    replayStarts(tail: number) {
      replayLeft = newest === '' ? 0 : tail
      firstOfReplay = replayLeft > 0
      droppedLast = false
      // The line it began is replayed whole.
      cutStamp = ''
    },
    verdict(line: string): ReplayVerdict {
      const key = timestampKey(line)
      if (key === undefined) {
        // The server's own messages carry no timestamp and are never a replay.
        // Anything else without one is the rest of the line before it, which a
        // stream relayed from another node can cut in two.
        return droppedLast && !SERVER_MESSAGE.test(line) ? 'repeated' : 'show'
      }
      droppedLast = false
      const first = firstOfReplay
      firstOfReplay = false
      if (replayLeft > 0) {
        // Bounded by the tail, so a host clock set back during the outage
        // cannot hide new lines for longer than one replay.
        replayLeft -= 1
        if (key < newest || (key === newest && atNewest.has(line))) {
          droppedLast = true
          return 'repeated'
        }
        if (key > newest) replayLeft = 0
      }
      if (key === newest) {
        atNewest.add(line)
      } else {
        newest = key
        atNewest = new Set([line])
      }
      return first && replayLeft === 0 ? 'after-gap' : 'show'
    },
    /** The buffer was cleared: nothing is on screen to repeat. */
    reset() {
      newest = ''
      atNewest = new Set()
      replayLeft = 0
      firstOfReplay = false
      droppedLast = false
      cutStamp = ''
    },
  }
}

export type ReplayFilter = ReturnType<typeof createReplayFilter>
