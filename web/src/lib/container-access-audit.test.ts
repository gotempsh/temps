// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import {
  containerAccessTokenActor,
  describeContainerAccess,
} from './container-access-audit'

const CONTAINER = { container_id: '0123456789abcdef' }

describe('describeContainerAccess', () => {
  test('says where a command ran and how it exited', () => {
    expect(
      describeContainerAccess('CONTAINER_COMMAND', {
        ...CONTAINER,
        outcome: 'allowed',
        exit_code: 0,
      })
    ).toBe('Ran a command in container 0123456789ab (exit code 0)')
    expect(
      describeContainerAccess('CONTAINER_COMMAND', {
        ...CONTAINER,
        outcome: 'allowed',
        exit_code: null,
      })
    ).toBe('Ran a command in container 0123456789ab')
  })

  test('tells an opened terminal from a refused one', () => {
    expect(
      describeContainerAccess('CONTAINER_TERMINAL', {
        ...CONTAINER,
        outcome: 'allowed',
      })
    ).toBe('Opened a terminal in container 0123456789ab')
    expect(
      describeContainerAccess('CONTAINER_TERMINAL', {
        ...CONTAINER,
        outcome: 'refused',
        reason: 'Container Exec Disabled',
      })
    ).toBe(
      'Was refused a terminal in container 0123456789ab (Container Exec Disabled)'
    )
  })

  test('never claims that a failed command did not run once it was sent', () => {
    const failed = {
      ...CONTAINER,
      outcome: 'failed',
      reason: 'Container Exec Timeout',
    }
    expect(
      describeContainerAccess('CONTAINER_COMMAND', {
        ...failed,
        reached_container: true,
      })
    ).toBe(
      'Command in container 0123456789ab failed and may still have run (Container Exec Timeout)'
    )
    expect(
      describeContainerAccess('CONTAINER_COMMAND', {
        ...failed,
        reached_container: false,
      })
    ).toBe(
      'Could not run a command in container 0123456789ab (Container Exec Timeout)'
    )
  })

  test('tolerates a record without its fields', () => {
    expect(describeContainerAccess('CONTAINER_COMMAND', undefined)).toBe(
      'Ran a command in a container'
    )
  })
})

describe('containerAccessTokenActor', () => {
  test('names the deployment token, and only for these operations', () => {
    const data = { auth_source: 'deployment_token', credential_id: 4 }
    expect(containerAccessTokenActor('CONTAINER_TERMINAL', data)).toEqual({
      id: 4,
      name: null,
    })
    expect(containerAccessTokenActor('CONTAINER_ACTION', data)).toBeNull()
    expect(
      containerAccessTokenActor('CONTAINER_COMMAND', {
        auth_source: 'api_key',
        credential_id: 4,
      })
    ).toBeNull()
  })
})
