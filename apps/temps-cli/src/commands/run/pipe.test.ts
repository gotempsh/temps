// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, describe, expect, test } from 'bun:test'
import { spawn, spawnSync } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import {
  encodeFrame,
  encodeOutputFrame,
  encodeStdin,
  FRAME_EXIT,
  FRAME_STDERR,
  FRAME_STDIN_EOF,
  FRAME_STDOUT,
  FrameDecoder,
  MAX_FRAME_PAYLOAD,
  PIPE_HELPER,
  pipeHelper,
  splitBytes,
  stuff,
  Unstuffer,
} from './pipe.js'

describe('frames', () => {
  test('stdin is split into frames no bigger than the cap', () => {
    const data = randomBytes(MAX_FRAME_PAYLOAD * 2 + 10)
    const frames = encodeStdin(data)
    expect(frames).toHaveLength(3)
    for (const f of frames) expect(f.length).toBeLessThanOrEqual(MAX_FRAME_PAYLOAD + 5)
    // Client → sandbox frames are not stuffed: read them back as the helper does.
    const payloads = frames.map((f) => {
      expect(f[0]).toBe(0x44)
      expect(f.readUInt32BE(1)).toBe(f.length - 5)
      return f.subarray(5)
    })
    expect(Buffer.concat(payloads).equals(data)).toBe(true)
  })

  test('the decoder reassembles frames split at every byte', () => {
    const wire = Buffer.concat([
      encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('out')),
      encodeOutputFrame(FRAME_EXIT, 1, Buffer.from('0')),
    ])
    const dec = new FrameDecoder()
    const got = []
    for (const byte of wire) got.push(...dec.push(Buffer.from([byte])))
    expect(got.map((f) => [String.fromCharCode(f.type), f.payload.toString()])).toEqual([
      ['O', 'out'],
      ['X', '0'],
    ])
    expect(dec.pending).toBe(0)
  })

  test('an absurd length is rejected instead of buffered', () => {
    const bad = Buffer.from([FRAME_STDOUT, 0, 0, 0, 0, 0x7f, 0xff, 0xff, 0xff])
    expect(() => new FrameDecoder().push(bad)).toThrow(/output was lost/)
  })

  test('a missing frame is reported as lost output, not passed on', () => {
    const dec = new FrameDecoder()
    expect(dec.push(encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('{"a":1}\n')))).toHaveLength(1)
    // Frame 1 was dropped on the way.
    expect(() => dec.push(encodeOutputFrame(FRAME_STDOUT, 2, Buffer.from('{"c":3}\n')))).toThrow(
      /expected frame 1, got 2/,
    )
  })

  test('bytes lost mid-frame are caught at the next header', () => {
    const whole = Buffer.concat([
      encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('x'.repeat(100))),
      encodeOutputFrame(FRAME_STDOUT, 1, Buffer.from('y'.repeat(100))),
    ])
    // Drop 40 bytes from the middle of the first frame's payload.
    const damaged = Buffer.concat([whole.subarray(0, 30), whole.subarray(70)])
    expect(() => new FrameDecoder().push(damaged)).toThrow(/output was lost/)
  })

  test('stuffing removes every 0xFE and unstuffing restores the bytes, split anywhere', () => {
    const data = Buffer.concat([Buffer.from([0xfe, 0xfd, 0xfd, 0x01, 0xfe]), randomBytes(4096)])
    const stuffed = stuff(data)
    expect(stuffed.includes(0xfe)).toBe(false)
    const u = new Unstuffer()
    const parts: Buffer[] = []
    for (const byte of stuffed) parts.push(u.push(Buffer.from([byte])))
    expect(Buffer.concat(parts).equals(data)).toBe(true)
  })

  test('a stray escape is reported, not guessed at', () => {
    expect(() => new Unstuffer().push(Buffer.from([0xfd, 0x07]))).toThrow(/malformed/)
  })

  test('splitBytes keeps TTY writes under the cap', () => {
    expect(splitBytes(Buffer.alloc(MAX_FRAME_PAYLOAD + 1)).map((b) => b.length)).toEqual([MAX_FRAME_PAYLOAD, 1])
  })
})

const hasPerl = spawnSync('perl', ['-e', '1']).status === 0
const dir = mkdtempSync(join(tmpdir(), 'temps-run-pipe-'))
const helper = join(dir, 'pipe.pl')
writeFileSync(helper, PIPE_HELPER)
/** The same helper with a 1-second cut-off. */
const quickHelper = join(dir, 'pipe-quick.pl')
writeFileSync(quickHelper, pipeHelper(1))
const patientHelper = join(dir, 'pipe-patient.pl')
writeFileSync(patientHelper, pipeHelper(5))
afterAll(() => rmSync(dir, { recursive: true, force: true }))

interface Run {
  stdout: Buffer
  stderr: Buffer
  exit: string | null
  status: number | null
  ms: number
  /** What the helper wrote outside frames: in the sandbox that would corrupt the stream. */
  raw: string
  /** Everything the helper wrote to the terminal. */
  wire: Buffer
}

/** Run the helper as the sandbox would, feeding it `input` frames. */
function runHelper(
  argv: string[],
  input: Buffer[],
  timeoutMs = 10_000,
  stall?: { afterBytes: number; ms: number },
  script = helper,
): Promise<Run> {
  return new Promise((resolve, reject) => {
    const started = Date.now()
    const child = spawn('perl', [script, ...argv], { stdio: ['pipe', 'pipe', 'pipe'] })
    let raw = ''
    child.stderr.on('data', (c: Buffer) => (raw += c.toString()))
    const dec = new FrameDecoder()
    const out: Buffer[] = []
    const err: Buffer[] = []
    let exit: string | null = null
    const timer = setTimeout(() => {
      child.kill('SIGKILL')
      reject(new Error('helper did not finish'))
    }, timeoutMs)
    const wire: Buffer[] = []
    let received = 0
    child.stdout.on('data', (chunk: Buffer) => {
      wire.push(chunk)
      received += chunk.length
      // A slow client: once, stop reading the helper for a while.
      if (stall && received >= stall.afterBytes) {
        const ms = stall.ms
        stall = undefined
        child.stdout.pause()
        setTimeout(() => child.stdout.resume(), ms)
      }
      for (const f of dec.push(chunk)) {
        if (f.type === FRAME_STDOUT) out.push(f.payload)
        else if (f.type === FRAME_STDERR) err.push(f.payload)
        else if (f.type === FRAME_EXIT) exit = f.payload.toString()
      }
    })
    child.on('close', (status) => {
      clearTimeout(timer)
      resolve({ stdout: Buffer.concat(out), stderr: Buffer.concat(err), exit, status, ms: Date.now() - started, raw, wire: Buffer.concat(wire) })
    })
    // The PTY in the sandbox stays open; only an E frame ends the input.
    for (const b of input) child.stdin.write(b)
  })
}

describe.skipIf(!hasPerl)('pipe helper', () => {
  test('an E frame closes the program stdin, so a filter finishes', async () => {
    const r = await runHelper(['cat'], [...encodeStdin(Buffer.from('hello\n')), encodeFrame(FRAME_STDIN_EOF)])
    expect(r.stdout.toString()).toBe('hello\n')
    expect(r.exit).toBe('0')
    expect(r.status).toBe(0)
    expect(r.raw).toBe('')
  })

  test('stderr stays out of stdout, and the exit status comes back', async () => {
    const r = await runHelper(['sh', '-c', 'echo out; echo err >&2; exit 3'], [encodeFrame(FRAME_STDIN_EOF)])
    expect(r.stdout.toString()).toBe('out\n')
    expect(r.stderr.toString()).toBe('err\n')
    expect(r.exit).toBe('3')
    expect(r.status).toBe(3)
  })

  test('binary stdin larger than the buffers round-trips unchanged', async () => {
    const data = randomBytes(3 * 1024 * 1024)
    const r = await runHelper(['cat'], [...encodeStdin(data), encodeFrame(FRAME_STDIN_EOF)], 30_000)
    expect(r.stdout.equals(data)).toBe(true)
    expect(r.exit).toBe('0')
    // Older terminal agents end the session on a chunk starting with 0xFE.
    expect(r.wire.includes(0xfe)).toBe(false)
  })

  test('a program that cannot start reports 127 on stderr', async () => {
    const r = await runHelper(['temps-run-no-such-program'], [])
    expect(r.exit).toBe('127')
    expect(r.stderr.toString()).toContain('cannot run temps-run-no-such-program')
    expect(r.raw).toBe('')
  })

  test('a program that closes its output early still gets its stdin and its end', async () => {
    const r = await runHelper(
      ['sh', '-c', 'exec 1>&- 2>&-; cat > /dev/null; exit 3'],
      [...encodeStdin(Buffer.from('input the program reads after closing its output\n')), encodeFrame(FRAME_STDIN_EOF)],
    )
    expect(r.exit).toBe('3')
  })

  test('death by signal is reported as 128+N', async () => {
    const r = await runHelper(['sh', '-c', 'kill -TERM $$'], [])
    expect(r.exit).toBe('143')
  })

  test('a background child holding stdout open does not keep the session alive', async () => {
    const r = await runHelper(['sh', '-c', 'sleep 30 & echo started'], [])
    expect(r.stdout.toString()).toBe('started\n')
    expect(r.exit).toBe('0')
    expect(r.ms).toBeLessThan(5000)
  })

  test('a slow reader still gets output that was flowing when the program exited', async () => {
    // The program exits at once; output it started keeps coming for a while,
    // and the client stops reading for longer than the idle second.
    const r = await runHelper(['sh', '-c', '(sleep 0.3; head -c 4194304 /dev/zero | tr "\\0" x) & exit 0'], [], 20_000, {
      afterBytes: 1024 * 1024,
      ms: 2500,
    })
    expect(r.stdout.length).toBe(4194304)
    expect(r.exit).toBe('0')
  })

  test('the shipped helper has a fixed 30-second cut-off that the environment cannot change', () => {
    expect(PIPE_HELPER).toContain('my $DRAIN_CAP = 30;')
    expect(PIPE_HELPER).not.toContain('$ENV{')
    expect(() => pipeHelper(-1)).toThrow('at least 1')
    expect(() => pipeHelper(0.5)).toThrow('whole number')
  })

  test('time blocked on a slow reader does not count toward the cut-off', async () => {
    // A reader that stops, at the first byte, for longer than the whole cap.
    // The output is small so that, apart from that stop, relaying it fits in
    // the cap on a busy machine too, but larger than the pipes in between can
    // hold, so the helper has to block on the reader.
    const size = 1024 * 1024
    const r = await runHelper(
      ['sh', '-c', `(head -c ${size} /dev/zero | tr "\\0" x) & exit 0`],
      [],
      30_000,
      { afterBytes: 1, ms: 6000 },
      patientHelper,
    )
    expect(r.stdout.length).toBe(size)
    expect(r.stderr.toString()).not.toContain('cut off')
    expect(r.exit).toBe('0')
  }, 40_000)

  test('a process left writing after the program exits is still cut off', async () => {
    const r = await runHelper(['sh', '-c', '(while :; do echo tick; sleep 0.1; done) & exit 0'], [], 20_000, undefined, quickHelper)
    expect(r.stderr.toString()).toContain('cut off 1s after it exited')
    expect(r.exit).toBe('0')
  })

  test('TERM sent to the helper reaches the program', async () => {
    const started = Date.now()
    const child = spawn('perl', [helper, 'sleep', '30'], { stdio: ['pipe', 'pipe', 'inherit'] })
    const frames: Buffer[] = []
    child.stdout.on('data', (c: Buffer) => frames.push(c))
    await new Promise((r) => setTimeout(r, 300))
    child.kill('SIGTERM')
    const status = await new Promise<number | null>((r) => child.on('close', r))
    const exit = new FrameDecoder().push(Buffer.concat(frames)).find((f) => f.type === FRAME_EXIT)
    expect(exit?.payload.toString()).toBe('143')
    expect(status).toBe(143)
    expect(Date.now() - started).toBeLessThan(5000)
  })
})
