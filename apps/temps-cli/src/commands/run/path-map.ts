// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Rewrites one path prefix into another in a byte stream.
 *
 * The sandbox keeps the workspace at its own work dir, not at the absolute
 * path it has on the caller's machine. Tools that drive an agent over stdio
 * speak in absolute paths: Paseo starts Codex's app-server and passes each
 * thread's directory as the *local* path, and Claude's `stream-json` reports
 * tool calls with *sandbox* paths. In piped mode `temps run` therefore maps
 * the local root to the sandbox root on the way in and back on the way out,
 * so each side only ever sees paths that exist for it.
 *
 * Only whole occurrences of `from` are replaced: preceded by a non-path
 * byte (so `/private/tmp/repo` is not touched when mapping `/tmp/repo`) and
 * followed by a path boundary (`/`, a quote, whitespace, …), so a sibling
 * like `/repo-old` is left alone when mapping `/repo`. A match split across
 * two chunks is still found: the tail that could start a match is held back
 * until the next chunk (or `flush`).
 */
export class PathRewriter implements StreamRewriter {
  private readonly from: Buffer
  private readonly to: Buffer
  private carry: Buffer = Buffer.alloc(0)
  /** Last byte already emitted, for the boundary check before a match. */
  private lastByte = -1

  constructor(from: string, to: string) {
    this.from = Buffer.from(from, 'utf8')
    this.to = Buffer.from(to, 'utf8')
  }

  /** Feed a chunk; returns what can be emitted now. */
  push(chunk: Buffer): Buffer {
    if (this.from.length === 0 || this.from.equals(this.to)) return chunk
    const data = this.carry.length ? Buffer.concat([this.carry, chunk]) : chunk
    const out: Buffer[] = []
    let start = 0
    let i = data.indexOf(this.from, start)
    while (i !== -1) {
      const end = i + this.from.length
      if (end >= data.length) break // need the next byte to see the boundary
      const before = i > 0 ? data[i - 1]! : this.lastByte
      if (isBoundary(data[end]!) && !isPathByte(before)) {
        out.push(data.subarray(start, i), this.to)
        start = end
        i = data.indexOf(this.from, start)
      } else {
        i = data.indexOf(this.from, i + 1)
      }
    }
    // Hold back a tail that could be the start of a match (or a match
    // waiting for its boundary byte).
    const keep = Math.min(this.from.length, data.length - start)
    let holdFrom = data.length
    for (let k = keep; k > 0; k--) {
      const tail = data.subarray(data.length - k)
      if (this.from.subarray(0, k).equals(tail) || (k === this.from.length && tail.equals(this.from))) {
        holdFrom = data.length - k
        break
      }
    }
    out.push(data.subarray(start, holdFrom))
    if (holdFrom > 0) this.lastByte = data[holdFrom - 1]!
    this.carry = Buffer.from(data.subarray(holdFrom))
    return Buffer.concat(out)
  }

  /** Emit whatever is held back; a full match at the very end counts. */
  flush(): Buffer {
    const rest = this.carry
    this.carry = Buffer.alloc(0)
    const whole = this.from.length > 0 && rest.equals(this.from) && !isPathByte(this.lastByte)
    return whole ? Buffer.from(this.to) : rest
  }
}

/** Anything that rewrites a byte stream chunk by chunk. */
export interface StreamRewriter {
  push(chunk: Buffer): Buffer
  flush(): Buffer
}

/** Several rewriters applied in order (longest `from` first is the caller's job). */
export class RewriteChain implements StreamRewriter {
  constructor(private readonly steps: PathRewriter[]) {}

  push(chunk: Buffer): Buffer {
    return this.steps.reduce((buf, step) => step.push(buf), chunk)
  }

  flush(): Buffer {
    let pending = Buffer.alloc(0)
    for (const step of this.steps) {
      pending = Buffer.concat([step.push(pending), step.flush()])
    }
    return pending
  }
}

/** Bytes that make up path names: a match right after one is mid-path. */
function isPathByte(byte: number): boolean {
  return (
    (byte >= 0x30 && byte <= 0x39) ||
    (byte >= 0x41 && byte <= 0x5a) ||
    (byte >= 0x61 && byte <= 0x7a) ||
    byte === 0x2d ||
    byte === 0x2e ||
    byte === 0x5f ||
    byte === 0x2f ||
    byte >= 0x80
  )
}

/** Bytes that may follow a path prefix without it being a longer name. */
function isBoundary(byte: number): boolean {
  // / " ' ` whitespace , : ; ) ] } > \ and control bytes
  return (
    byte === 0x2f ||
    byte === 0x22 ||
    byte === 0x27 ||
    byte === 0x60 ||
    byte === 0x20 ||
    byte === 0x2c ||
    byte === 0x3a ||
    byte === 0x3b ||
    byte === 0x29 ||
    byte === 0x5d ||
    byte === 0x7d ||
    byte === 0x3e ||
    byte === 0x5c ||
    byte < 0x20
  )
}

/**
 * Whether `path` reads the same inside a JSON string as outside: no `"`,
 * `\` or C0 control characters (U+0000 to U+001F), which a JSON encoder
 * escapes. DEL (U+007F) is not escaped, so it does not count. A root with one
 * of those would never match the escaped form in the agent's JSON output,
 * and substituting it raw would break the JSON, so it is not translated.
 */
export function sameInJsonString(path: string): boolean {
  // biome-ignore lint/suspicious/noControlCharactersInRegex: matching control characters is the point
  return !/["\\\u0000-\u001f]/.test(path)
}
