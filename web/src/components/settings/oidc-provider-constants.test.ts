// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { OidcProviderResponse } from '@/api/client/types.gen'
import {
  oidcProviderUpdate,
  providerToFormValues,
} from './oidc-provider-constants'

const provider = {
  id: 2,
  name: 'Corporate',
  issuer_url: 'https://login.example.com',
  client_id: 'temps',
  scopes: 'openid profile email',
  jit_provisioning: false,
  enabled: true,
  template: 'generic',
  group_claim: 'groups',
  role_claim: 'roles',
  default_role: 'user',
  trust_idp_email: false,
} as OidcProviderResponse

describe('oidcProviderUpdate', () => {
  test('sends only the switch when disabling is the only change', () => {
    const form = { ...providerToFormValues(provider), enabled: false }
    expect(oidcProviderUpdate(provider, form)).toEqual({ enabled: false })
  })

  test('sends the whole form when anything else changed too', () => {
    const form = { ...providerToFormValues(provider), enabled: false }
    for (const change of [
      { default_role: 'admin' },
      { client_secret: 'rotated' },
      { trust_idp_email: true },
    ]) {
      const update = oidcProviderUpdate(provider, { ...form, ...change })
      expect(update).toMatchObject({
        name: 'Corporate',
        enabled: false,
        ...change,
      })
    }
  })

  test('sends the whole form when the provider stays or becomes enabled', () => {
    const form = providerToFormValues(provider)
    expect(oidcProviderUpdate(provider, form).name).toBe('Corporate')
    const disabled = { ...provider, enabled: false }
    expect(oidcProviderUpdate(disabled, form).name).toBe('Corporate')
  })
})
