// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, spyOn, test } from 'bun:test'
import { existsSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { makeTemporaryDirectory } from './temporary-directory.js'

const SIGNALS: NodeJS.Signals[] = ['SIGINT', 'SIGTERM', 'SIGHUP']
const listeners = () => ['exit', ...SIGNALS].map((event) => process.listenerCount(event))

test('is removed with its contents, and leaves no listener behind', async () => {
  const before = listeners()
  const directory = await makeTemporaryDirectory('temps-directory-test-')
  writeFileSync(join(directory.path, 'file'), 'x')
  directory.remove()
  expect(existsSync(directory.path)).toBe(false)
  expect(listeners()).toEqual(before)
  // Once more is harmless.
  directory.remove()
})

test.each(SIGNALS.map((signal) => [signal]))('%s removes it and then ends the process with that same signal', async (signal) => {
  const kill = spyOn(process, 'kill').mockImplementation(() => true)
  try {
    const directory = await makeTemporaryDirectory('temps-directory-test-')
    const other = await makeTemporaryDirectory('temps-directory-test-')
    other.remove()
    // As the spinner reports Ctrl+C: without the name of the signal.
    process.emit(signal)
    expect(existsSync(directory.path)).toBe(false)
    expect(kill.mock.calls).toEqual([[process.pid, signal]])
  } finally {
    kill.mockRestore()
  }
})
