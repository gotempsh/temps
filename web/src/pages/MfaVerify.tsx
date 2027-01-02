// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

'use client'

import {
  startMfaChallengePasskey,
  verifyMfaChallengePasskey,
  type ProblemDetails,
} from '@/api/client'
import {
  mfaChallengeMethodsOptions,
  startSsoMfaEnrollmentMutation,
  verifyMfaChallengeMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { MfaSetupMaterial } from '@/components/auth/MfaSetupMaterial'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import {
  Form,
  FormControl,
  FormField,
  FormItem,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertCircle, Fingerprint, Loader2 } from 'lucide-react'
import { useEffect } from 'react'
import { useForm } from 'react-hook-form'
import { useNavigate, useSearchParams } from 'react-router'
import { toast } from 'sonner'
import { useAuth } from '@/contexts/AuthContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { isMfaChallengeEnded } from '@/lib/mfaChallengeProblem'
import { announceMutationFailure } from '@/lib/mutation-error-toast'
import {
  consumeReturnTo,
  goToReturnTo,
  rememberReturnTo,
} from '@/lib/return-to'
import {
  PasskeyError,
  getPasskeyAssertion,
  isPasskeySupported,
} from '@/lib/webauthn'
import * as z from 'zod'

/** What to ask for, given the factors the account signing in has. */
function signInPrompt(
  hasAuthenticatorApp: boolean,
  passkeyOffered: boolean,
  codeAccepted: boolean
): string {
  if (hasAuthenticatorApp) {
    return passkeyOffered
      ? 'Use a passkey, or enter the 6-digit code from your authenticator app or one of your recovery codes'
      : 'Enter the 6-digit code from your authenticator app, or one of your recovery codes'
  }
  if (codeAccepted) {
    return passkeyOffered
      ? 'Use a passkey, or enter one of your recovery codes'
      : 'Enter one of your recovery codes'
  }
  // Passkeys only, and every recovery code is spent.
  return passkeyOffered
    ? 'Use your passkey to finish signing in'
    : 'This account signs in with a passkey, and this browser cannot use one on this page. Open the console at its configured address in a browser that supports passkeys, or ask an administrator to reset your two-factor authentication.'
}

const formSchema = z.object({
  // A 6-digit authenticator code, or a recovery code (current codes are
  // `XXXXX-XXXXX`; codes issued by older versions are 6 digits).
  code: z
    .string()
    .trim()
    .min(6, 'Enter a 6-digit code or a recovery code')
    .max(32, 'Enter a 6-digit code or a recovery code'),
})

type FormValues = z.infer<typeof formSchema>

export const MfaVerify = () => {
  usePageTitle('Verify MFA')
  const navigate = useNavigate()
  const [searchParams] = useSearchParams()
  const queryClient = useQueryClient()
  const { refetch } = useAuth()

  // The OIDC callback handler may set `?return_to=` when SSO ran on
  // a different tab / private window than the one that captured the
  // deep-link target in sessionStorage. Query param wins because
  // the server signed off on it (it round-tripped through
  // sanitize_return_to in oidc_service.rs); sessionStorage is only
  // a fallback for the same-tab login flow.
  const queryReturnTo = searchParams.get('return_to')
  // `?enroll=1` comes from the SSO callback and from a password sign-in when
  // this instance requires a second factor and the account has none yet: the
  // sign-in waits here until one is set up and confirmed.
  const enrolling = searchParams.get('enroll') === '1'

  const startEnrollment = useMutation({
    ...startSsoMfaEnrollmentMutation(),
    meta: {
      errorTitle: 'Could not start MFA setup',
    },
    onError: (error, _variables, _onMutateResult, context) => {
      announceMutationFailure(error as unknown as ProblemDetails, context)
      if (isMfaChallengeEnded(error)) {
        rememberReturnTo(queryReturnTo)
        navigate('/', { replace: true })
      }
    },
  })

  const form = useForm<FormValues>({
    resolver: zodResolver(formSchema),
    defaultValues: {
      code: '',
    },
  })

  // Which factors the pending sign-in can be completed with. Until this
  // loads only the code field is shown. A sign-in that is setting up its
  // first factor has none to choose from.
  const methods = useQuery({
    ...mfaChallengeMethodsOptions(),
    enabled: !enrolling,
    retry: false,
    staleTime: 0,
    // The answer belongs to one pending sign-in. Kept after the page is
    // left, it would describe the previous account when the next look-up
    // fails.
    gcTime: 0,
  })
  // When the latest look-up failed, what an earlier one answered is not
  // used: it may be about another sign-in.
  const known = methods.isError ? undefined : methods.data
  const passkeyOffered =
    !enrolling && known?.passkey === true && isPasskeySupported()
  const hasAuthenticatorApp = enrolling || (known?.totp ?? true)
  // Whether a code can complete this sign-in: not when the account's factors
  // are passkeys and its recovery codes are all spent.
  const codeAccepted = hasAuthenticatorApp || (known?.recovery_code ?? true)
  // The answer is not known, so a passkey the account may have is not
  // offered: say so and let them ask again, instead of showing a code field
  // as if that were all there is.
  const methodsError = enrolling ? null : methods.error
  const methodsUnknown = methodsError !== null
  // The sign-in attempt ended before anything was entered.
  useEffect(() => {
    if (!isMfaChallengeEnded(methodsError)) return
    rememberReturnTo(queryReturnTo)
    navigate('/', { replace: true })
  }, [methodsError, navigate, queryReturnTo])

  const completeSignIn = async () => {
    toast.success('MFA verified successfully')
    // Invalidate and refetch user data
    await queryClient.invalidateQueries({ queryKey: ['getCurrentUser'] })
    await refetch()
    // Navigate using React Router, honoring the pre-login return path if any.
    // Server-supplied query param (set by the OIDC callback) wins over
    // the sessionStorage fallback because it survives tab switches.
    // Same allow-list as `validate_return_to` on the server: must
    // start with `/`, must not be scheme-relative (`//`), and must
    // not contain `\` (Chrome/Edge normalise `/\evil.com` to
    // `//evil.com` and treat it as scheme-relative → open redirect).
    const isSafeRelativePath = (p: string | null): p is string =>
      !!p && p.startsWith('/') && !p.startsWith('//') && !p.includes('\\')
    const target = isSafeRelativePath(queryReturnTo)
      ? queryReturnTo
      : consumeReturnTo('/dashboard')
    goToReturnTo(navigate, target)
  }

  // The sign-in attempt is over (too many failures, or it expired): nothing
  // can complete it any more, so return to the password step.
  const restartIfChallengeEnded = (error: unknown) => {
    if (!isMfaChallengeEnded(error)) return
    // An SSO sign-in may carry its only destination in `?return_to=`;
    // keep it for the next sign-in instead of dropping it here.
    rememberReturnTo(queryReturnTo)
    form.reset()
    navigate('/', { replace: true })
  }

  const verifyMfaChallenge = useMutation({
    ...verifyMfaChallengeMutation(),
    meta: {
      errorTitle: 'MFA verification failed',
    },
    onError: (error, _variables, _onMutateResult, context) => {
      // A per-mutation onError replaces the app-wide default one, so announce
      // the failure here: a wrong code, a lockout and an ended sign-in all
      // need the server's reason on screen.
      announceMutationFailure(error as unknown as ProblemDetails, context)
      restartIfChallengeEnded(error)
    },
    onSuccess: completeSignIn,
  })

  const verifyWithPasskey = useMutation({
    mutationFn: async () => {
      const started = await startMfaChallengePasskey({ throwOnError: true })
      const credential = await getPasskeyAssertion(started.data.options)
      await verifyMfaChallengePasskey({
        body: { credential },
        throwOnError: true,
      })
    },
    meta: {
      errorTitle: 'Passkey verification failed',
    },
    onError: (error, _variables, _onMutateResult, context) => {
      if (error instanceof PasskeyError) {
        // The browser prompt did not produce an answer; nothing was sent, so
        // the sign-in is still open for another try or a code.
        toast.error('Passkey not used', { description: error.message })
        return
      }
      announceMutationFailure(error as unknown as ProblemDetails, context)
      restartIfChallengeEnded(error)
    },
    onSuccess: completeSignIn,
  })
  const isVerifying =
    verifyMfaChallenge.isPending || verifyWithPasskey.isPending

  const onSubmit = async (data: FormValues) => {
    verifyMfaChallenge.mutate({
      body: {
        code: data.code,
      },
    })
  }

  return (
    <div className="flex min-h-screen flex-col items-center justify-center bg-background p-4">
      <div className="mx-auto flex w-full flex-col justify-center space-y-6 sm:w-[350px]">
        <div className="flex flex-col space-y-2 text-center">
          <h1 className="text-2xl font-semibold tracking-tight">
            {enrolling
              ? 'Set up two-factor authentication'
              : 'Two-factor authentication'}
          </h1>
          <p className="text-sm text-muted-foreground">
            {enrolling
              ? 'Your account needs a second factor on this server. Scan the code with an authenticator app, then enter the 6-digit code it shows.'
              : signInPrompt(hasAuthenticatorApp, passkeyOffered, codeAccepted)}
          </p>
        </div>

        {methodsUnknown ? (
          <Alert variant="warning">
            <AlertCircle className="h-4 w-4" />
            <AlertDescription className="space-y-2">
              <p>
                Temps could not check which second factors this sign-in accepts,
                so a passkey is not offered yet. Try again, or enter a code if
                you have one.
              </p>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => methods.refetch()}
                disabled={methods.isFetching}
              >
                Try again
              </Button>
            </AlertDescription>
          </Alert>
        ) : null}

        {passkeyOffered ? (
          <div className="space-y-3">
            <Button
              type="button"
              className="w-full"
              onClick={() => verifyWithPasskey.mutate()}
              disabled={isVerifying}
            >
              {verifyWithPasskey.isPending ? (
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              ) : (
                <Fingerprint className="mr-2 h-4 w-4" />
              )}
              Use a passkey
            </Button>
            {codeAccepted ? (
              <p className="text-center text-xs text-muted-foreground">
                or enter a code instead
              </p>
            ) : null}
          </div>
        ) : null}
        {known?.passkey_unavailable_reason ? (
          <p className="text-center text-xs text-muted-foreground">
            Your passkeys cannot be used right now:{' '}
            {known.passkey_unavailable_reason}
            {codeAccepted ? ' Use a code instead.' : null}
          </p>
        ) : null}

        {enrolling && !startEnrollment.data ? (
          <Button
            type="button"
            className="w-full"
            onClick={() => startEnrollment.mutate({})}
            disabled={startEnrollment.isPending}
          >
            {startEnrollment.isPending
              ? 'Preparing...'
              : 'Set up authenticator'}
          </Button>
        ) : null}
        {startEnrollment.data ? (
          <MfaSetupMaterial setup={startEnrollment.data} />
        ) : null}

        <Form {...form}>
          <form
            onSubmit={form.handleSubmit(onSubmit)}
            className="space-y-4"
            hidden={!codeAccepted}
          >
            <FormField
              control={form.control}
              name="code"
              render={({ field }) => (
                <FormItem>
                  <FormControl>
                    <Input
                      {...field}
                      placeholder={
                        hasAuthenticatorApp ? '000000' : 'Recovery code'
                      }
                      type="text"
                      maxLength={32}
                      autoCapitalize="characters"
                      spellCheck={false}
                      className="text-center text-lg tracking-widest"
                      autoComplete="one-time-code"
                    />
                  </FormControl>
                  <FormMessage />
                </FormItem>
              )}
            />
            <Button
              type="submit"
              className="w-full"
              variant={passkeyOffered ? 'outline' : 'default'}
              disabled={isVerifying || (enrolling && !startEnrollment.data)}
            >
              {verifyMfaChallenge.isPending ? 'Verifying...' : 'Verify'}
            </Button>
          </form>
        </Form>

        <p className="px-8 text-center text-sm text-muted-foreground">
          Can&apos;t verify right now?{' '}
          <button
            onClick={() => {
              navigate('/')
            }}
            className="underline underline-offset-4 hover:text-primary"
          >
            Go back to login
          </button>
        </p>
      </div>
    </div>
  )
}
