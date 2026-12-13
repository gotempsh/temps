// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { mkdtempSync, rmSync, writeFileSync, readFileSync } from 'node:fs'
import { spawnSync } from 'node:child_process'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { crc32, createZip } from './zip.js'

const dirs: string[] = []
afterEach(() => {
  for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
})

test('crc32 matches the standard check value', () => {
  expect(crc32(Buffer.from('123456789'))).toBe(0xcbf43926)
})

test('createZip round-trips through unzip, compressed and stored entries', () => {
  const dir = mkdtempSync(join(tmpdir(), 'temps-zip-test-'))
  dirs.push(dir)
  const big = Buffer.from('hello world\n'.repeat(500))
  const zip = createZip([
    { name: 'a/big.txt', data: big, mode: 0o100755 },
    { name: 'empty', data: new Uint8Array(0) },
    { name: 'ünï.txt', data: Buffer.from('x') },
  ])
  expect(zip.length).toBeLessThan(big.length)
  const path = join(dir, 'a.zip')
  writeFileSync(path, zip)
  const test = spawnSync('unzip', ['-tq', path], { encoding: 'utf8' })
  if (test.error) return // unzip not installed; structure checked by drop tests
  expect(test.status).toBe(0)
  const out = spawnSync('unzip', ['-p', path, 'a/big.txt'])
  expect(Buffer.compare(out.stdout, big)).toBe(0)
  expect(readFileSync(path).subarray(0, 4).toString('hex')).toBe('504b0304')
})

test('createZip of nothing is a valid empty archive', () => {
  expect(createZip([]).length).toBe(22)
})

test('clamps modification years to the DOS range', () => {
  for (const year of [1970, 2107, 2108, 2500]) {
    expect(() => createZip([{ name: 'a', data: Buffer.from('x'), modified: new Date(year, 5, 15) }])).not.toThrow()
  }
})

test('a date past the DOS range becomes a valid boundary date', () => {
  const zip = createZip([{ name: 'a', data: Buffer.from('x'), modified: new Date(2108, 1, 29) }])
  // local header: time at offset 10, date at offset 12
  expect(zip.readUInt16LE(12)).toBe(((2107 - 1980) << 9) | (12 << 5) | 31)
})
