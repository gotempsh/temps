// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { shortIdCommand } from './command-short-id'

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
