// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { ShortId, groupTitle } from './ShortId'

describe('ShortId', () => {
  test('shows the short ID with a button that copies it', () => {
    const html = renderToStaticMarkup(<ShortId value="SHOP-12" />)
    expect(html).toContain('SHOP-12')
    expect(html).toContain('aria-label="Copy short ID"')
  })
})

describe('groupTitle', () => {
  test('leads with the short ID when the group has one', () => {
    expect(
      groupTitle({ short_id: 'SHOP-12', title: 'TypeError' }, 'Error')
    ).toBe('SHOP-12 · TypeError')
    expect(groupTitle({ title: 'TypeError' }, 'Error')).toBe('TypeError')
    expect(groupTitle({ short_id: null, title: '' }, 'Error')).toBe('Error')
  })
})
