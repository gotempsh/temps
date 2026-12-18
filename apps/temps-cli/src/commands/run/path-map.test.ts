// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import { PathRewriter, RewriteChain, sameInJsonString } from './path-map'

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

describe('RewriteChain', () => {
  test('maps both spellings of a symlinked root to the sandbox root', () => {
    const chain = new RewriteChain([
      new PathRewriter('/private/tmp/repo', '/w'),
      new PathRewriter('/tmp/repo', '/w'),
    ])
    const text = '{"a":"/tmp/repo/x","b":"/private/tmp/repo/y","c":"/tmp/repo"}'
    for (let cut = 0; cut <= text.length; cut++) {
      const c = new RewriteChain([
        new PathRewriter('/private/tmp/repo', '/w'),
        new PathRewriter('/tmp/repo', '/w'),
      ])
      const out = Buffer.concat([
        c.push(Buffer.from(text.slice(0, cut))),
        c.push(Buffer.from(text.slice(cut))),
        c.flush(),
      ]).toString()
      expect(out).toBe('{"a":"/w/x","b":"/w/y","c":"/w"}')
    }
    expect(Buffer.concat([chain.push(Buffer.from('cd /tmp/repo')), chain.flush()]).toString()).toBe(
      'cd /w',
    )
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
