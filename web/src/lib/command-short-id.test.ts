// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { firstPaletteValue, shortIdCommand } from './command-short-id'

const projects = [
  { slug: 'shop', name: 'Shop' },
  { slug: 'shop-api', name: 'Shop API' },
]

describe('shortIdCommand', () => {
  test('a short ID opens that issue in the service its prefix names', () => {
    expect(shortIdCommand('shop-12', projects)).toEqual({
      title: 'Open issue SHOP-12',
      url: '/projects/shop/errors/SHOP-12',
      project: 'Shop',
    })
    expect(shortIdCommand('SHOP-API-3', projects)?.url).toBe(
      '/projects/shop-api/errors/SHOP-API-3'
    )
  })

  test('no service with that prefix, or not a short ID, offers nothing', () => {
    expect(shortIdCommand('BLOG-4', projects)).toBeNull()
    expect(shortIdCommand('checkout errors', projects)).toBeNull()
    expect(shortIdCommand('', projects)).toBeNull()
  })
})

describe('first palette row', () => {
  test('Enter opens the issue when a short ID matched, ahead of other results', () => {
    const issue = { url: '/projects/shop/errors/SHOP-12' }
    expect(firstPaletteValue(issue, 'nav-/projects/shop')).toBe(
      'issue-/projects/shop/errors/SHOP-12'
    )
    expect(firstPaletteValue(null, 'nav-/projects/shop')).toBe(
      'nav-/projects/shop'
    )
    expect(firstPaletteValue(null, undefined)).toBeUndefined()
  })
})
