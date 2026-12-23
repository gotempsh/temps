// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { isIgnored, parseIgnoreFile } from './ignore-rules'

function ignored(content: string, path: string, isDirectory = false, base = ''): boolean {
  return isIgnored(parseIgnoreFile(content, base), path, isDirectory)
}

describe('ignore rules', () => {
  test('a bare name matches at any depth', () => {
    expect(ignored('data', 'data', true)).toBe(true)
    expect(ignored('data', 'app/data', true)).toBe(true)
    expect(ignored('data', 'app/database', true)).toBe(false)
  })

  test('comments and blank lines are not patterns', () => {
    expect(ignored('# data\n\n', 'data')).toBe(false)
    expect(ignored('\\#data', '#data')).toBe(true)
  })

  test('a trailing slash matches directories only', () => {
    expect(ignored('cache/', 'cache', true)).toBe(true)
    expect(ignored('cache/', 'cache', false)).toBe(false)
  })

  test('a slash anchors the pattern to the ignore file directory', () => {
    expect(ignored('/build', 'build', true)).toBe(true)
    expect(ignored('/build', 'app/build', true)).toBe(false)
    expect(ignored('app/build', 'app/build', true)).toBe(true)
    expect(ignored('app/build', 'x/app/build', true)).toBe(false)
  })

  test('wildcards do not cross directories, ** does', () => {
    expect(ignored('*.log', 'logs/today.log')).toBe(true)
    expect(ignored('logs/*.log', 'logs/a/today.log')).toBe(false)
    expect(ignored('logs/**/*.log', 'logs/a/b/today.log')).toBe(true)
    expect(ignored('**/fixtures', 'a/b/fixtures', true)).toBe(true)
    expect(ignored('out/**', 'out/a/b.txt')).toBe(true)
    expect(ignored('file?.txt', 'file1.txt')).toBe(true)
    expect(ignored('file[0-9].txt', 'file7.txt')).toBe(true)
    expect(ignored('file[!0-9].txt', 'file7.txt')).toBe(false)
  })

  test('bracket expressions take POSIX classes and a leading ]', () => {
    expect(ignored('file[[:digit:]].txt', 'file7.txt')).toBe(true)
    expect(ignored('file[[:digit:]].txt', 'filex.txt')).toBe(false)
    expect(ignored('file[![:digit:]].txt', 'filex.txt')).toBe(true)
    expect(ignored('file[^[:digit:]].txt', 'file7.txt')).toBe(false)
    expect(ignored('[[:upper:]]*.md', 'README.md')).toBe(true)
    expect(ignored('[[:upper:]]*.md', 'notes.md')).toBe(false)
    expect(ignored('id[[:alpha:][:digit:]_].txt', 'id_.txt')).toBe(true)
    expect(ignored('x[]a].txt', 'x].txt')).toBe(true)
    expect(ignored('x[]a].txt', 'xb.txt')).toBe(false)
    expect(ignored('file[0-9', 'file[0-9')).toBe(true)
  })

  test('a bracket expression never matches a directory separator', () => {
    expect(ignored('a[[:punct:]]b/c', 'a!b/c')).toBe(true)
    expect(ignored('a[[:punct:]]b/c', 'a/b/c')).toBe(false)
    expect(ignored('a[!x]b/c', 'a/b/c')).toBe(false)
    expect(ignored('a[!x]b/c', 'ayb/c')).toBe(true)
  })

  test('an escaped character in a bracket expression is literal', () => {
    expect(ignored('file[\\d].txt', 'filed.txt')).toBe(true)
    expect(ignored('file[\\d].txt', 'file7.txt')).toBe(false)
    expect(ignored('x[\\]].txt', 'x].txt')).toBe(true)
    expect(ignored('x[a\\-c].txt', 'x-.txt')).toBe(true)
    expect(ignored('x[a\\-c].txt', 'xb.txt')).toBe(false)
    expect(ignored('file[0-9].txt', 'file7.txt')).toBe(true)
  })

  test('the last matching rule wins and ! re-includes', () => {
    expect(ignored('*.txt\n!keep.txt', 'keep.txt')).toBe(false)
    expect(ignored('*.txt\n!keep.txt', 'drop.txt')).toBe(true)
    expect(ignored('!keep.txt\n*.txt', 'keep.txt')).toBe(true)
  })

  test('rules from a nested ignore file apply only below it', () => {
    expect(ignored('tmp', 'web/tmp', true, 'web')).toBe(true)
    expect(ignored('tmp', 'api/tmp', true, 'web')).toBe(false)
    expect(ignored('/tmp', 'web/tmp', true, 'web')).toBe(true)
    expect(ignored('/tmp', 'web/x/tmp', true, 'web')).toBe(false)
  })

  test('regex metacharacters in names are literal', () => {
    expect(ignored('a+b(c).txt', 'a+b(c).txt')).toBe(true)
    expect(ignored('a.txt', 'abtxt')).toBe(false)
  })
})
