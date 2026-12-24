// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  apiAccessForm,
  apiAccessRequest,
  featuresCutOff,
} from './deployment-api-access'

test('a project without a choice starts from the features it was seen using', () => {
  expect(
    apiAccessForm({ mode: 'full', features: [], used_features: ['flags'] })
  ).toEqual({ mode: 'full', features: ['flags'] })
  expect(
    apiAccessForm({
      mode: 'features',
      features: ['kv'],
      used_features: ['flags'],
    })
  ).toEqual({ mode: 'features', features: ['kv'] })
})

test('features are sent only with the choice they belong to', () => {
  expect(apiAccessRequest({ mode: 'full', features: ['flags'] })).toEqual({
    mode: 'full',
    features: [],
  })
  expect(apiAccessRequest({ mode: 'none', features: ['flags'] })).toEqual({
    mode: 'none',
    features: [],
  })
  expect(apiAccessRequest({ mode: 'features', features: ['flags'] })).toEqual({
    mode: 'features',
    features: ['flags'],
  })
})

test('names the used features a choice would cut off', () => {
  const used = ['email', 'flags'] as const
  expect(featuresCutOff({ mode: 'full', features: [] }, used)).toEqual([])
  expect(featuresCutOff({ mode: 'none', features: ['flags'] }, used)).toEqual([
    'email',
    'flags',
  ])
  expect(
    featuresCutOff({ mode: 'features', features: ['flags'] }, used)
  ).toEqual(['email'])
})
