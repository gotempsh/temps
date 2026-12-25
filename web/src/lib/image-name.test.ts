// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { serviceNameFromImage } from './image-name'

test('a service is named after its image, without registry, tag or digest', () => {
  expect(serviceNameFromImage('nginx')).toBe('nginx')
  expect(serviceNameFromImage('nginx:1.27-alpine')).toBe('nginx')
  expect(serviceNameFromImage('ghcr.io/org/My_App:v1.2.3')).toBe('my-app')
  expect(serviceNameFromImage('registry.example.com:5000/team/web')).toBe('web')
  expect(serviceNameFromImage(`org/api@sha256:${'a'.repeat(64)}`)).toBe('api')
})

test('an unfinished reference names nothing', () => {
  expect(serviceNameFromImage('')).toBe('')
  expect(serviceNameFromImage('ghcr.io/')).toBe('')
})
