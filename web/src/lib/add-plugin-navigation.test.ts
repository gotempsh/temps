// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  addedPlugin,
  addedPluginState,
  offeredImage,
  offeredImageState,
} from './add-plugin-navigation'

test('the image a listing offers reaches the add page', () => {
  const choice = { image: 'registry.example.com/acme/reports:1', name: 'audit' }
  expect(offeredImage(offeredImageState(choice))).toEqual(choice)
  expect(offeredImage(offeredImageState({ image: 'a' }))).toEqual({
    image: 'a',
    name: undefined,
  })
})

test('the plugin that was added reaches the list', () => {
  expect(addedPlugin(addedPluginState('reports'))).toBe('reports')
})

test('any other state is neither', () => {
  for (const state of [
    null,
    undefined,
    'x',
    {},
    { pluginImage: 'x' },
    { pluginImage: { image: 1 } },
    { addedPlugin: '' },
    { addedPlugin: 1 },
  ]) {
    expect(offeredImage(state)).toBeUndefined()
    expect(addedPlugin(state)).toBeNull()
  }
})
