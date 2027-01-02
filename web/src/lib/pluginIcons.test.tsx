// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { act, cleanup, render } from '@testing-library/react'
import { createElement } from 'react'
import { Bot, Puzzle } from 'lucide-react'
import { loadPluginIconSet, resolvePluginIcon } from './pluginIcons'

afterEach(cleanup)

const draw = (name: string) =>
  render(createElement(resolvePluginIcon(name), { className: 'size-5' }))
const svg = (view: ReturnType<typeof render>) =>
  view.container.querySelector('svg')

// The order matters: the icon set is downloaded once per tab, so the tests
// about not having it yet come first.

test('a failed download leaves the fallback and can be tried again', async () => {
  const warn = spyOn(console, 'warn').mockImplementation(() => {})
  await loadPluginIconSet(() =>
    Promise.reject(Object.assign(new Error('gone'), { type: 'missing' }))
  )
  expect(warn).toHaveBeenCalledTimes(1)
  warn.mockRestore()
})

test('draws the fallback at the same size, then the named icon in place', async () => {
  const view = draw('chart-column')
  const before = svg(view)
  expect(before?.classList.contains('lucide-puzzle')).toBe(true)
  expect(before?.classList.contains('size-5')).toBe(true)
  const size = [before?.getAttribute('width'), before?.getAttribute('height')]

  await act(() => loadPluginIconSet())

  const after = svg(view)
  expect(after?.classList.contains('lucide-puzzle')).toBe(false)
  expect(after?.classList.contains('size-5')).toBe(true)
  expect([after?.getAttribute('width'), after?.getAttribute('height')]).toEqual(
    size
  )
})

test('kebab-case, lowercase and PascalCase names find the same icon', async () => {
  await loadPluginIconSet()
  for (const name of ['hard-drive', 'HardDrive']) {
    expect(svg(draw(name))?.classList.contains('lucide-hard-drive')).toBe(true)
  }
  expect(svg(draw('database'))?.classList.contains('lucide-database')).toBe(
    true
  )
})

test.each(['not-an-icon', '', 'constructor', 'toString'])(
  'a name Lucide does not have (%p) stays the fallback',
  async (name) => {
    await loadPluginIconSet()
    expect(svg(draw(name))?.classList.contains('lucide-puzzle')).toBe(true)
  }
)

test('one component per name, so icons keep their place across renders', () => {
  expect(resolvePluginIcon('database')).toBe(resolvePluginIcon('database'))
})

test("the console's own names need no download", () => {
  expect(resolvePluginIcon('bot')).toBe(Bot)
  expect(resolvePluginIcon('puzzle')).toBe(Puzzle)
})
