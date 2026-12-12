// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { fallbackClause, parsePublicAccessFlags } from './public-access.js'

describe('parsePublicAccessFlags', () => {
  test('no flag shows the rules', () => {
    expect(parsePublicAccessFlags({})).toEqual({ kind: 'show' })
  })

  test('--port alone makes the whole port public', () => {
    expect(parsePublicAccessFlags({ port: '8080' })).toEqual({ kind: 'set', port: 8080, paths: null })
  })

  test('--port with --path makes only those paths public', () => {
    expect(parsePublicAccessFlags({ port: '3000', path: ['/api/hook', ' /api/events/* '] })).toEqual({
      kind: 'set',
      port: 3000,
      paths: ['/api/hook', '/api/events/*'],
    })
  })

  test('--remove and --clear', () => {
    expect(parsePublicAccessFlags({ remove: '3000' })).toEqual({ kind: 'remove', port: 3000 })
    expect(parsePublicAccessFlags({ clear: true })).toEqual({ kind: 'clear' })
  })

  test('--path without --port is refused rather than guessed', () => {
    expect(() => parsePublicAccessFlags({ path: ['/api/hook'] })).toThrow('--path needs --port')
  })

  test('an empty --path is refused, since it would read as the whole port', () => {
    expect(() => parsePublicAccessFlags({ port: '3000', path: [' '] })).toThrow('--path cannot be empty')
  })

  test('the intents are mutually exclusive', () => {
    expect(() => parsePublicAccessFlags({ port: '3000', clear: true })).toThrow('mutually exclusive')
    expect(() => parsePublicAccessFlags({ remove: '3000', clear: true })).toThrow('mutually exclusive')
    expect(() => parsePublicAccessFlags({ port: '3000', remove: '8080' })).toThrow('mutually exclusive')
  })

  test.each(['0', '65536', 'abc', '30.5', ''])('port %p is refused', (value) => {
    expect(() => parsePublicAccessFlags({ port: value })).toThrow(`Invalid --port '${value}'`)
    expect(() => parsePublicAccessFlags({ remove: value })).toThrow(`Invalid --remove '${value}'`)
  })
})

describe('fallbackClause', () => {
  // Removing rules never makes a path private by itself: with public preview
  // access every path stays open, and the message must not say otherwise.
  test('names the preview access every other path follows', () => {
    expect(fallbackClause({ preview_access: 'public', preview_allowed_cidrs: [] })).toBe(
      'every path follows preview access (anyone with the URL)',
    )
    expect(fallbackClause({ preview_access: 'password', preview_allowed_cidrs: ['10.0.0.0/8'] })).toBe(
      'every path follows preview access (anyone with the preview password, from 10.0.0.0/8 only)',
    )
  })
})
