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
  FormDescription,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { resetPasswordMutation } from '@/api/client/@tanstack/react-query.gen'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation } from '@tanstack/react-query'
import { AlertCircle, ArrowLeft, Check, Circle, Loader2, X } from 'lucide-react'
import { useForm, useWatch } from 'react-hook-form'
import { Link, useNavigate, useSearchParams } from 'react-router'
import { toast } from 'sonner'
import { z } from 'zod'
import { usePageTitle } from '@/hooks/usePageTitle'
import { LanguageButton } from '@/components/language/LanguageMenu'
import { useText, type AreaTranslator } from '@/i18n'
import { cn } from '@/lib/utils'
import {
  PASSWORD_REQUIREMENTS,
  passwordRequirementResults,
  passwordSchemaFor,
} from '@/lib/password-policy'

const resetPasswordSchemaFor = (t: AreaTranslator<'auth'>) =>
  z
    .object({
      newPassword: passwordSchemaFor(t),
      confirmPassword: z.string(),
    })
    .refine((data) => data.newPassword === data.confirmPassword, {
      message: t('password.error.mismatch'),
      path: ['confirmPassword'],
    })

type ResetPasswordFormData = z.infer<ReturnType<typeof resetPasswordSchemaFor>>

export const ResetPassword = () => {
  const t = useText('auth')
  usePageTitle(t('reset.pageTitle'))
  const navigate = useNavigate()
  const [searchParams] = useSearchParams()
  const token = searchParams.get('token') ?? ''

  const form = useForm<ResetPasswordFormData>({
    resolver: zodResolver(resetPasswordSchemaFor(t)),
    defaultValues: { newPassword: '', confirmPassword: '' },
  })
  const newPassword = useWatch({ control: form.control, name: 'newPassword' })
  const passwordStarted = newPassword.length > 0
  const requirementResults = passwordRequirementResults(newPassword)

  const resetPassword = useMutation({
    ...resetPasswordMutation(),
    meta: { errorTitle: t('reset.failed') },
    onSuccess: () => {
      toast.success(t('reset.done'))
      // Root renders the login screen when logged out (there is no
      // dedicated /login route — ProtectedLayout shows <Login /> on the
      // unauthenticated root).
      navigate('/', { replace: true })
    },
  })

  const handleSubmit = async (data: ResetPasswordFormData) => {
    if (resetPassword.isPending) return
    await resetPassword.mutateAsync({
      body: { token, new_password: data.newPassword },
    })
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

        {token ? (
          <Card className="w-full max-w-sm">
            <CardHeader>
              <CardTitle className="text-2xl">{t('reset.title')}</CardTitle>
              <CardDescription>{t('reset.description')}</CardDescription>
            </CardHeader>
            <CardContent>
              <Form {...form}>
                <form
                  onSubmit={form.handleSubmit(handleSubmit)}
                  className="space-y-4"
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
                            placeholder={t('password.newPlaceholder')}
                            autoComplete="new-password"
                            disabled={
                              resetPassword.isPending ||
                              form.formState.isSubmitting
                            }
                            {...field}
                          />
                        </FormControl>
                        <FormDescription className="sr-only">
                          {t('password.rulesBelow')}
                        </FormDescription>
                        <FormMessage />
                        <ul
                          role="list"
                          aria-live="polite"
                          aria-label={t('password.rules')}
                          className="grid gap-1.5 pt-2 sm:grid-cols-2"
                        >
                          {PASSWORD_REQUIREMENTS.map((requirement, index) => {
                            const met = requirementResults[index]?.met ?? false
                            return (
                              <li
                                key={requirement.id}
                                className={cn(
                                  'flex items-center gap-1.5 text-xs transition-colors',
                                  met
                                    ? 'text-emerald-700 dark:text-emerald-400 font-medium'
                                    : passwordStarted
                                      ? 'text-rose-700 dark:text-rose-500 font-medium'
                                      : 'text-muted-foreground'
                                )}
                              >
                                {met ? (
                                  <Check
                                    aria-hidden="true"
                                    className="h-3.5 w-3.5 shrink-0 stroke-[2.5]"
                                  />
                                ) : passwordStarted ? (
                                  <X
                                    aria-hidden="true"
                                    className="h-3.5 w-3.5 shrink-0 stroke-[2.5]"
                                  />
                                ) : (
                                  <Circle
                                    aria-hidden="true"
                                    className="h-3.5 w-3.5 shrink-0 stroke-[2]"
                                  />
                                )}
                                <span>
                                  {t(`password.rule.${requirement.id}`)}
                                </span>
                                <span className="sr-only">
                                  {met
                                    ? t('password.met')
                                    : passwordStarted
                                      ? t('password.notMet')
                                      : t('password.notChecked')}
                                </span>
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
                        <FormLabel>{t('password.confirm')}</FormLabel>
                        <FormControl>
                          <Input
                            type="password"
                            placeholder={t('password.confirmPlaceholder')}
                            autoComplete="new-password"
                            disabled={
                              resetPassword.isPending ||
                              form.formState.isSubmitting
                            }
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
                    disabled={
                      resetPassword.isPending || form.formState.isSubmitting
                    }
                  >
                    {resetPassword.isPending || form.formState.isSubmitting ? (
                      <>
                        <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                        {t('reset.submitting')}
                      </>
                    ) : (
                      t('reset.submit')
                    )}
                  </Button>
                </form>
              </Form>
            </CardContent>
          </Card>
        ) : (
          <Card className="w-full max-w-sm">
            <CardHeader>
              <CardTitle className="text-2xl">
                {t('reset.invalidTitle')}
              </CardTitle>
            </CardHeader>
            <CardContent className="space-y-4">
              <Alert variant="destructive">
                <AlertCircle className="h-4 w-4" />
                <AlertTitle>{t('reset.missingToken')}</AlertTitle>
                <AlertDescription>
                  {t('reset.missingTokenDetail')}
                </AlertDescription>
              </Alert>
              <Button asChild variant="outline" className="w-full">
                <Link to="/forgot-password">{t('reset.requestNew')}</Link>
              </Button>
            </CardContent>
          </Card>
        )}

        <Button asChild variant="ghost" className="w-full">
          <Link to="/">
            <ArrowLeft className="mr-2 h-4 w-4" />
            {t('backToLogin')}
          </Link>
        </Button>
      </div>
    </div>
  )
}
