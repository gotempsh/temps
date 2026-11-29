// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  controlPlaneReachLabel,
  controlPlaneReachWarningLines,
  type ControlPlaneReach,
} from './control-plane-reach.js'

const unset: ControlPlaneReach = {
  api_url: 'http://localho.st/api',
  state: 'not_reachable',
  reason:
    'No external URL is set for this Temps instance, so containers are given TEMPS_API_URL=http://localho.st/api, which points at the container itself.',
  fix: 'Set the external URL under Settings to an address containers can reach, then redeploy the apps that need it.',
  setup_path: '/settings',
}

describe('controlPlaneReachWarningLines', () => {
  test('says what is wrong, what to do and where', () => {
    expect(controlPlaneReachWarningLines(unset, 'https://temps.example.com/')).toEqual([
      '⚠ This app cannot reach Temps from inside its container:',
      `  ${unset.reason}`,
      `    • ${unset.fix}`,
      '    • Settings: https://temps.example.com/settings',
    ])
  })

  test('leaves out the link when the console address is not known', () => {
    expect(controlPlaneReachWarningLines(unset)).toHaveLength(3)
  })

  test('prints nothing when apps reach Temps or nothing was checked', () => {
    expect(
      controlPlaneReachWarningLines({
        api_url: 'https://temps.example.com/api',
        state: 'reachable',
        reason: 'A connection from inside a running container to temps.example.com:443 opened.',
      }),
    ).toEqual([])
    expect(
      controlPlaneReachWarningLines({
        api_url: 'https://temps.example.com/api',
        state: 'unknown',
        reason: 'Not checked yet.',
      }),
    ).toEqual([])
    // An older server has no such endpoint: nothing is known, nothing is said.
    expect(controlPlaneReachWarningLines(null)).toEqual([])
    expect(controlPlaneReachWarningLines(undefined)).toEqual([])
  })
})

test('controlPlaneReachLabel names each state', () => {
  expect(controlPlaneReachLabel('reachable')).toBe('Reachable')
  expect(controlPlaneReachLabel('not_reachable')).toBe('Not reachable')
  expect(controlPlaneReachLabel('unknown')).toBe('Not checked')
})
