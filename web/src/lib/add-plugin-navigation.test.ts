// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  offeredImage,
  offeredImageState,
  pluginPermissionsUrl,
  pluginUpdateUrl,
} from './add-plugin-navigation'

test('the image a listing offers reaches the add page', () => {
  const choice = { image: 'registry.example.com/acme/reports:1', name: 'audit' }
  expect(offeredImage(offeredImageState(choice))).toEqual(choice)
  expect(offeredImage(offeredImageState({ image: 'a' }))).toEqual({
    image: 'a',
    name: undefined,
  })
})

// No listing names an engine yet: the catalogue does not carry one. What is
// checked is that the state takes one and hands on only an engine Temps offers.
test('the state that opens the add page can carry an engine, and only one that is offered', () => {
  const choice = {
    image: 'registry.example.com/acme/reports:1',
    name: 'reports',
    database: 'postgres' as const,
  }
  expect(offeredImage(offeredImageState(choice))).toEqual(choice)
  // An engine Temps does not offer a plugin is no choice at all.
  expect(
    offeredImage({ pluginImage: { image: 'a', database: 'oracle' } })
  ).toEqual({ image: 'a', name: undefined, database: undefined })
})

test('each plugin has a page for its permissions and one for its update', () => {
  expect(pluginPermissionsUrl('reports')).toBe(
    '/settings/plugins/reports/permissions'
  )
  expect(pluginUpdateUrl('reports')).toBe('/settings/plugins/reports/update')
  // A name that is none cannot lead to another page.
  expect(pluginUpdateUrl('../x')).toBe('/settings/plugins/..%2Fx/update')
})

test('any other state is none', () => {
  for (const state of [
    null,
    undefined,
    'x',
    {},
    { pluginImage: 'x' },
    { pluginImage: { image: 1 } },
  ]) {
    expect(offeredImage(state)).toBeUndefined()
  }
})
