// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { mkdtempSync, rmSync, writeFileSync, readFileSync } from 'node:fs'
import { spawnSync } from 'node:child_process'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { crc32, createZip, writeFully, writeZipFile } from './zip.js'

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

function decode(zip: Buffer): Date {
  const time = zip.readUInt16LE(10)
  const date = zip.readUInt16LE(12)
  const d = new Date(
    Date.UTC(1980 + (date >> 9), ((date >> 5) & 15) - 1, date & 31, time >> 11, (time >> 5) & 63, (time & 31) * 2)
  )
  // a valid calendar date round-trips unchanged
  expect(d.getUTCDate()).toBe(date & 31)
  expect(d.getUTCMonth()).toBe(((date >> 5) & 15) - 1)
  return d
}

test('dates outside the DOS range become the nearest boundary instant, always valid', () => {
  const at = (modified: Date) => decode(createZip([{ name: 'a', data: Buffer.from('x'), modified }]))
  expect(at(new Date(1970, 5, 1)).toISOString()).toBe('1980-01-01T00:00:00.000Z')
  expect(at(new Date(2108, 1, 29)).toISOString()).toBe('2107-12-31T23:59:58.000Z')
  expect(at(new Date(2500, 0, 1)).toISOString()).toBe('2107-12-31T23:59:58.000Z')
  // in range is kept
  expect(at(new Date(2024, 1, 29, 10, 20, 30)).toISOString()).toBe('2024-02-29T10:20:30.000Z')
})

test('writeZipFile streams files into an archive unzip accepts, with the right bytes and a running crc', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'temps-zip-stream-'))
  dirs.push(dir)
  const big = Buffer.from('streamed line\n'.repeat(200_000))
  writeFileSync(join(dir, 'big.txt'), big)
  writeFileSync(join(dir, 'empty'), '')
  const archive = join(dir, 'out.zip')
  await writeZipFile(archive, [
    { name: 'sub/big.txt', path: join(dir, 'big.txt'), mode: 0o100644 },
    { name: 'empty', path: join(dir, 'empty') },
  ])
  expect(crc32(Buffer.from('56789'), crc32(Buffer.from('1234')))).toBe(crc32(Buffer.from('123456789')))
  expect(readFileSync(archive).length).toBeLessThan(big.length)
  const check = spawnSync('unzip', ['-tq', archive], { encoding: 'utf8' })
  if (check.error) return // unzip not installed
  expect(check.status).toBe(0)
  const out = spawnSync('unzip', ['-p', archive, 'sub/big.txt'], { maxBuffer: 1 << 28 })
  expect(Buffer.compare(out.stdout, big)).toBe(0)
})

test('writeFully continues after a short write until every byte is written', async () => {
  const received: Buffer[] = []
  const handle = {
    async write(buffer: Buffer, offset: number, length: number) {
      const n = Math.min(3, length) // never more than 3 bytes per call
      received.push(Buffer.from(buffer.subarray(offset, offset + n)))
      return { bytesWritten: n }
    },
  }
  await writeFully(handle, Buffer.from('0123456789'), 'a.zip', 0)
  expect(Buffer.concat(received).toString()).toBe('0123456789')
})

test('writeFully fails when a write makes no progress, naming the file and position', async () => {
  let calls = 0
  const handle = {
    async write(_b: Buffer, _o: number, length: number) {
      calls++
      return { bytesWritten: calls === 1 ? Math.min(4, length) : 0 }
    },
  }
  await expect(writeFully(handle, Buffer.from('0123456789'), 'a.zip', 100)).rejects.toThrow('a.zip made no progress after 104 bytes')
})
