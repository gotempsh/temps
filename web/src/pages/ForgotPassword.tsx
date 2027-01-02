// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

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
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import {
  emailStatusOptions,
  requestPasswordResetMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { accountEmailCheckFailed } from '@/lib/account-email-status'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery } from '@tanstack/react-query'
import { AlertCircle, ArrowLeft, Loader2, MailCheck } from 'lucide-react'
import { useForm } from 'react-hook-form'
import { Link } from 'react-router'
import { z } from 'zod'
import { signInEmailSchemaFor } from '@/lib/sign-in-email'
import { usePageTitle } from '@/hooks/usePageTitle'
import { LanguageButton } from '@/components/language/LanguageMenu'
import { useText, type AreaTranslator } from '@/i18n'

const forgotPasswordSchemaFor = (t: AreaTranslator<'auth'>) =>
  z.object({ email: signInEmailSchemaFor(t) })

type ForgotPasswordFormData = z.infer<
  ReturnType<typeof forgotPasswordSchemaFor>
>

export const ForgotPassword = () => {
  const t = useText('auth')
  usePageTitle(t('forgot.pageTitle'))

  // The server only offers password reset when an email provider is
  // configured (request_password_reset returns 503 otherwise). Surface
  // that up front so the user isn't told "check your inbox" for an email
  // that will never arrive.
  const {
    data: emailStatus,
    refetch: recheckEmailStatus,
    isFetching: recheckingEmailStatus,
  } = useQuery(emailStatusOptions())
  // A failed check is not a missing setup: keep the form usable and offer a
  // retry instead of telling the user reset does not exist.
  const checkFailed = accountEmailCheckFailed(emailStatus)
  const resetAvailable =
    checkFailed || (emailStatus?.password_reset_available ?? true)

  const form = useForm<ForgotPasswordFormData>({
    resolver: zodResolver(forgotPasswordSchemaFor(t)),
    defaultValues: { email: '' },
  })

  // The request endpoint is enumeration-safe: it returns 200 whether or
  // not the account exists. The only error path is 503 (email provider
  // not configured), which the global mutation handler toasts — and we
  // also pre-gate the form on `resetAvailable` so it rarely fires.
  const requestReset = useMutation({
    ...requestPasswordResetMutation(),
    meta: { errorTitle: t('forgot.failed') },
  })

  const handleSubmit = async (data: ForgotPasswordFormData) => {
    await requestReset.mutateAsync({ body: { email: data.email } })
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
        </div>

        {requestReset.isSuccess ? (
          <Card className="w-full max-w-sm">
            <CardHeader>
              <div className="mb-2 flex size-10 items-center justify-center rounded-full bg-primary/10">
                <MailCheck className="size-5 text-primary" />
              </div>
              <CardTitle className="text-2xl">
                {t('forgot.sentTitle')}
              </CardTitle>
              <CardDescription>
                {t.rich('forgot.sent', {
                  email: form.getValues('email'),
                  b: (email) => (
                    <span className="font-medium text-foreground">{email}</span>
                  ),
                })}
              </CardDescription>
            </CardHeader>
            <CardContent>
              <Button asChild variant="outline" className="w-full">
                <Link to="/">
                  <ArrowLeft className="mr-2 h-4 w-4" />
                  {t('backToLogin')}
                </Link>
              </Button>
            </CardContent>
          </Card>
        ) : (
          <Card className="w-full max-w-sm">
            <CardHeader>
              <CardTitle className="text-2xl">{t('forgot.title')}</CardTitle>
              <CardDescription>{t('forgot.description')}</CardDescription>
            </CardHeader>
            <CardContent className="space-y-4">
              {checkFailed && (
                <Alert>
                  <AlertCircle className="h-4 w-4" />
                  <AlertTitle>{t('forgot.checkFailed')}</AlertTitle>
                  <AlertDescription className="space-y-2">
                    <p>{t('forgot.checkFailedDetail')}</p>
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => void recheckEmailStatus()}
                      disabled={recheckingEmailStatus}
                    >
                      {t('retry')}
                    </Button>
                  </AlertDescription>
                </Alert>
              )}

              {!resetAvailable && (
                <Alert variant="destructive">
                  <AlertCircle className="h-4 w-4" />
                  <AlertTitle>{t('forgot.unavailable')}</AlertTitle>
                  <AlertDescription>
                    {t('forgot.unavailableDetail')}
                  </AlertDescription>
                </Alert>
              )}

              <Form {...form}>
                <form
                  onSubmit={form.handleSubmit(handleSubmit)}
                  className="space-y-4"
                >
                  <FormField
                    control={form.control}
                    name="email"
                    render={({ field }) => (
                      <FormItem>
                        <FormLabel>{t('email.label')}</FormLabel>
                        <FormControl>
                          <Input
                            type="email"
                            placeholder="you@example.com"
                            autoComplete="email"
                            disabled={requestReset.isPending || !resetAvailable}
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
                    disabled={requestReset.isPending || !resetAvailable}
                  >
                    {requestReset.isPending ? (
                      <>
                        <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                        {t('forgot.submitting')}
                      </>
                    ) : (
                      t('forgot.submit')
                    )}
                  </Button>
                </form>
              </Form>

              <Button asChild variant="ghost" className="w-full">
                <Link to="/">
                  <ArrowLeft className="mr-2 h-4 w-4" />
                  {t('backToLogin')}
                </Link>
              </Button>
            </CardContent>
          </Card>
        )}
      </div>
    </div>
  )
}
