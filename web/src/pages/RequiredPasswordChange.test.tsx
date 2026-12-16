// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { BrowserRouter, Navigate, Route, Routes } from 'react-router'
import { ProtectedLayout } from '@/components/layout/ProtectedLayout'
import { AuthProvider } from '@/contexts/AuthContext-components'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { RequiredPasswordChange } from './RequiredPasswordChange'

installBrowserWindow()

afterEach(() => {
  cleanup()
  restoreAllMockApis()
  window.sessionStorage.clear()
  window.history.replaceState(null, '', '/')
})

test.each([false, true])(
  'returns to device approval after a temporary password change (MFA enrollment: %s)',
  async (needsMfa) => {
    const approvalPath = '/cli-login/ABCD-1234'
    window.history.replaceState(null, '', approvalPath)
    let changedPassword = false
    let signedIn = false
    mockApi({
      'GET /auth/email-status': () =>
        jsonResponse({ oidc_providers: [], password_reset_available: false }),
      'GET /user/me': () =>
        signedIn
          ? jsonResponse({ id: 1, email: 'person@example.test' })
          : jsonResponse({ title: 'Authentication Required' }, 401),
      'POST /auth/login': () => {
        signedIn = changedPassword && !needsMfa
        return jsonResponse({
          password_change_required: !changedPassword,
          mfa_enrollment_required: changedPassword && needsMfa,
          mfa_setup: needsMfa
            ? {
                qr_code: 'data:image/png;base64,',
                secret_key: 'TESTONLY',
                recovery_codes: ['AAAAA-BBBBB'],
              }
            : undefined,
        })
      },
      'POST /auth/password-change-required': () => {
        changedPassword = true
        return jsonResponse({ success: true })
      },
      'POST /auth/verify-mfa': async (request) => {
        expect(await request.json()).toEqual({ code: '123456' })
        signedIn = true
        return jsonResponse({ success: true })
      },
    })
    const view = render(
      <QueryClientProvider client={new QueryClient()}>
        <BrowserRouter>
          <AuthProvider>
            <Routes>
              <Route
                path="/auth/change-password"
                element={<RequiredPasswordChange />}
              />
              <Route
                path="/*"
                element={
                  <ProtectedLayout>
                    <Routes>
                      <Route
                        path="/cli-login/:userCode"
                        element={<p>Device approval</p>}
                      />
                      <Route
                        path="*"
                        element={<Navigate to="/projects" replace />}
                      />
                      <Route path="/projects" element={<p>Projects</p>} />
                    </Routes>
                  </ProtectedLayout>
                }
              />
            </Routes>
          </AuthProvider>
        </BrowserRouter>
      </QueryClientProvider>
    )

    async function signIn(password: string) {
      fireEvent.change(await view.findByPlaceholderText('you@example.com'), {
        target: { value: 'person@example.test' },
      })
      fireEvent.change(view.getByPlaceholderText('Enter your password'), {
        target: { value: password },
      })
      fireEvent.click(view.getByRole('button', { name: 'Sign in' }))
    }

    await signIn('TemporaryPass2026!')
    const newPassword = 'SomeNewPassword2026!'
    fireEvent.change(await view.findByLabelText('New password'), {
      target: { value: newPassword },
    })
    fireEvent.change(view.getByLabelText('Confirm new password'), {
      target: { value: newPassword },
    })
    fireEvent.click(view.getByRole('button', { name: 'Change password' }))

    await view.findByRole('button', { name: 'Sign in' })
    expect(window.location.pathname).toBe(approvalPath)

    await signIn(newPassword)

    if (needsMfa) {
      fireEvent.change(await view.findByLabelText('Verification code'), {
        target: { value: '123456' },
      })
      fireEvent.click(view.getByRole('button', { name: 'Verify and continue' }))
    }
    expect(await view.findByText('Device approval')).toBeDefined()
    expect(window.location.pathname).toBe(approvalPath)
  }
)
