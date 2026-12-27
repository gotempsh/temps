// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, expectAppMounted, test, uniqueSlug } from '../fixtures'

/**
 * Creates an API key on the single "Create API key" page (name, expiry,
 * scope, access level and permissions together), entirely through the UI.
 *
 * This is the security-auth subsystem's first end-to-end coverage: until now
 * nothing exercised the RBAC role-assignment path or proved a key minted
 * through the console actually authenticates against the API -- both are
 * exactly the kind of thing that type-checks and builds fine while being
 * silently broken at runtime.
 */
test.describe('API key creation', () => {
  test('creates a key with a predefined role and the secret authenticates', async ({
    page,
  }, testInfo) => {
    const name = uniqueSlug('e2e-key', testInfo)

    await page.goto('/settings/keys/new')
    await expectAppMounted(page)
    await expect(
      page.getByRole('heading', { name: 'Create API key', exact: true })
    ).toBeVisible()

    await page.getByLabel('Name', { exact: true }).fill(name)

    // Pick whichever predefined role renders first and is available, rather
    // than hardcoding a role name: the role catalog is backend data.
    const firstRole = page
      .getByRole('radiogroup', { name: 'Access level' })
      .locator('[role="radio"]:not([aria-disabled="true"])')
      .first()
    const roleName = (
      await firstRole.locator('.font-medium').first().textContent()
    )?.trim()
    expect(
      roleName,
      'expected at least one predefined role to be offered'
    ).toBeTruthy()
    await firstRole.click()
    await expect(firstRole).toHaveAttribute('aria-checked', 'true')

    let apiKeyId: number | null = null
    await page.getByRole('button', { name: 'Create key' }).click()

    // A fresh, non-MFA-enrolled dev admin is not expected to hit step-up
    // verification, but if the backend ever changes that policy this should
    // fail loudly here rather than hang, so assert directly on the outcome.
    // The page itself, not the toast that says the same.
    await expect(
      page.getByRole('main').getByText('API key created', { exact: true })
    ).toBeVisible({ timeout: 15_000 })

    try {
      const apiKeySecret = await page.getByLabel('Your API key').inputValue()
      expect(
        apiKeySecret.length,
        'the created key secret should be non-empty'
      ).toBeGreaterThan(0)

      // The secret must actually authenticate -- creating a row is not the
      // same as the key working. `whoami`-equivalent: list projects with it.
      const authedResponse = await page.request.get('/api/projects', {
        headers: { Authorization: `Bearer ${apiKeySecret}` },
      })
      expect(
        authedResponse.status(),
        'the newly created key should authenticate'
      ).toBe(200)

      // And it must be listed, not just usable -- proves the create flow
      // persisted, not just returned an optimistic response.
      await page.goto('/settings/keys')
      // The name opens the key's details; its button also holds a narrow-
      // screen scope label, so match its accessible name, not its text.
      await expect(
        page.getByRole('button', { name, exact: true }).first()
      ).toBeVisible({ timeout: 15_000 })

      const listResponse = await page.request.get('/api/api-keys')
      const { api_keys: keys } = (await listResponse.json()) as {
        api_keys: { id: number; name: string }[]
      }
      apiKeyId = keys.find((k) => k.name === name)?.id ?? null
      expect(
        apiKeyId,
        'the created key should be resolvable by name for cleanup'
      ).not.toBeNull()
    } finally {
      if (apiKeyId !== null) {
        await page.request.delete(`/api/api-keys/${apiKeyId}`)
      }
    }
  })
})
