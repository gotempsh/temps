// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, describe, expect, test } from 'bun:test'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { openFile } from './files.js'

describe.skipIf(process.platform === 'win32')('openFile on a pipe', () => {
  const dir = mkdtempSync(join(tmpdir(), 'temps-files-'))
  afterAll(() => rmSync(dir, { recursive: true, force: true }))

  function makePipe(name: string): string {
    const path = join(dir, name)
    expect(Bun.spawnSync(['mkfifo', path]).exitCode).toBe(0)
    return path
  }

  test('reads it to its end, in order', async () => {
    const pipe = makePipe('whole')
    const writer = Bun.spawn(['sh', '-c', 'seq 1 100000 > "$0"', pipe])
    try {
      const expected = Array.from({ length: 100_000 }, (_, i) => `${i + 1}\n`).join('')
      expect((await (await openFile(pipe))!.text()) === expected).toBe(true)
    } finally {
      writer.kill()
    }
  }, 30_000)

  // A read left waiting would keep the process from ending until the writer does.
  test('is done with it once it is over the limit, even when the writer keeps it open', async () => {
    const pipe = makePipe('open')
    const writer = Bun.spawn(['sh', '-c', 'exec 3> "$0"; printf 0123456789 >&3; read -r line; printf more >&3', pipe], {
      stdin: 'pipe',
      stderr: 'ignore',
    })
    try {
      expect(await (await openFile(pipe, 8))!.text()).toBe('012345678')
      // The writer waited for this line, and now finds that nobody reads the pipe.
      writer.stdin.write('\n')
      await writer.stdin.end()
      await writer.exited
      expect(writer.signalCode ?? writer.exitCode).not.toBe(0)
    } finally {
      writer.kill()
    }
  }, 30_000)
})
