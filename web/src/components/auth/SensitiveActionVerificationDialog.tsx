// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  startStepUpPasskey,
  verifyStepUp,
  verifyStepUpPasskey,
  type ProblemDetails,
} from '@/api/client'
import {
  getMfaStatusOptions,
  getMfaStatusQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import {
  canCloseSensitiveActionDialog,
  sensitiveActionErrorMessage,
} from '@/lib/sensitiveActionProblem'
import {
  PasskeyError,
  getPasskeyAssertion,
  isPasskeySupported,
} from '@/lib/webauthn'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertCircle, Fingerprint, KeyRound, Loader2 } from 'lucide-react'
import { FormEvent, useState } from 'react'
import { Link } from 'react-router'

interface SensitiveActionVerificationDialogProps {
  open: boolean
  mfaSetupRequired: boolean
  onOpenChange: (open: boolean) => void
  onVerified: () => void
}

export function SensitiveActionVerificationDialog({
  open,
  mfaSetupRequired,
  onOpenChange,
  onVerified,
}: SensitiveActionVerificationDialogProps) {
  const [code, setCode] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [isVerifying, setIsVerifying] = useState(false)
  const queryClient = useQueryClient()
  const isAdmin = useIsInstanceAdmin()

  // Which factors the account has decides what is offered: a passkey
  // button when it has one, and a code field worded for what the code can
  // be. Until that is known the code field is shown, which always works.
  const factors = useQuery({
    ...getMfaStatusOptions(),
    enabled: open && !mfaSetupRequired,
    staleTime: 0,
  })
  const passkeyOffered =
    (factors.data?.passkey_count ?? 0) > 0 &&
    factors.data?.passkeys.configured === true &&
    isPasskeySupported()
  // The instance lost the address passkeys are bound to: no browser can use
  // one until it is set again.
  const passkeysUnconfigured =
    (factors.data?.passkey_count ?? 0) > 0 &&
    factors.data?.passkeys.configured === false
  const hasAuthenticatorApp = factors.data?.totp_enabled ?? true
  const codeLabel = hasAuthenticatorApp
    ? 'TOTP or recovery code'
    : 'Recovery code'
  // An account whose factors are passkeys and whose recovery codes are all
  // spent has no code to enter, so it is not asked for one.
  const codeAccepted =
    hasAuthenticatorApp || (factors.data?.recovery_codes_remaining ?? 1) > 0

  // A recovery code is spent by the verification itself, whatever happens to
  // the action it was for, so what the account page says is left is re-read.
  // A read still in flight was answered before the code was spent and would
  // count as the fresh one, so it is dropped first.
  const finishVerification = () => {
    const queryKey = getMfaStatusQueryKey()
    void queryClient
      .cancelQueries({ queryKey })
      .then(() => queryClient.invalidateQueries({ queryKey }))
    onVerified()
  }

  const handleOpenChange = (nextOpen: boolean) => {
    if (!nextOpen && !canCloseSensitiveActionDialog(isVerifying)) return
    if (!nextOpen) {
      setCode('')
      setError(null)
    }
    onOpenChange(nextOpen)
  }

  const verify = async (event: FormEvent) => {
    event.preventDefault()
    const trimmedCode = code.trim()
    if (!trimmedCode) {
      setError(
        hasAuthenticatorApp
          ? 'Enter a TOTP code or recovery code.'
          : 'Enter a recovery code.'
      )
      return
    }

    setIsVerifying(true)
    setError(null)
    try {
      const response = await verifyStepUp({ body: { code: trimmedCode } })
      if (response.error) {
        const problem = response.error as ProblemDetails
        throw new Error(problem?.detail || 'Verification failed. Try again.')
      }
      setCode('')
      setError(null)
      finishVerification()
    } catch (verificationError) {
      setError(
        verificationError instanceof Error
          ? verificationError.message
          : 'Verification failed. Try again.'
      )
    } finally {
      setIsVerifying(false)
    }
  }

  const verifyWithPasskey = async () => {
    setIsVerifying(true)
    setError(null)
    try {
      const started = await startStepUpPasskey({ throwOnError: true })
      const credential = await getPasskeyAssertion(started.data.options)
      await verifyStepUpPasskey({ body: { credential }, throwOnError: true })
      setCode('')
      finishVerification()
    } catch (verificationError) {
      setError(
        verificationError instanceof PasskeyError
          ? verificationError.message
          : sensitiveActionErrorMessage(
              verificationError,
              'Verification failed. Try again.'
            )
      )
    } finally {
      setIsVerifying(false)
    }
  }

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent
        onEscapeKeyDown={(event) => {
          if (isVerifying) event.preventDefault()
        }}
        onPointerDownOutside={(event) => {
          if (isVerifying) event.preventDefault()
        }}
      >
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <KeyRound className="h-5 w-5" />
            Verify this sensitive action
          </DialogTitle>
          <DialogDescription>
            Confirm your identity before Temps continues. Verification applies
            only to this browser session and expires after five minutes.
          </DialogDescription>
        </DialogHeader>

        {/* Only reachable when an operator has registered a policy that
            mandates MFA enrolment. The default policy no longer demands
            step-up from users with no enrolled factor — that was a dead end
            for anyone who hadn't set up MFA, and on a fresh instance it left
            the first admin unable to create an API key at all. Kept so a
            stricter custom authorizer still renders something actionable. */}
        {mfaSetupRequired ? (
          <div className="space-y-4">
            <Alert variant="warning">
              <AlertCircle className="h-4 w-4" />
              <AlertDescription>
                This instance requires multi-factor authentication for sensitive
                actions. Set up MFA on your account to continue.
              </AlertDescription>
            </Alert>
            <DialogFooter>
              <Button variant="outline" onClick={() => handleOpenChange(false)}>
                Cancel
              </Button>
              <Button asChild>
                <Link to="/account" onClick={() => handleOpenChange(false)}>
                  Configure MFA
                </Link>
              </Button>
            </DialogFooter>
          </div>
        ) : (
          <form onSubmit={verify} className="space-y-4">
            {passkeyOffered && (
              <div className="space-y-3">
                <Button
                  type="button"
                  className="w-full"
                  onClick={verifyWithPasskey}
                  disabled={isVerifying}
                >
                  {isVerifying ? (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  ) : (
                    <Fingerprint className="mr-2 h-4 w-4" />
                  )}
                  Use a passkey
                </Button>
                {codeAccepted && (
                  <p className="text-center text-xs text-muted-foreground">
                    or enter a code instead
                  </p>
                )}
              </div>
            )}
            {codeAccepted && (
              <div className="space-y-2">
                <Label htmlFor="sensitive-action-code">{codeLabel}</Label>
                <Input
                  id="sensitive-action-code"
                  value={code}
                  onChange={(event) => setCode(event.target.value)}
                  autoComplete="one-time-code"
                  autoFocus={!passkeyOffered}
                  disabled={isVerifying}
                />
              </div>
            )}
            {!codeAccepted && !passkeyOffered && passkeysUnconfigured && (
              <Alert variant="warning">
                <AlertCircle className="h-4 w-4" />
                <AlertDescription className="space-y-2">
                  <p className="[overflow-wrap:anywhere]">
                    This account verifies with a passkey, and passkeys are not
                    available on this instance right now.{' '}
                    {factors.data?.passkeys.reason ??
                      'The instance address is not configured for them.'}
                    {!isAdmin &&
                      ' Ask an administrator to set the external URL.'}
                  </p>
                  {/* Only an administrator can open the settings form. */}
                  {isAdmin && factors.data?.passkeys.setup_path && (
                    <Button asChild variant="outline" size="sm">
                      <Link
                        to={factors.data.passkeys.setup_path}
                        onClick={() => handleOpenChange(false)}
                      >
                        Set external URL
                      </Link>
                    </Button>
                  )}
                </AlertDescription>
              </Alert>
            )}
            {!codeAccepted && !passkeyOffered && !passkeysUnconfigured && (
              <Alert variant="warning">
                <AlertCircle className="h-4 w-4" />
                <AlertDescription>
                  This account verifies with a passkey, and this browser cannot
                  use one on this page. Open the console at its configured
                  address in a browser that supports passkeys.
                </AlertDescription>
              </Alert>
            )}
            {error && (
              <Alert variant="destructive">
                <AlertCircle className="h-4 w-4" />
                <AlertDescription>{error}</AlertDescription>
              </Alert>
            )}
            <DialogFooter>
              <Button
                type="button"
                variant="outline"
                onClick={() => handleOpenChange(false)}
                disabled={isVerifying}
              >
                Cancel
              </Button>
              {codeAccepted && (
                <Button
                  type="submit"
                  variant={passkeyOffered ? 'outline' : 'default'}
                  disabled={isVerifying}
                >
                  {isVerifying && !passkeyOffered && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Verify and continue
                </Button>
              )}
            </DialogFooter>
          </form>
        )}
      </DialogContent>
    </Dialog>
  )
}
