// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Minimal in-process ZIP writer (deflate, no ZIP64), so `temps drop` does not
 * depend on a `zip` binary being installed.
 */
import { createReadStream } from 'node:fs'
import { open } from 'node:fs/promises'
import { pipeline } from 'node:stream/promises'
import { createDeflateRaw, deflateRawSync } from 'node:zlib'

export interface ZipEntry {
  /** Path inside the archive, `/`-separated. */
  name: string
  data: Uint8Array
  /** Unix file mode (e.g. from `stat`), kept so executables stay executable. */
  mode?: number
  modified?: Date
}

const CRC_TABLE = (() => {
  const table = new Uint32Array(256)
  for (let n = 0; n < 256; n++) {
    let c = n
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
    table[n] = c >>> 0
  }
  return table
})()

/** CRC-32 of `data`; pass the previous result as `previous` to continue over more chunks. */
export function crc32(data: Uint8Array, previous = 0): number {
  let crc = (previous ^ 0xffffffff) >>> 0
  for (let i = 0; i < data.length; i++) {
    crc = (CRC_TABLE[(crc ^ data[i]!) & 0xff] as number) ^ (crc >>> 8)
  }
  return (crc ^ 0xffffffff) >>> 0
}

function dosDateTime(date: Date): { time: number; date: number } {
  // Outside what DOS can store, use the nearest boundary instant (a clamped
  // year alone could leave an invalid day such as Feb 29).
  if (date.getFullYear() < 1980) return { time: 0, date: (0 << 9) | (1 << 5) | 1 }
  if (date.getFullYear() > 2107) {
    return { time: (23 << 11) | (59 << 5) | 29, date: ((2107 - 1980) << 9) | (12 << 5) | 31 }
  }
  return {
    time: (date.getHours() << 11) | (date.getMinutes() << 5) | (date.getSeconds() >> 1),
    date: ((date.getFullYear() - 1980) << 9) | ((date.getMonth() + 1) << 5) | date.getDate(),
  }
}

const MAX_ZIP32 = 0xffffffff

export function createZip(entries: ZipEntry[]): Buffer {
  if (entries.length > 0xffff) {
    throw new Error(`Cannot build a zip with ${entries.length} files: the limit is 65535`)
  }
  const chunks: Buffer[] = []
  const central: Buffer[] = []
  let offset = 0
  for (const entry of entries) {
    const name = Buffer.from(entry.name, 'utf8')
    const raw = Buffer.from(entry.data.buffer, entry.data.byteOffset, entry.data.byteLength)
    const deflated = deflateRawSync(raw)
    const useDeflate = deflated.length < raw.length
    const body = useDeflate ? deflated : raw
    const method = useDeflate ? 8 : 0
    const crc = crc32(raw)
    const { time, date } = dosDateTime(entry.modified ?? new Date())
    if (raw.length > MAX_ZIP32 || offset + body.length > MAX_ZIP32) {
      throw new Error(`Cannot build a zip over 4 GiB (while adding "${entry.name}")`)
    }

    const local = Buffer.alloc(30)
    local.writeUInt32LE(0x04034b50, 0)
    local.writeUInt16LE(20, 4) // version needed
    local.writeUInt16LE(0x0800, 6) // UTF-8 names
    local.writeUInt16LE(method, 8)
    local.writeUInt16LE(time, 10)
    local.writeUInt16LE(date, 12)
    local.writeUInt32LE(crc, 14)
    local.writeUInt32LE(body.length, 18)
    local.writeUInt32LE(raw.length, 22)
    local.writeUInt16LE(name.length, 26)
    chunks.push(local, name, body)

    const header = Buffer.alloc(46)
    header.writeUInt32LE(0x02014b50, 0)
    header.writeUInt16LE((3 << 8) | 20, 4) // made by Unix
    header.writeUInt16LE(20, 6)
    header.writeUInt16LE(0x0800, 8)
    header.writeUInt16LE(method, 10)
    header.writeUInt16LE(time, 12)
    header.writeUInt16LE(date, 14)
    header.writeUInt32LE(crc, 16)
    header.writeUInt32LE(body.length, 20)
    header.writeUInt32LE(raw.length, 24)
    header.writeUInt16LE(name.length, 28)
    header.writeUInt32LE((((entry.mode ?? 0o100644) & 0xffff) << 16) >>> 0, 38)
    header.writeUInt32LE(offset, 42)
    central.push(header, name)
    offset += local.length + name.length + body.length
  }
  const centralSize = central.reduce((sum, b) => sum + b.length, 0)
  const end = Buffer.alloc(22)
  end.writeUInt32LE(0x06054b50, 0)
  end.writeUInt16LE(entries.length, 8)
  end.writeUInt16LE(entries.length, 10)
  end.writeUInt32LE(centralSize, 12)
  end.writeUInt32LE(offset, 16)
  return Buffer.concat([...chunks, ...central, end])
}

/** The part of a file handle `writeFully` needs. */
export interface Writable {
  write(buffer: Buffer, offset: number, length: number): Promise<{ bytesWritten: number }>
}

/**
 * Write all of `chunk`. A write may be partial, so continue with the unwritten
 * rest; a write that makes no progress throws instead of leaving a truncated file.
 */
export async function writeFully(handle: Writable, chunk: Buffer, label: string, position: number): Promise<void> {
  let written = 0
  while (written < chunk.length) {
    const { bytesWritten } = await handle.write(chunk, written, chunk.length - written)
    if (bytesWritten <= 0) {
      throw new Error(`Writing ${label} made no progress after ${position + written} bytes`)
    }
    written += bytesWritten
  }
}

export interface ZipFileEntry {
  /** Path inside the archive, `/`-separated. */
  name: string
  /** File to read; its contents are streamed, never held whole in memory. */
  path: string
  mode?: number
  modified?: Date
  /** Called with each chunk of the file as it goes into the archive. */
  onChunk?: (chunk: Buffer) => void
}

/**
 * Write a ZIP of files to `archivePath`, streaming each file through deflate
 * so memory stays bounded by the stream chunk size plus the central directory
 * (one small record per file). Sizes and CRC follow the data in a data
 * descriptor. Like `createZip`, no ZIP64.
 */
export async function writeZipFile(archivePath: string, entries: ZipFileEntry[]): Promise<void> {
  if (entries.length > 0xffff) {
    throw new Error(`Cannot build a zip with ${entries.length} files: the limit is 65535`)
  }
  const handle = await open(archivePath, 'w')
  try {
    const central: Buffer[] = []
    let offset = 0
    const write = async (chunk: Buffer): Promise<void> => {
      await writeFully(handle, chunk, archivePath, offset)
      offset += chunk.length
    }
    for (const entry of entries) {
      const name = Buffer.from(entry.name, 'utf8')
      const { time, date } = dosDateTime(entry.modified ?? new Date())
      const headerOffset = offset
      const local = Buffer.alloc(30)
      local.writeUInt32LE(0x04034b50, 0)
      local.writeUInt16LE(20, 4)
      local.writeUInt16LE(0x0808, 6) // UTF-8 names + data descriptor
      local.writeUInt16LE(8, 8) // deflate
      local.writeUInt16LE(time, 10)
      local.writeUInt16LE(date, 12)
      local.writeUInt16LE(name.length, 26)
      await write(local)
      await write(name)

      let crc = 0
      let size = 0
      let compressed = 0
      const input = createReadStream(entry.path)
      input.on('data', (chunk) => {
        const buf = chunk as Buffer
        crc = crc32(buf, crc)
        size += buf.length
        entry.onChunk?.(buf)
      })
      const deflate = createDeflateRaw()
      const piping = pipeline(input, deflate)
      const draining = (async () => {
        for await (const chunk of deflate) {
          const buf = chunk as Buffer
          compressed += buf.length
          await write(buf)
        }
      })()
      await Promise.all([piping, draining])
      if (size > MAX_ZIP32 || offset > MAX_ZIP32) {
        throw new Error(`Cannot build a zip over 4 GiB (while adding "${entry.name}")`)
      }

      const descriptor = Buffer.alloc(16)
      descriptor.writeUInt32LE(0x08074b50, 0)
      descriptor.writeUInt32LE(crc, 4)
      descriptor.writeUInt32LE(compressed, 8)
      descriptor.writeUInt32LE(size, 12)
      await write(descriptor)

      const header = Buffer.alloc(46)
      header.writeUInt32LE(0x02014b50, 0)
      header.writeUInt16LE((3 << 8) | 20, 4)
      header.writeUInt16LE(20, 6)
      header.writeUInt16LE(0x0808, 8)
      header.writeUInt16LE(8, 10)
      header.writeUInt16LE(time, 12)
      header.writeUInt16LE(date, 14)
      header.writeUInt32LE(crc, 16)
      header.writeUInt32LE(compressed, 20)
      header.writeUInt32LE(size, 24)
      header.writeUInt16LE(name.length, 28)
      header.writeUInt32LE((((entry.mode ?? 0o100644) & 0xffff) << 16) >>> 0, 38)
      header.writeUInt32LE(headerOffset, 42)
      central.push(header, name)
    }
    const centralOffset = offset
    let centralSize = 0
    for (const part of central) {
      await write(part)
      centralSize += part.length
    }
    const end = Buffer.alloc(22)
    end.writeUInt32LE(0x06054b50, 0)
    end.writeUInt16LE(entries.length, 8)
    end.writeUInt16LE(entries.length, 10)
    end.writeUInt32LE(centralSize, 12)
    end.writeUInt32LE(centralOffset, 16)
    await write(end)
  } finally {
    await handle.close()
  }
}
