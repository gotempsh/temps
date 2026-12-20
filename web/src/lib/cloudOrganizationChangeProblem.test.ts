// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, it } from 'bun:test'
import { cloudOrganizationChange } from './cloudOrganizationChangeProblem'

describe('cloudOrganizationChange', () => {
  it('reads both organizations and the detail from a flat problem', () => {
    expect(
      cloudOrganizationChange({
        status: 409,
        title: 'Disconnect from Cloud First',
        detail:
          'Disconnect from Cloud first, then enroll for the new organization.',
        error_code: 'CLOUD_LINKED_TO_DIFFERENT_ORGANIZATION',
        linked_organization_id: '0000000a-0000-0000-0000-000000000000',
        requested_organization_id: '0000000b-0000-0000-0000-000000000000',
      })
    ).toEqual({
      detail:
        'Disconnect from Cloud first, then enroll for the new organization.',
      linkedOrganizationId: '0000000a-0000-0000-0000-000000000000',
      requestedOrganizationId: '0000000b-0000-0000-0000-000000000000',
    })
  })

  it('reads nested RFC 7807 extensions and an unrecorded linked organization', () => {
    const change = cloudOrganizationChange({
      extensions: {
        error_code: 'CLOUD_LINKED_TO_DIFFERENT_ORGANIZATION',
        linked_organization_id: null,
        requested_organization_id: '0000000b-0000-0000-0000-000000000000',
      },
    })
    expect(change?.linkedOrganizationId).toBeNull()
    expect(change?.requestedOrganizationId).toBe(
      '0000000b-0000-0000-0000-000000000000'
    )
    expect(change?.detail).toContain('Disconnect from Cloud first')
  })

  it('does not classify other enrollment failures', () => {
    expect(
      cloudOrganizationChange({ status: 422, detail: 'Enrollment was refused' })
    ).toBeNull()
    expect(cloudOrganizationChange(new Error('network failure'))).toBeNull()
  })
})
