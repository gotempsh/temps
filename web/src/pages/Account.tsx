// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  changePasswordSelfMutation,
  getCurrentUserOptions,
  updateSelfMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { ProblemDetails } from '@/api/client'
import { SecondFactorsCard } from '@/components/account/SecondFactorsCard'
import { SignOutOfAppsCard } from '@/components/account/SignOutOfAppsCard'
import { SessionsCard } from '@/components/account/SessionsCard'
import { refreshOwnSessions } from '@/components/account/own-sessions'
import { SsoLinkCard } from '@/components/account/SsoLinkCard'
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
import { Badge } from '@/components/ui/badge'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { usePageTitle } from '@/hooks/usePageTitle'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Check, Circle, Loader2, X } from 'lucide-react'
import { useEffect } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'
import { useAuth } from '@/contexts/AuthContext'
import { announceMutationFailure } from '@/lib/mutation-error-toast'
import { cn } from '@/lib/utils'
import { SaveRow } from '@temps-sdk/ds'
import {
  PASSWORD_REQUIREMENTS,
  passwordRequirementResults,
  passwordSchema as passwordPolicySchema,
} from '@/lib/password-policy'

const formSchema = z.object({
  name: z.string().min(2, 'Name must be at least 2 characters'),
  email: z.string().email('Invalid email address'),
})

type FormValues = z.infer<typeof formSchema>

// Change-password form. Current + new + confirm + revoke. The server
// enforces the password policy; the client mirrors it and checks that the
// confirmation matches. An account with a second factor is asked to verify it
// through the shared verification prompt, not a field in this form.
const passwordSchema = z
  .object({
    current_password: z.string().min(1, 'Current password is required'),
    new_password: passwordPolicySchema,
    confirm_password: z.string().min(1, 'Please confirm your new password'),
    revoke_other_sessions: z.boolean(),
  })
  .refine((data) => data.new_password === data.confirm_password, {
    message: 'Passwords do not match',
    path: ['confirm_password'],
  })
  .refine((data) => data.new_password !== data.current_password, {
    message: 'New password must differ from the current one',
    path: ['new_password'],
  })

type PasswordValues = z.infer<typeof passwordSchema>

export function Account() {
  const { setBreadcrumbs } = useBreadcrumbs()
  const queryClient = useQueryClient()

  const { data: user, isLoading } = useQuery({
    ...getCurrentUserOptions(),
  })
  const { refetch } = useAuth()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()

  const form = useForm<FormValues>({
    resolver: zodResolver(formSchema),
    defaultValues: user
      ? {
          name: user.name,
          email: user.email ?? '',
        }
      : {
          name: '',
          email: '',
        },
  })

  const { mutate: updateUser, isPending } = useMutation({
    ...updateSelfMutation(),
    meta: {
      errorTitle: 'Failed to update account',
    },
    onSuccess: () => {
      toast.success('Account updated successfully')
      // What was sent is now what is saved, so Save goes quiet again.
      form.reset(form.getValues())
      refetch()
    },
    onError: (error, variables) => {
      // Only email changes are step-up gated server-side, but it's safe to
      // intercept unconditionally — this only fires on an actual 428.
      if (handleSensitiveActionError(error, () => updateUser(variables))) {
        return
      }
      const problem = error as { detail?: string; message?: string }
      toast.error(
        problem.detail || problem.message || 'Failed to update account'
      )
    },
  })

  // Change-password form. Server requires current_password as the re-auth
  // gate. revoke_other_sessions defaults to false to match the backend
  // default; checking it kicks every other session on submit.
  const passwordForm = useForm<PasswordValues>({
    resolver: zodResolver(passwordSchema),
    defaultValues: {
      current_password: '',
      new_password: '',
      confirm_password: '',
      revoke_other_sessions: false,
    },
  })
  const newPassword = useWatch({
    control: passwordForm.control,
    name: 'new_password',
  })
  const passwordStarted = newPassword.length > 0
  const requirementResults = passwordRequirementResults(newPassword)

  const { mutate: changePassword, isPending: isChangingPassword } = useMutation(
    {
      ...changePasswordSelfMutation(),
      meta: {
        errorTitle: 'Failed to change password',
      },
      onSuccess: (_data, variables) => {
        toast.success('Password changed successfully')
        passwordForm.reset()
        // Signing out the other sessions ended rows the session list shows.
        if (variables.body.revoke_other_sessions) {
          void refreshOwnSessions(queryClient)
        }
      },
      onError: (error, variables, _onMutateResult, context) => {
        // An account with a second factor has to verify it first: the server
        // answers with a step-up challenge, and the change is retried once
        // the prompt (passkey, authenticator code or recovery code) passes.
        if (
          handleSensitiveActionError(error, () => changePassword(variables))
        ) {
          return
        }
        announceMutationFailure(error as unknown as ProblemDetails, context)
      },
    }
  )

  useEffect(() => {
    setBreadcrumbs([{ label: 'Account' }])
  }, [setBreadcrumbs])

  usePageTitle('Account')

  function onSubmit(data: FormValues) {
    updateUser({
      body: data,
    })
  }

  const onChangePassword = (data: PasswordValues) => {
    changePassword({
      body: {
        current_password: data.current_password,
        new_password: data.new_password,
        revoke_other_sessions: data.revoke_other_sessions,
      },
    })
  }

  if (isLoading) {
    return <AccountSkeleton />
  }

  return (
    <div className="w-full space-y-6 px-4 py-6 sm:px-6 lg:px-8">
      {verificationDialog}
      <Card>
        <CardHeader>
          <CardTitle>Account settings</CardTitle>
          <CardDescription>Manage your account information</CardDescription>
        </CardHeader>
        <CardContent>
          <Form {...form}>
            <form onSubmit={form.handleSubmit(onSubmit)} className="space-y-4">
              <FormField
                control={form.control}
                name="name"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Name</FormLabel>
                    <FormControl>
                      <Input {...field} />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <FormField
                control={form.control}
                name="email"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Email</FormLabel>
                    <FormControl>
                      <Input {...field} type="email" />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              {/* Role — read-only. The user can't change their own role
                  here; that requires an admin via /users. Surfacing it
                  reduces the "what permissions do I have?" question that
                  drives a lot of console support traffic. */}
              {user?.role && (
                <div className="space-y-2">
                  <FormLabel>Role</FormLabel>
                  <div className="flex items-center gap-2">
                    <Badge
                      variant={user.role === 'admin' ? 'default' : 'secondary'}
                    >
                      {user.role}
                    </Badge>
                    <span className="text-xs text-muted-foreground">
                      Contact an administrator to change your role.
                    </span>
                  </div>
                </div>
              )}
              <SaveRow dirty={form.formState.isDirty} saving={isPending} />
            </form>
          </Form>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Change password</CardTitle>
          <CardDescription>
            Update your account password. You&apos;ll need your current password
            to confirm the change.
            {user?.mfa_enabled
              ? ' Because two-factor authentication is on, you will also be asked to verify with a passkey or a code.'
              : ''}
          </CardDescription>
        </CardHeader>
        <CardContent>
          <Form {...passwordForm}>
            <form
              onSubmit={passwordForm.handleSubmit(onChangePassword)}
              className="space-y-4"
            >
              <FormField
                control={passwordForm.control}
                name="current_password"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Current password</FormLabel>
                    <FormControl>
                      <Input
                        type="password"
                        autoComplete="current-password"
                        disabled={isChangingPassword}
                        {...field}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <FormField
                control={passwordForm.control}
                name="new_password"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>New password</FormLabel>
                    <FormControl>
                      <Input
                        type="password"
                        autoComplete="new-password"
                        disabled={isChangingPassword}
                        {...field}
                      />
                    </FormControl>
                    <FormMessage />
                    <ul
                      role="list"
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
                              <Check className="h-3.5 w-3.5 shrink-0 stroke-[2.5]" />
                            ) : passwordStarted ? (
                              <X className="h-3.5 w-3.5 shrink-0 stroke-[2.5]" />
                            ) : (
                              <Circle className="h-3.5 w-3.5 shrink-0 stroke-[2]" />
                            )}
                            <span>{requirement.label}</span>
                          </li>
                        )
                      })}
                    </ul>
                  </FormItem>
                )}
              />
              <FormField
                control={passwordForm.control}
                name="confirm_password"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Confirm new password</FormLabel>
                    <FormControl>
                      <Input
                        type="password"
                        autoComplete="new-password"
                        disabled={isChangingPassword}
                        {...field}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <FormField
                control={passwordForm.control}
                name="revoke_other_sessions"
                render={({ field }) => (
                  <FormItem className="flex flex-row items-start space-x-2 space-y-0">
                    <FormControl>
                      <Checkbox
                        checked={field.value}
                        onCheckedChange={field.onChange}
                        disabled={isChangingPassword}
                      />
                    </FormControl>
                    <div className="space-y-0.5 leading-none">
                      <FormLabel className="font-normal cursor-pointer">
                        Sign out of all other sessions
                      </FormLabel>
                      <p className="text-xs text-muted-foreground">
                        Revokes every session except this one. Recommended if
                        you&apos;re rotating because of a leak or shared device.
                      </p>
                    </div>
                  </FormItem>
                )}
              />
              <div className="flex justify-end">
                <Button type="submit" disabled={isChangingPassword}>
                  {isChangingPassword && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Change password
                </Button>
              </div>
            </form>
          </Form>
        </CardContent>
      </Card>

      <SecondFactorsCard
        onEnabledChange={() => {
          // `mfa_enabled` on the signed-in user drives copy on this page and
          // policy checks elsewhere, so refresh both copies of it.
          refetch()
          queryClient.invalidateQueries({
            queryKey: getCurrentUserOptions().queryKey,
          })
          // The first administrator with one turns on a rule that waited for
          // it.
          queryClient.invalidateQueries({ queryKey: ['platform-settings'] })
        }}
      />

      <SsoLinkCard />

      <SessionsCard />

      <SignOutOfAppsCard />
    </div>
  )
}

function AccountSkeleton() {
  return (
    <div className="w-full space-y-6 px-4 py-6 sm:px-6 lg:px-8">
      <Card>
        <CardHeader>
          <Skeleton className="h-8 w-[200px]" />
          <Skeleton className="h-4 w-[300px]" />
        </CardHeader>
        <CardContent className="space-y-4">
          <div className="space-y-2">
            <Skeleton className="h-4 w-[100px]" />
            <Skeleton className="h-10 w-full" />
          </div>
          <div className="space-y-2">
            <Skeleton className="h-4 w-[100px]" />
            <Skeleton className="h-10 w-full" />
          </div>
          <div className="flex justify-end">
            <Skeleton className="h-10 w-[120px]" />
          </div>
        </CardContent>
      </Card>
    </div>
  )
}
