// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  changeRequiredPasswordMutation,
  verifyMfaChallengeMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { MfaSetupResponse } from '@/api/client'
import { useAuth } from '@/contexts/AuthContext'
import {
  consumeReturnTo,
  goToReturnTo,
  signInReturnPath,
} from '@/lib/return-to'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import {
  Form,
  FormControl,
  FormDescription,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { ScrollRegion } from '@/components/ui/scroll-region'
import { usePageTitle } from '@/hooks/usePageTitle'
import { LanguageButton } from '@/components/language/LanguageMenu'
import { useText, type AreaTranslator } from '@/i18n'
import {
  PASSWORD_REQUIREMENTS,
  passwordRequirementResults,
  passwordSchemaFor,
} from '@/lib/password-policy'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation } from '@tanstack/react-query'
import { Check, Circle, Loader2 } from 'lucide-react'
import { useState } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { useLocation, useNavigate } from 'react-router'
import { toast } from 'sonner'
import { z } from 'zod'

const requiredPasswordChangeSchemaFor = (t: AreaTranslator<'auth'>) =>
  z
    .object({
      newPassword: passwordSchemaFor(t),
      confirmPassword: z.string(),
    })
    .refine((data) => data.newPassword === data.confirmPassword, {
      message: t('password.error.mismatch'),
      path: ['confirmPassword'],
    })

type RequiredPasswordChangeFormData = z.infer<
  ReturnType<typeof requiredPasswordChangeSchemaFor>
>

const mfaCodeSchemaFor = (t: AreaTranslator<'auth'>) =>
  z.object({ code: z.string().regex(/^\d{6}$/, t('mfa.error.sixDigits')) })

type MfaCodeFormData = z.infer<ReturnType<typeof mfaCodeSchemaFor>>

export function RequiredPasswordChange() {
  const t = useText('auth')
  usePageTitle(t('required.title'))
  const navigate = useNavigate()
  const { refetch } = useAuth()
  const location = useLocation()
  const resumedSetup = (
    location.state as { mfaSetup?: MfaSetupResponse } | null
  )?.mfaSetup
  const [mfaSetup, setMfaSetup] = useState<MfaSetupResponse | null>(
    resumedSetup ?? null
  )
  const form = useForm<RequiredPasswordChangeFormData>({
    resolver: zodResolver(requiredPasswordChangeSchemaFor(t)),
    defaultValues: { newPassword: '', confirmPassword: '' },
  })
  const newPassword = useWatch({ control: form.control, name: 'newPassword' })
  const requirementResults = passwordRequirementResults(newPassword)
  const mfaForm = useForm<MfaCodeFormData>({
    resolver: zodResolver(mfaCodeSchemaFor(t)),
    defaultValues: { code: '' },
  })

  const changePassword = useMutation({
    ...changeRequiredPasswordMutation(),
    meta: { errorTitle: t('required.failed') },
    onSuccess: async (data) => {
      if (data.mfa_enrollment_required && data.mfa_setup) {
        setMfaSetup(data.mfa_setup)
        toast.success(t('required.changedMfa'))
        return
      }
      toast.success(t('required.changed'))
      // The server revoked the session. Refresh auth before entering the
      // sign-in page so cached user data cannot send us into the console.
      await refetch()
      navigate(signInReturnPath(), { replace: true })
    },
  })

  const verifyMfa = useMutation({
    ...verifyMfaChallengeMutation(),
    meta: { errorTitle: t('mfa.failed') },
    onSuccess: async () => {
      toast.success(t('mfa.enabled'))
      await refetch()
      goToReturnTo(navigate, consumeReturnTo('/dashboard'))
    },
  })

  const handleSubmit = async (data: RequiredPasswordChangeFormData) => {
    await changePassword.mutateAsync({
      body: { new_password: data.newPassword },
    })
  }

  if (mfaSetup) {
    return (
      <div className="relative flex min-h-dvh flex-col items-center justify-center bg-background p-4">
        <LanguageButton className="absolute right-4 top-4" />
        <Card className="w-full max-w-lg">
          <CardHeader>
            <CardTitle>{t('required.secureTitle')}</CardTitle>
            <CardDescription>{t('required.secureDescription')}</CardDescription>
          </CardHeader>
          <CardContent className="space-y-5">
            <div className="flex justify-center">
              <img
                src={mfaSetup.qr_code}
                alt={t('mfa.qr')}
                className="size-48 rounded-md border bg-white p-2"
              />
            </div>
            <div className="space-y-2 text-sm">
              <div className="font-medium">{t('mfa.manualKey')}</div>
              <ScrollRegion
                className="rounded-md bg-muted p-3"
                regionLabel={t('mfa.manualKeyRegion')}
              >
                <code className="block w-max font-mono">
                  {mfaSetup.secret_key}
                </code>
              </ScrollRegion>
            </div>
            {mfaSetup.recovery_codes.length > 0 ? (
              <div className="space-y-2 text-sm">
                <div className="font-medium">{t('mfa.recoveryCodes')}</div>
                <p className="text-muted-foreground">{t('mfa.recoveryHint')}</p>
                <div className="grid grid-cols-2 gap-2 rounded-md bg-muted p-3 font-mono">
                  {mfaSetup.recovery_codes.map((code) => (
                    <code key={code}>{code}</code>
                  ))}
                </div>
              </div>
            ) : (
              <p className="text-sm text-destructive">
                {t('mfa.recoveryMissing')}
              </p>
            )}
            <Form {...mfaForm}>
              <form
                onSubmit={mfaForm.handleSubmit((data) =>
                  verifyMfa.mutate({ body: data })
                )}
                className="space-y-4"
              >
                <FormField
                  control={mfaForm.control}
                  name="code"
                  render={({ field }) => (
                    <FormItem>
                      <FormLabel>{t('mfa.codeLabel')}</FormLabel>
                      <FormControl>
                        <Input
                          {...field}
                          inputMode="numeric"
                          autoComplete="one-time-code"
                          maxLength={6}
                          placeholder="000000"
                        />
                      </FormControl>
                      <FormMessage />
                    </FormItem>
                  )}
                />
                <Button
                  type="submit"
                  className="w-full"
                  disabled={
                    verifyMfa.isPending || mfaSetup.recovery_codes.length === 0
                  }
                >
                  {verifyMfa.isPending && (
                    <Loader2 className="size-4 animate-spin" />
                  )}
                  {t('mfa.verifyContinue')}
                </Button>
              </form>
            </Form>
          </CardContent>
        </Card>
      </div>
    )
  }

  return (
    <div className="relative flex min-h-dvh flex-col items-center justify-center bg-background p-4">
      <LanguageButton className="absolute right-4 top-4" />
      <div className="w-full max-w-md space-y-6">
        <div className="flex items-center justify-center gap-3">
          <img src="/svg/temps-icon.svg" alt="" className="size-12" />
          <div className="text-2xl font-semibold">Temps</div>
        </div>

        <Card>
          <CardHeader>
            <CardTitle className="text-balance text-2xl font-semibold tracking-tight">
              {t('required.title')}
            </CardTitle>
            <CardDescription className="text-pretty text-base sm:text-sm">
              {t('required.description')}
            </CardDescription>
          </CardHeader>
          <CardContent>
            <Form {...form}>
              <form
                onSubmit={form.handleSubmit(handleSubmit)}
                className="space-y-5"
              >
                <FormField
                  control={form.control}
                  name="newPassword"
                  render={({ field }) => (
                    <FormItem>
                      <FormLabel>{t('password.new')}</FormLabel>
                      <FormControl>
                        <Input
                          type="password"
                          autoComplete="new-password"
                          placeholder={t('password.newPlaceholder')}
                          disabled={changePassword.isPending}
                          {...field}
                        />
                      </FormControl>
                      <FormDescription>
                        {t('required.rulesBelow')}
                      </FormDescription>
                      <FormMessage />
                      <ul role="list" className="grid gap-2 sm:grid-cols-2">
                        {PASSWORD_REQUIREMENTS.map((requirement, index) => {
                          const met = requirementResults[index]?.met ?? false
                          return (
                            <li
                              key={requirement.id}
                              className="flex items-baseline gap-2 text-base text-muted-foreground sm:text-sm"
                            >
                              {met ? (
                                <Check className="size-4 h-lh shrink-0 stroke-emerald-600" />
                              ) : (
                                <Circle className="size-4 h-lh shrink-0 stroke-muted-foreground" />
                              )}
                              <div>{t(`password.rule.${requirement.id}`)}</div>
                            </li>
                          )
                        })}
                      </ul>
                    </FormItem>
                  )}
                />
                <FormField
                  control={form.control}
                  name="confirmPassword"
                  render={({ field }) => (
                    <FormItem>
                      <FormLabel>{t('password.confirmNew')}</FormLabel>
                      <FormControl>
                        <Input
                          type="password"
                          autoComplete="new-password"
                          placeholder={t('password.confirmPlaceholder')}
                          disabled={changePassword.isPending}
                          {...field}
                        />
                      </FormControl>
                      <FormMessage />
                    </FormItem>
                  )}
                />
                <Button
                  type="submit"
                  className="w-full"
                  disabled={changePassword.isPending}
                >
                  {changePassword.isPending && (
                    <Loader2 className="size-4 shrink-0 animate-spin" />
                  )}
                  {changePassword.isPending
                    ? t('required.submitting')
                    : t('required.submit')}
                </Button>
              </form>
            </Form>
          </CardContent>
        </Card>
      </div>
    </div>
  )
}
