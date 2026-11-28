// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, test } from 'bun:test'
import type { ServicePluginResponse } from '@/api/client/types.gen'
import { pluginPageProblem, pluginUnavailable } from './plugin-frame'

test("reads Temps's answer for a plugin whose update waits", () => {
  expect(
    pluginPageProblem({
      type: 'about:blank',
      title: 'Plugin Unavailable',
      detail: 'The plugin stays disconnected until the update is approved',
      status: 503,
    })
  ).toEqual({
    title: 'Plugin Unavailable',
    detail: 'The plugin stays disconnected until the update is approved',
  })
})

test('still reports a problem that says nothing readable', () => {
  const fallback = {
    title: 'Plugin unavailable',
    detail: 'Temps could not reach this plugin.',
  }
  for (const error of [
    undefined,
    null,
    'not a problem',
    new TypeError('Failed to fetch'),
    { status: 503 },
    { title: '', detail: 7 },
  ]) {
    expect(pluginPageProblem(error)).toEqual(fallback)
  }
})

const problem = { title: 'Plugin Unavailable', detail: 'It is disconnected.' }
const service = (
  overrides: Partial<ServicePluginResponse>
): ServicePluginResponse => ({
  name: 'reports',
  own_storage: [],
  state: 'running',
  stops_when_idle: false,
  tier: 'community',
  ...overrides,
})

test('offers an administrator the update that waits', () => {
  const waiting = service({
    state: 'update_waiting',
    detail: 'The service runs deployment 4, which nobody approved',
    pending_update: {
      deployment_id: 4,
    } as ServicePluginResponse['pending_update'],
  })
  expect(pluginUnavailable(problem, waiting, true)).toEqual({
    title: 'Update waiting',
    detail: 'The service runs deployment 4, which nobody approved',
    action: 'review',
  })
})

test('sends an administrator to the plugin settings for any other state', () => {
  expect(
    pluginUnavailable(problem, service({ state: 'disabled' }), true)
  ).toMatchObject({ title: 'Disabled', action: 'manage' })
  // Not known yet, or reconnected since the page was answered.
  expect(pluginUnavailable(problem, undefined, true)).toEqual({
    ...problem,
    action: 'manage',
  })
  expect(pluginUnavailable(problem, service({}), true)).toEqual({
    ...problem,
    action: 'manage',
  })
})

test('tells anyone else who can fix it instead of offering settings', () => {
  const waiting = service({ state: 'update_waiting' })
  expect(pluginUnavailable(problem, waiting, false)).toEqual({
    title: 'Plugin Unavailable',
    detail:
      'It is disconnected. Ask an administrator to fix this in Settings > Plugins.',
    action: 'ask',
  })
})
