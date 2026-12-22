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
  /** Longest first, so the longest root starting at a position wins. */
  private readonly from: Buffer[]
  private readonly longest: number
  private readonly noop: boolean
  private readonly to: Buffer
  private carry: Buffer = Buffer.alloc(0)
  /** Last byte already emitted, for the boundary check before a match. */
  private lastByte = -1

  /**
   * `from`: one root, or every spelling of it. All are matched in one pass
   * over the original input: what a match was replaced with is never matched
   * again, even when another spelling is a prefix of `to`.
   */
  constructor(from: string | string[], to: string) {
    this.from = [...new Set([from].flat())]
      .filter((f) => f !== '')
      .map((f) => Buffer.from(f, 'utf8'))
      .sort((x, y) => y.length - x.length)
    this.longest = this.from[0]?.length ?? 0
    this.to = Buffer.from(to, 'utf8')
    this.noop = this.from.every((f) => f.equals(this.to))
  }

  /** Feed a chunk; returns what can be emitted now. */
  push(chunk: Buffer): Buffer {
    return this.noop ? chunk : this.rewrite(this.carry.length ? Buffer.concat([this.carry, chunk]) : chunk, false)
  }

  /** Emit whatever is held back; a full match at the very end counts. */
  flush(): Buffer {
    return this.rewrite(this.carry, true)
  }

  private rewrite(data: Buffer, last: boolean): Buffer {
    const out: Buffer[] = []
    const before = (at: number) => (at > 0 ? data[at - 1]! : this.lastByte)
    const next = this.from.map((f) => data.indexOf(f))
    let hold = last ? data.length : this.unfinishedAt(data, 0, before)
    let start = 0
    let pos = 0
    for (;;) {
      let at = -1
      for (const [n, f] of this.from.entries()) {
        if (next[n] !== -1 && next[n]! < pos) next[n] = data.indexOf(f, pos)
        if (next[n] !== -1 && (at === -1 || next[n]! < at)) at = next[n]!
      }
      // From `hold` on, more input decides whether (and which) root it is.
      if (at === -1 || at >= hold) break
      const hit = isPathByte(before(at))
        ? undefined
        : this.from.find((f) => {
            const end = at + f.length
            if (end > data.length || !data.subarray(at, end).equals(f)) return false
            return end === data.length ? last : isBoundary(data[end]!)
          })
      if (hit) {
        out.push(data.subarray(start, at), this.to)
        start = pos = at + hit.length
        if (hold < start) hold = this.unfinishedAt(data, start, before)
      } else {
        pos = at + 1
      }
    }
    out.push(data.subarray(start, hold))
    if (hold > 0) this.lastByte = data[hold - 1]!
    this.carry = Buffer.from(data.subarray(hold))
    return Buffer.concat(out)
  }

  /**
   * Where a tail of `data` starts that could still become a match: the
   * beginning of a root, or a whole one waiting for its boundary byte.
   * `data.length` when there is none.
   */
  private unfinishedAt(data: Buffer, min: number, before: (at: number) => number): number {
    for (let k = Math.max(min, data.length - this.longest); k < data.length; k++) {
      const tail = data.subarray(k)
      if (!isPathByte(before(k)) && this.from.some((f) => f.subarray(0, tail.length).equals(tail))) return k
    }
    return data.length
  }
}

/** Anything that rewrites a byte stream chunk by chunk. */
export interface StreamRewriter {
  push(chunk: Buffer): Buffer
  flush(): Buffer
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
