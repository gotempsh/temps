// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, test } from 'bun:test'
import type { ServicePluginResponse } from '@/api/client/types.gen'
import { pluginFrameProblem, pluginUnavailable } from './plugin-frame'

const loaded = (contentType: string, text: string) =>
  ({ contentType, body: { textContent: text } }) as Pick<
    Document,
    'contentType' | 'body'
  >

test("reads Temps's answer for a plugin whose update waits", () => {
  const problem = pluginFrameProblem(
    loaded(
      'application/problem+json',
      JSON.stringify({
        type: 'about:blank',
        title: 'Plugin Unavailable',
        detail: 'The plugin stays disconnected until the update is approved',
      })
    )
  )
  expect(problem).toEqual({
    title: 'Plugin Unavailable',
    detail: 'The plugin stays disconnected until the update is approved',
  })
})

test("leaves the plugin's own pages alone", () => {
  expect(
    pluginFrameProblem(loaded('text/html', '<p>reports</p>'))
  ).toBeUndefined()
  expect(
    pluginFrameProblem(loaded('application/json', '{"title":"Reports"}'))
  ).toBeUndefined()
  expect(pluginFrameProblem(null)).toBeUndefined()
})

test('still reports a problem whose text cannot be read', () => {
  const fallback = {
    title: 'Plugin unavailable',
    detail: 'Temps could not reach this plugin.',
  }
  expect(
    pluginFrameProblem(loaded('application/problem+json', 'not json'))
  ).toEqual(fallback)
  expect(pluginFrameProblem(loaded('application/problem+json', '7'))).toEqual(
    fallback
  )
  expect(
    pluginFrameProblem(loaded('application/problem+json', '{"status":503}'))
  ).toEqual(fallback)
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
