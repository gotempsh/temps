// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { OidcProviderFormValues } from './OidcProviderForm'
import {
  oidcProviderUpdate,
  oidcProviderUpdateBody,
} from './oidc-provider-constants'

const loaded: OidcProviderFormValues = {
  name: 'Company directory',
  template: 'generic',
  enabled: true,
  issuer_url: 'https://idp.example.test',
  client_id: 'console',
  client_secret: '',
  scopes: 'openid email profile',
  default_role: 'user',
  role_claim: 'roles',
  group_claim: 'groups',
  jit_provisioning: true,
  trust_idp_email: false,
  confirm_privileged_roles: false,
}

test('an unrelated change leaves the confirmation policy out of the save', () => {
  const body = oidcProviderUpdateBody(
    { ...loaded, name: '  Renamed directory ' },
    loaded
  )
  expect(body.name).toBe('Renamed directory')
  expect('confirm_privileged_roles' in body).toBe(false)
  expect('client_secret' in body).toBe(false)
})

test('changing the confirmation policy sends it, either way', () => {
  expect(
    oidcProviderUpdateBody(
      { ...loaded, confirm_privileged_roles: true },
      loaded
    ).confirm_privileged_roles
  ).toBe(true)
  const confirming = { ...loaded, confirm_privileged_roles: true }
  expect(
    oidcProviderUpdateBody(
      { ...confirming, confirm_privileged_roles: false },
      confirming
    ).confirm_privileged_roles
  ).toBe(false)
})

describe('oidcProviderUpdate', () => {
  test('sends only the switch when disabling is the only change', () => {
    expect(oidcProviderUpdate({ ...loaded, enabled: false }, loaded)).toEqual({
      enabled: false,
    })
  })

  test('sends the whole form when anything else changed too', () => {
    for (const change of [
      { default_role: 'admin' },
      { client_secret: 'rotated' },
      { trust_idp_email: true },
      { confirm_privileged_roles: true },
    ]) {
      const form = { ...loaded, enabled: false, ...change }
      expect(oidcProviderUpdate(form, loaded)).toMatchObject({
        name: 'Company directory',
        enabled: false,
        ...change,
      })
    }
  })

  test('sends the whole form when the provider stays or becomes enabled', () => {
    const name = 'Company directory'
    expect(oidcProviderUpdate(loaded, loaded).name).toBe(name)
    const disabled = { ...loaded, enabled: false }
    expect(oidcProviderUpdate(loaded, disabled).name).toBe(name)
  })
})
