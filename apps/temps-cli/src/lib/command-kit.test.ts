// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, spyOn, test } from 'bun:test'
import { confirmRisk, printFields } from './command-kit.js'
import * as prompts from '../ui/prompts.js'

/** The lines `printFields` writes, without the colour codes of the key labels. */
function printed(value: unknown): string[] {
  const lines: string[] = []
  const spy = spyOn(console, 'log').mockImplementation((...args: unknown[]) => {
    lines.push(...args.map(String).join(' ').split('\n'))
  })
  try {
    printFields(value)
  } finally {
    spy.mockRestore()
  }
  // eslint-disable-next-line no-control-regex
  return lines.map((line) => line.replace(/\x1b\[[0-9;]*m/g, ''))
}

test('a long nested value is printed as indented JSON under its key, not on one line', () => {
  const lines = printed({
    dsn_id: 3,
    status: { state: 'failing', last_error: 'the other tracker answered 401', failed_events: 12, since: '2026-12-01T10:00:00Z' },
  })
  expect(lines).toContain('  dsn_id: 3')
  expect(lines.some((line) => line.trimStart().startsWith('status:'))).toBe(true)
  expect(lines).toContain('      "state": "failing",')
  expect(lines).toContain('      "failed_events": 12,')
  expect(lines.some((line) => line.includes('{"state"'))).toBe(false)
})

test('a short nested value stays on its key line', () => {
  const lines = printed({ labels: ['bug', 'prod'] })
  expect(lines).toContain('  labels: ["bug","prod"]')
})

for (const json of [false, true]) {
  test(`declining a risky change exits 1 and says so on ${json ? 'stderr, keeping stdout for the JSON' : 'stdout'}`, async () => {
    const prompt = spyOn(prompts, 'promptConfirm').mockResolvedValue(false)
    const out = spyOn(console, 'log').mockImplementation(() => {})
    const err = spyOn(console, 'warn').mockImplementation(() => {})
    try {
      process.exitCode = 0
      expect(await confirmRisk(['Every node restarts.'], 'Continue?', false, json)).toBe(false)
      expect(process.exitCode).toBe(1)
      const says = (spy: typeof out) => spy.mock.calls.flat().join('\n').includes('Cancelled; nothing was changed.')
      expect({ stdout: says(out), stderr: says(err) }).toEqual({ stdout: !json, stderr: json })
      if (json) expect(out).not.toHaveBeenCalled()
    } finally {
      process.exitCode = 0
      for (const spy of [prompt, out, err]) spy.mockRestore()
    }
  })
}
