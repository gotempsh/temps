// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { LoginForm } from '@/components/auth/login-form'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import {
  emailStatusOptions,
  loginMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { offerPasswordReset } from '@/lib/account-email-status'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertCircle } from 'lucide-react'
import { useMemo } from 'react'
import { toast } from 'sonner'
import { useNavigate, useSearchParams } from 'react-router'
import { useAuth } from '@/contexts/AuthContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { LanguageButton } from '@/components/language/LanguageMenu'
import { useText } from '@/i18n'
import { oidcErrorMessage } from '@/lib/oidc-login-errors'
import { consumeReturnTo, goToReturnTo } from '@/lib/return-to'

export const Login = () => {
  const t = useText('auth')
  usePageTitle(t('login.pageTitle'))
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const { refetch } = useAuth()
  const [searchParams] = useSearchParams()

  const { data: emailStatus } = useQuery(emailStatusOptions())

  const oidcError = useMemo(() => {
    if (searchParams.get('error') !== 'oidc_failed') {
      return null
    }
    // The server returns short opaque codes via `?reason=` (see
    // `login_error_code_for` in `oidc_handler.rs`) so we don't leak
    // raw IdP error text into the browser address bar / history /
    // Referer. Translate each known code into a user-facing message
    // here; unknown values fall through to a generic string.
    const reason = searchParams.get('reason')
    return oidcErrorMessage(t, reason)
  }, [searchParams, t])

  const login = useMutation({
    ...loginMutation(),
    meta: {
      errorTitle: t('login.failed'),
    },
    onSuccess: async (data) => {
      if (data.password_change_required) {
        navigate('/auth/change-password', { replace: true })
        return
      }

      // The password was right, but this server requires a second factor and
      // the account has none: the same step sets one up.
      if (data.mfa_required && data.mfa_enrollment_required) {
        navigate('/mfa-verify?enroll=1')
        return
      }

      if (data.mfa_required) {
        toast.success(t('login.needMfa'))
        navigate('/mfa-verify')
        return
      }

      if (data.mfa_enrollment_required && data.mfa_setup) {
        toast.success(t('login.needMfaSetup'))
        navigate('/auth/change-password', {
          replace: true,
          state: { mfaSetup: data.mfa_setup },
        })
        return
      }

      toast.success(t('login.done'))
      await queryClient.invalidateQueries({ queryKey: ['getCurrentUser'] })
      await refetch()
      goToReturnTo(navigate, consumeReturnTo('/dashboard'))
    },
  })

  // `mutate`, not `mutateAsync`: a rejected sign-in is reported by the
  // mutation's error handler (the "Login failed" toast) and must not also
  // escape this submit handler as an unhandled promise rejection.
  const handleSubmit = (data: { email: string; password: string }) => {
    login.mutate({ body: data })
  }

  return (
    <div className="relative flex min-h-screen flex-col items-center justify-center bg-background p-4">
      <LanguageButton className="absolute right-4 top-4" />
      <div className="w-full max-w-sm space-y-6">
        <div className="flex flex-col items-center space-y-6">
          <div className="flex items-center gap-3">
            <img src="/svg/temps-icon.svg" alt="" className="size-12" />
            <span className="text-2xl font-bold">Temps</span>
          </div>
          <div className="flex flex-col space-y-2 text-center">
            <h1 className="text-2xl font-semibold tracking-tight">
              {t('login.title')}
            </h1>
            <p className="text-sm text-muted-foreground">
              {t('login.description')}
            </p>
          </div>
        </div>

        {oidcError && (
          <Alert variant="destructive">
            <AlertCircle className="h-4 w-4" />
            <AlertTitle>{t('sso.failed')}</AlertTitle>
            <AlertDescription>{oidcError}</AlertDescription>
          </Alert>
        )}

        <LoginForm
          onSubmit={handleSubmit}
          isLoading={login.isPending}
          oidcProviders={emailStatus?.oidc_providers ?? []}
          passwordResetAvailable={offerPasswordReset(emailStatus)}
        />
      </div>
    </div>
  )
}
