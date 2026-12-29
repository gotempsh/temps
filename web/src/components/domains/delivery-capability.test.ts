// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { CloudflareProjectCapability } from '@/api/client'
import {
  deliveryChoiceLocked,
  onlyCloudflareProfileMissing,
} from './delivery-capability'

function capability(
  overrides: Partial<CloudflareProjectCapability>
): CloudflareProjectCapability {
  return {
    configured: false,
    default_enabled: false,
    bunny_configured: false,
    bunny_default_enabled: false,
    default_deployment_api_access: 'none',
    ...overrides,
  }
}

describe('onlyCloudflareProfileMissing', () => {
  test('offers the profile when DNS is connected and the profile is not', () => {
    expect(
      onlyCloudflareProfileMissing(
        capability({
          reason: 'Create a Cloudflare delivery profile',
          setup_path: '/delivery-profiles',
        })
      )
    ).toBe(true)
  })

  test('does not offer it while Cloudflare DNS is not connected', () => {
    expect(
      onlyCloudflareProfileMissing(
        capability({
          reason: 'Connect an active Cloudflare DNS provider',
          setup_path: '/dns-providers',
        })
      )
    ).toBe(false)
  })

  test('does not offer it once Cloudflare is ready or before it loads', () => {
    expect(onlyCloudflareProfileMissing(capability({ configured: true }))).toBe(
      false
    )
    expect(onlyCloudflareProfileMissing(undefined)).toBe(false)
  })
})

describe('deliveryChoiceLocked', () => {
  const ready = {
    capabilityPending: false,
    capabilityError: false,
    creatingCloudflareProfile: false,
  }

  test('is open once availability loaded and nothing is being created', () => {
    expect(deliveryChoiceLocked(ready)).toBe(false)
  })

  test('stays locked while the Cloudflare profile is being created', () => {
    expect(
      deliveryChoiceLocked({ ...ready, creatingCloudflareProfile: true })
    ).toBe(true)
  })

  test('stays locked while availability loads or after it failed', () => {
    expect(deliveryChoiceLocked({ ...ready, capabilityPending: true })).toBe(
      true
    )
    expect(deliveryChoiceLocked({ ...ready, capabilityError: true })).toBe(true)
  })
})
