// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import { PathRewriter, sameInJsonString } from './path-map'

function run(from: string, to: string, chunks: string[]): string {
  const r = new PathRewriter(from, to)
  const out = chunks.map((c) => r.push(Buffer.from(c, 'utf8')).toString('utf8')).join('')
  return out + r.flush().toString('utf8')
}

describe('PathRewriter', () => {
  const local = '/Users/dev/repo'
  const remote = '/home/temps/workspace'

  test('maps paths inside JSON', () => {
    const line = `{"cwd":"${local}","file":"${local}/src/a.ts"}\n`
    expect(run(local, remote, [line])).toBe(
      `{"cwd":"${remote}","file":"${remote}/src/a.ts"}\n`,
    )
  })

  test('leaves sibling paths that merely share the prefix alone', () => {
    expect(run(local, remote, [`${local}-old/x ${local}2 ${local}/y`])).toBe(
      `${local}-old/x ${local}2 ${remote}/y`,
    )
  })

  test('finds a match split across every possible chunk boundary', () => {
    const text = `start "${local}/file.ts" middle ${local}\nend`
    const want = `start "${remote}/file.ts" middle ${remote}\nend`
    for (let cut = 0; cut <= text.length; cut++) {
      expect(run(local, remote, [text.slice(0, cut), text.slice(cut)])).toBe(want)
    }
  })

  test('byte-at-a-time input gives the same result', () => {
    const text = `a ${local}/b "${local}" ${local}x`
    expect(run(local, remote, text.split(''))).toBe(`a ${remote}/b "${remote}" ${local}x`)
  })

  test('a match at the very end of the stream is mapped on flush', () => {
    expect(run(local, remote, [`cd ${local}`])).toBe(`cd ${remote}`)
  })

  test('passes binary data and multi-byte text through untouched', () => {
    const r = new PathRewriter(local, remote)
    const bin = Buffer.from([0, 255, 1, 0x2f, 0xc3, 0xa9, 10])
    expect(Buffer.concat([r.push(bin), r.flush()])).toEqual(bin)
    expect(run(local, remote, ['ñandú → ', `${local}/é`])).toBe(`ñandú → ${remote}/é`)
  })

  test('an identical or empty mapping is a no-op', () => {
    expect(run('/x', '/x', ['/x/y'])).toBe('/x/y')
    expect(run('', '/x', ['/a'])).toBe('/a')
  })

  test('does not rewrite a longer path that merely contains the prefix', () => {
    expect(run('/tmp/repo', '/w', ['/private/tmp/repo/a and /tmp/repo/b'])).toBe(
      '/private/tmp/repo/a and /w/b',
    )
    // ... also when the containing byte arrived in an earlier chunk.
    expect(run('/tmp/repo', '/w', ['/private', '/tmp/repo/a'])).toBe('/private/tmp/repo/a')
  })
})

describe('several spellings of the root', () => {
  /** `text` cut in two at every position, and byte by byte: all must agree. */
  function everyCut(roots: string[], to: string, text: string): string {
    const run = (parts: string[]) => {
      const r = new PathRewriter(roots, to)
      return Buffer.concat([...parts.map((p) => r.push(Buffer.from(p))), r.flush()]).toString()
    }
    const whole = run([text])
    for (let cut = 0; cut <= text.length; cut++) expect(run([text.slice(0, cut), text.slice(cut)])).toBe(whole)
    expect(run([...text])).toBe(whole)
    return whole
  }

  test('maps both spellings of a symlinked root to the sandbox root', () => {
    const roots = ['/tmp/repo', '/private/tmp/repo']
    expect(everyCut(roots, '/w', '{"a":"/tmp/repo/x","b":"/private/tmp/repo/y","c":"/tmp/repo"}')).toBe(
      '{"a":"/w/x","b":"/w/y","c":"/w"}',
    )
    expect(everyCut(roots, '/w', 'cd /tmp/repo')).toBe('cd /w')
  })

  test('a replacement is not matched again by another spelling', () => {
    const roots = ['/mnt/checkouts/repo', '/home/temps']
    const to = '/home/temps/workspace'
    expect(everyCut(roots, to, '"/mnt/checkouts/repo/a" "/home/temps/a"')).toBe(
      '"/home/temps/workspace/a" "/home/temps/workspace/a"',
    )
    expect(everyCut(roots, to, 'cd /mnt/checkouts/repo')).toBe('cd /home/temps/workspace')
  })

  test('the longest root wins, and a shorter one still matches when the longer does not', () => {
    const roots = ['/r', '/r/deep/er']
    expect(everyCut(roots, '/w', '/r/deep/er/a /r/deep/x /r/deep')).toBe('/w/a /w/deep/x /w/deep')
  })
})

test('a root JSON would escape is not used for translation', () => {
  expect(sameInJsonString('/Users/dev/code/app')).toBe(true)
  expect(sameInJsonString('/home/temps/workspace')).toBe(true)
  expect(sameInJsonString('/tmp/my "app"')).toBe(false)
  expect(sameInJsonString('/tmp/back\\slash')).toBe(false)
  expect(sameInJsonString('/tmp/new\nline')).toBe(false)
})

test('a path with DEL is translated, since JSON does not escape it', () => {
  expect(JSON.stringify('/tmp/a\u007fb')).toBe('"/tmp/a\u007fb"')
  expect(sameInJsonString('/tmp/a\u007fb')).toBe(true)
  expect(sameInJsonString('/tmp/a\u001fb')).toBe(false)
})
