// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  registerPasskey,
  startPasskeyRegistration,
  type MfaSetupResponse,
  type PasskeyResponse,
  type ProblemDetails,
} from '@/api/client'
import {
  disableMfaMutation,
  getMfaStatusOptions,
  getMfaStatusQueryKey,
  listPasskeysOptions,
  listPasskeysQueryKey,
  removeAuthenticatorAppMutation,
  removePasskeyMutation,
  renamePasskeyMutation,
  setupMfaMutation,
  verifyAndEnableMfaMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { ConfirmDialog } from '@/components/ui/confirm-dialog'
import { CopyButton } from '@/components/ui/copy-button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  Form,
  FormControl,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { announceMutationFailure } from '@/lib/mutation-error-toast'
import { refreshOwnSessions } from '@/components/account/own-sessions'
import {
  PasskeyError,
  createPasskey,
  hostMatchesRelyingParty,
  isPasskeySupported,
  suggestPasskeyName,
} from '@/lib/webauthn'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  AlertCircle,
  Fingerprint,
  Loader2,
  Pencil,
  Smartphone,
  Trash2,
} from 'lucide-react'
import { useRef, useState } from 'react'
import { useForm } from 'react-hook-form'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { z } from 'zod'

const PASSKEY_NAME_MAX = 64

const passkeyNameSchema = z
  .string()
  .trim()
  .min(1, 'Give this passkey a name')
  .max(PASSKEY_NAME_MAX, `Use at most ${PASSKEY_NAME_MAX} characters`)

const addPasskeySchema = z.object({
  name: passkeyNameSchema,
  current_password: z.string().optional(),
})
type AddPasskeyValues = z.infer<typeof addPasskeySchema>

const renamePasskeySchema = z.object({ name: passkeyNameSchema })
type RenamePasskeyValues = z.infer<typeof renamePasskeySchema>

const passwordSchema = z.object({
  current_password: z.string().min(1, 'Enter your current password'),
})
type PasswordValues = z.infer<typeof passwordSchema>

const totpCodeSchema = z.object({
  code: z
    .string()
    .trim()
    .regex(/^\d{6}$/, 'Enter the 6-digit code from your authenticator app'),
})
type TotpCodeValues = z.infer<typeof totpCodeSchema>

interface SecondFactorsCardProps {
  /** Called after two-factor authentication was turned on or off. */
  onEnabledChange: () => void
}

/**
 * The signed-in user's second factors: an authenticator app, passkeys, or
 * both, plus the recovery codes that cover them.
 */
export function SecondFactorsCard({ onEnabledChange }: SecondFactorsCardProps) {
  const queryClient = useQueryClient()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()

  const status = useQuery(getMfaStatusOptions())
  const passkeys = useQuery(listPasskeysOptions())

  const [addOpen, setAddOpen] = useState(false)
  const [renameTarget, setRenameTarget] = useState<PasskeyResponse | null>(null)
  const [removeTarget, setRemoveTarget] = useState<PasskeyResponse | null>(null)
  const [newRecoveryCodes, setNewRecoveryCodes] = useState<string[] | null>(
    null
  )
  const [totpPasswordOpen, setTotpPasswordOpen] = useState(false)
  const [totpSetup, setTotpSetup] = useState<MfaSetupResponse | null>(null)
  const [confirmRemoveApp, setConfirmRemoveApp] = useState(false)
  const [confirmTurnOff, setConfirmTurnOff] = useState(false)
  const savedCodesButton = useRef<HTMLButtonElement>(null)

  const addForm = useForm<AddPasskeyValues>({
    resolver: zodResolver(addPasskeySchema),
    defaultValues: { name: '', current_password: '' },
  })
  const renameForm = useForm<RenamePasskeyValues>({
    resolver: zodResolver(renamePasskeySchema),
    defaultValues: { name: '' },
  })
  const totpPasswordForm = useForm<PasswordValues>({
    resolver: zodResolver(passwordSchema),
    defaultValues: { current_password: '' },
  })
  const totpCodeForm = useForm<TotpCodeValues>({
    resolver: zodResolver(totpCodeSchema),
    defaultValues: { code: '' },
  })

  const refreshFactors = (enabledChanged: boolean) => {
    queryClient.invalidateQueries({ queryKey: getMfaStatusQueryKey() })
    queryClient.invalidateQueries({ queryKey: listPasskeysQueryKey() })
    if (enabledChanged) {
      // A first second factor signs the account's other sessions out, so the
      // list of them on this page is out of date too.
      void refreshOwnSessions(queryClient)
      onEnabledChange()
    }
  }

  const factors = status.data
  const capability = factors?.passkeys
  const mfaEnabled = factors?.mfa_enabled ?? false
  // A first second factor is confirmed with the account password; later
  // changes are confirmed with a factor the account already has.
  const needsPassword = !mfaEnabled && (factors?.has_password ?? false)
  const passkeyList = passkeys.data?.passkeys ?? []
  const atPasskeyLimit =
    factors !== undefined && factors.passkey_count >= factors.max_passkeys
  const browserSupportsPasskeys = isPasskeySupported()
  const onConfiguredHost =
    capability?.rp_id != null &&
    hostMatchesRelyingParty(window.location.hostname, capability.rp_id)
  const canAddPasskey =
    capability?.configured === true &&
    browserSupportsPasskeys &&
    onConfiguredHost &&
    !atPasskeyLimit

  const addPasskey = useMutation({
    mutationFn: async (values: AddPasskeyValues) => {
      const { data: started } = await startPasskeyRegistration({
        body: { current_password: values.current_password || null },
        throwOnError: true,
      })
      const credential = await createPasskey(started.options)
      const { data } = await registerPasskey({
        body: { name: values.name, credential },
        throwOnError: true,
      })
      return data
    },
    meta: { errorTitle: 'Failed to add passkey' },
    onSuccess: (registered) => {
      setAddOpen(false)
      addForm.reset()
      const firstFactor = (registered.recovery_codes?.length ?? 0) > 0
      if (firstFactor) {
        setNewRecoveryCodes(registered.recovery_codes ?? null)
      } else {
        toast.success(`Passkey "${registered.passkey.name}" added`)
      }
      refreshFactors(firstFactor)
    },
    onError: (error, variables, _onMutateResult, context) => {
      if (
        handleSensitiveActionError(error, () => addPasskey.mutate(variables))
      ) {
        return
      }
      if (error instanceof PasskeyError) {
        toast.error('Passkey not added', { description: error.message })
        return
      }
      announceMutationFailure(error as unknown as ProblemDetails, context)
    },
  })

  const renamePasskey = useMutation({
    ...renamePasskeyMutation(),
    meta: { errorTitle: 'Failed to rename passkey' },
    onSuccess: () => {
      toast.success('Passkey renamed')
      setRenameTarget(null)
      refreshFactors(false)
    },
  })

  const removePasskey = useMutation({
    ...removePasskeyMutation(),
    meta: { errorTitle: 'Failed to remove passkey' },
    onSuccess: () => {
      toast.success('Passkey removed')
      refreshFactors(false)
    },
    onError: (error, variables, _onMutateResult, context) => {
      if (
        handleSensitiveActionError(error, () => removePasskey.mutate(variables))
      ) {
        return
      }
      announceMutationFailure(error as unknown as ProblemDetails, context)
    },
  })

  const setupTotp = useMutation({
    ...setupMfaMutation(),
    meta: { errorTitle: 'Failed to start authenticator app setup' },
    onSuccess: (data) => {
      setTotpPasswordOpen(false)
      totpPasswordForm.reset()
      totpCodeForm.reset()
      setTotpSetup(data)
    },
    onError: (error, variables, _onMutateResult, context) => {
      if (
        handleSensitiveActionError(error, () => setupTotp.mutate(variables))
      ) {
        return
      }
      announceMutationFailure(error as unknown as ProblemDetails, context)
    },
  })

  const confirmTotp = useMutation({
    ...verifyAndEnableMfaMutation(),
    meta: { errorTitle: 'Failed to confirm the authenticator app' },
    onSuccess: () => {
      toast.success('Authenticator app added')
      setTotpSetup(null)
      totpCodeForm.reset()
      refreshFactors(!mfaEnabled)
    },
    // On an account that already has a factor the verification that allowed
    // the setup may have run out while the code was being scanned.
    onError: (error, variables, _onMutateResult, context) => {
      if (
        handleSensitiveActionError(error, () => confirmTotp.mutate(variables))
      ) {
        return
      }
      announceMutationFailure(error as unknown as ProblemDetails, context)
    },
  })

  const removeApp = useMutation({
    ...removeAuthenticatorAppMutation(),
    meta: { errorTitle: 'Failed to remove the authenticator app' },
    onSuccess: () => {
      toast.success('Authenticator app removed')
      refreshFactors(false)
    },
    onError: (error, variables, _onMutateResult, context) => {
      if (
        handleSensitiveActionError(error, () => removeApp.mutate(variables))
      ) {
        return
      }
      announceMutationFailure(error as unknown as ProblemDetails, context)
    },
  })

  const turnOff = useMutation({
    ...disableMfaMutation(),
    meta: { errorTitle: 'Failed to turn off two-factor authentication' },
    onSuccess: () => {
      toast.success('Two-factor authentication turned off')
      refreshFactors(true)
    },
    onError: (error, variables, _onMutateResult, context) => {
      if (handleSensitiveActionError(error, () => turnOff.mutate(variables))) {
        return
      }
      announceMutationFailure(error as unknown as ProblemDetails, context)
    },
  })

  const openAddDialog = () => {
    addForm.reset({
      name: suggestPasskeyName(navigator.userAgent),
      current_password: '',
    })
    setAddOpen(true)
  }

  const onAddPasskey = (values: AddPasskeyValues) => {
    if (needsPassword && !values.current_password) {
      addForm.setError('current_password', {
        message: 'Enter your current password',
      })
      return
    }
    addPasskey.mutate(values)
  }

  const startTotpSetup = () => {
    if (needsPassword) {
      totpPasswordForm.reset()
      setTotpPasswordOpen(true)
      return
    }
    setupTotp.mutate({ body: { current_password: null } })
  }

  if (status.isPending) {
    return <SecondFactorsSkeleton />
  }

  // Rendered in the same place whatever the card shows, so the codes, which
  // cannot be read again, stay on screen when the read after a change fails.
  // The verification prompt is kept there for the same reason: rebuilt, it
  // would forget a verification that is under way.
  const recoveryCodesDialog = (
    <Dialog
      open={newRecoveryCodes !== null}
      onOpenChange={(open) => {
        if (!open) setNewRecoveryCodes(null)
      }}
    >
      <DialogContent
        // Focus would otherwise land on the copy button, whose tooltip
        // opens on focus and covers one of the codes.
        onOpenAutoFocus={(event) => {
          event.preventDefault()
          savedCodesButton.current?.focus()
        }}
      >
        <DialogHeader>
          <DialogTitle>Save your recovery codes</DialogTitle>
          <DialogDescription>
            Two-factor authentication is on. Each code signs you in once if you
            lose your passkey. They are shown only now.
          </DialogDescription>
        </DialogHeader>
        <RecoveryCodeList codes={newRecoveryCodes ?? []} />
        <DialogFooter>
          <Button
            ref={savedCodesButton}
            onClick={() => setNewRecoveryCodes(null)}
          >
            I saved them
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )

  // A read that failed leaves what was loaded before, and the change that
  // came before it may have made that wrong (two-factor authentication just
  // turned off, a code just spent). Nothing is shown as current until a read
  // succeeds.
  if (status.isError || !factors) {
    return (
      <Card>
        {recoveryCodesDialog}
        {verificationDialog}
        <CardHeader>
          <CardTitle>Two-factor authentication</CardTitle>
        </CardHeader>
        <CardContent className="space-y-4">
          <Alert variant="destructive">
            <AlertCircle className="h-4 w-4" />
            <AlertDescription>
              Your second factors could not be loaded.
            </AlertDescription>
          </Alert>
          <Button
            variant="outline"
            disabled={status.isFetching}
            onClick={() => status.refetch()}
          >
            Try again
          </Button>
        </CardContent>
      </Card>
    )
  }

  return (
    <Card>
      {recoveryCodesDialog}
      {verificationDialog}
      <CardHeader>
        <div className="flex flex-wrap items-center gap-2">
          <CardTitle>Two-factor authentication</CardTitle>
          <Badge variant={mfaEnabled ? 'success' : 'secondary'}>
            {mfaEnabled ? 'On' : 'Off'}
          </Badge>
        </div>
      </CardHeader>
      <CardContent className="space-y-6">
        <section className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
          <div className="flex items-start gap-3">
            <Smartphone className="mt-0.5 h-5 w-5 shrink-0 text-muted-foreground" />
            <div className="flex flex-wrap items-center gap-2 text-sm font-medium">
              Authenticator app
              {factors.totp_enabled && <Badge variant="success">Set up</Badge>}
            </div>
          </div>
          {factors.totp_enabled ? (
            <Button
              variant="outline"
              onClick={() => setConfirmRemoveApp(true)}
              disabled={removeApp.isPending}
            >
              {removeApp.isPending && (
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              )}
              Remove
            </Button>
          ) : (
            <Button
              variant="outline"
              onClick={startTotpSetup}
              disabled={setupTotp.isPending}
            >
              {setupTotp.isPending && (
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              )}
              Set up
            </Button>
          )}
        </section>

        <section className="space-y-3 border-t pt-6">
          <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
            <div className="flex items-start gap-3">
              <Fingerprint className="mt-0.5 h-5 w-5 shrink-0 text-muted-foreground" />
              <div className="flex flex-wrap items-center gap-2 text-sm font-medium">
                Passkeys
                {factors.passkey_count > 0 && (
                  <Badge variant="success">
                    {factors.passkey_count} of {factors.max_passkeys}
                  </Badge>
                )}
              </div>
            </div>
            <Button
              variant="outline"
              onClick={openAddDialog}
              disabled={!canAddPasskey || addPasskey.isPending}
            >
              {addPasskey.isPending && (
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              )}
              Add passkey
            </Button>
          </div>

          <PasskeyAvailabilityNote
            configured={capability?.configured ?? false}
            reason={capability?.reason ?? null}
            setupPath={capability?.setup_path ?? null}
            origin={capability?.origin ?? null}
            rpId={capability?.rp_id ?? null}
            onConfiguredHost={onConfiguredHost}
            browserSupported={browserSupportsPasskeys}
            atLimit={atPasskeyLimit}
            maxPasskeys={factors.max_passkeys}
          />

          <PasskeyTable
            loading={passkeys.isPending}
            failed={passkeys.isError}
            passkeys={passkeyList}
            busy={removePasskey.isPending || renamePasskey.isPending}
            onRename={(passkey) => {
              renameForm.reset({ name: passkey.name })
              setRenameTarget(passkey)
            }}
            onRemove={setRemoveTarget}
          />
        </section>

        {mfaEnabled && (
          <section className="flex flex-col gap-3 border-t pt-6 sm:flex-row sm:items-center sm:justify-between">
            <div className="space-y-1">
              <div className="text-sm font-medium">Recovery codes</div>
              <p className="text-sm text-muted-foreground">
                {recoveryCodeSummary(factors.recovery_codes_remaining)}
              </p>
            </div>
            <Button
              variant="destructive"
              aria-label="Turn off two-factor authentication"
              title="Turn off two-factor authentication"
              onClick={() => setConfirmTurnOff(true)}
              disabled={turnOff.isPending}
            >
              {turnOff.isPending && (
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              )}
              Turn off
            </Button>
          </section>
        )}
      </CardContent>

      <Dialog
        open={addOpen}
        onOpenChange={(open) => {
          if (!open && addPasskey.isPending) return
          setAddOpen(open)
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Add a passkey</DialogTitle>
            <DialogDescription>
              Your browser will ask you to confirm with your fingerprint, face,
              device PIN or security key.
              {mfaEnabled
                ? ''
                : ' This turns two-factor authentication on and signs out your other sessions.'}
            </DialogDescription>
          </DialogHeader>
          <Form {...addForm}>
            <form
              onSubmit={addForm.handleSubmit(onAddPasskey)}
              className="space-y-4"
            >
              <FormField
                control={addForm.control}
                name="name"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Name</FormLabel>
                    <FormControl>
                      <Input
                        {...field}
                        maxLength={PASSKEY_NAME_MAX}
                        placeholder="MacBook Touch ID"
                        autoComplete="off"
                        disabled={addPasskey.isPending}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              {needsPassword && (
                <FormField
                  control={addForm.control}
                  name="current_password"
                  render={({ field }) => (
                    <FormItem>
                      <FormLabel>Current password</FormLabel>
                      <FormControl>
                        <Input
                          {...field}
                          type="password"
                          autoComplete="current-password"
                          disabled={addPasskey.isPending}
                        />
                      </FormControl>
                      <FormMessage />
                    </FormItem>
                  )}
                />
              )}
              <DialogFooter>
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => setAddOpen(false)}
                  disabled={addPasskey.isPending}
                >
                  Cancel
                </Button>
                <Button type="submit" disabled={addPasskey.isPending}>
                  {addPasskey.isPending && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Continue
                </Button>
              </DialogFooter>
            </form>
          </Form>
        </DialogContent>
      </Dialog>

      <Dialog
        open={renameTarget !== null}
        onOpenChange={(open) => {
          if (!open) setRenameTarget(null)
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Rename passkey</DialogTitle>
            <DialogDescription>
              The name only helps you tell your passkeys apart.
            </DialogDescription>
          </DialogHeader>
          <Form {...renameForm}>
            <form
              onSubmit={renameForm.handleSubmit((values) => {
                if (!renameTarget) return
                renamePasskey.mutate({
                  path: { passkey_id: renameTarget.id },
                  body: { name: values.name },
                })
              })}
              className="space-y-4"
            >
              <FormField
                control={renameForm.control}
                name="name"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Name</FormLabel>
                    <FormControl>
                      <Input
                        {...field}
                        maxLength={PASSKEY_NAME_MAX}
                        autoComplete="off"
                        disabled={renamePasskey.isPending}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <DialogFooter>
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => setRenameTarget(null)}
                  disabled={renamePasskey.isPending}
                >
                  Cancel
                </Button>
                <Button type="submit" disabled={renamePasskey.isPending}>
                  {renamePasskey.isPending && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Save
                </Button>
              </DialogFooter>
            </form>
          </Form>
        </DialogContent>
      </Dialog>

      <ConfirmDeleteDialog
        open={removeTarget !== null}
        onOpenChange={(open) => {
          if (!open) setRemoveTarget(null)
        }}
        resourceType="passkey"
        resourceName={removeTarget?.name ?? ''}
        verb="Remove"
        consequences={
          <p>
            It will stop working for sign-in and verification. The passkey also
            stays on your device until you delete it there.
          </p>
        }
        onConfirm={() => {
          if (!removeTarget) return
          removePasskey.mutate({ path: { passkey_id: removeTarget.id } })
          setRemoveTarget(null)
        }}
      />

      <ConfirmDeleteDialog
        open={confirmRemoveApp}
        onOpenChange={setConfirmRemoveApp}
        resourceType="second factor"
        resourceName="Authenticator app"
        verb="Remove"
        consequences={
          <p>
            Codes from the app will stop working. Your passkeys and recovery
            codes are kept.
          </p>
        }
        onConfirm={() => {
          setConfirmRemoveApp(false)
          removeApp.mutate({})
        }}
      />

      <ConfirmDialog
        open={confirmTurnOff}
        onOpenChange={setConfirmTurnOff}
        title="Turn off two-factor authentication?"
        description="This removes your authenticator app, every passkey and your recovery codes. Your account will be protected by your password only."
        confirmLabel="Turn off"
        onConfirm={() => {
          setConfirmTurnOff(false)
          turnOff.mutate({ body: {} })
        }}
      />

      {/* Current password before a first authenticator app is enrolled. */}
      <Dialog
        open={totpPasswordOpen}
        onOpenChange={(open) => {
          setTotpPasswordOpen(open)
          if (!open) totpPasswordForm.reset()
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Confirm your password</DialogTitle>
            <DialogDescription>
              Enter your current password to set up an authenticator app.
            </DialogDescription>
          </DialogHeader>
          <Form {...totpPasswordForm}>
            <form
              onSubmit={totpPasswordForm.handleSubmit((values) =>
                setupTotp.mutate({
                  body: { current_password: values.current_password },
                })
              )}
              className="space-y-4"
            >
              <FormField
                control={totpPasswordForm.control}
                name="current_password"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Current password</FormLabel>
                    <FormControl>
                      <Input
                        {...field}
                        type="password"
                        autoComplete="current-password"
                        disabled={setupTotp.isPending}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <DialogFooter>
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => setTotpPasswordOpen(false)}
                  disabled={setupTotp.isPending}
                >
                  Cancel
                </Button>
                <Button type="submit" disabled={setupTotp.isPending}>
                  {setupTotp.isPending && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Continue
                </Button>
              </DialogFooter>
            </form>
          </Form>
        </DialogContent>
      </Dialog>

      <Dialog
        open={totpSetup !== null}
        onOpenChange={(open) => {
          if (!open && !confirmTotp.isPending) setTotpSetup(null)
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Set up an authenticator app</DialogTitle>
            <DialogDescription>
              Scan the QR code with your authenticator app, then enter the code
              it shows.
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-4">
            {totpSetup?.qr_code && (
              <div className="flex justify-center">
                <img
                  src={totpSetup.qr_code}
                  alt="QR code for your authenticator app"
                  className="h-48 w-48"
                />
              </div>
            )}
            <div className="text-center text-sm text-muted-foreground">
              If you can&apos;t scan the QR code, enter this key manually:
              <br />
              <code className="rounded bg-muted px-2 py-1 font-mono">
                {totpSetup?.secret_key}
              </code>
            </div>
            <TotpRecoveryCodes
              codes={totpSetup?.recovery_codes ?? []}
              alreadyEnabled={mfaEnabled}
            />
            <Form {...totpCodeForm}>
              <form
                onSubmit={totpCodeForm.handleSubmit((values) =>
                  confirmTotp.mutate({ body: { code: values.code } })
                )}
                className="space-y-4"
              >
                <FormField
                  control={totpCodeForm.control}
                  name="code"
                  render={({ field }) => (
                    <FormItem>
                      <FormLabel>Verification code</FormLabel>
                      <FormControl>
                        <Input
                          {...field}
                          inputMode="numeric"
                          autoComplete="one-time-code"
                          placeholder="6-digit code"
                          disabled={confirmTotp.isPending}
                        />
                      </FormControl>
                      <FormMessage />
                    </FormItem>
                  )}
                />
                <DialogFooter>
                  <Button type="submit" disabled={confirmTotp.isPending}>
                    {confirmTotp.isPending && (
                      <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                    )}
                    Verify and add
                  </Button>
                </DialogFooter>
              </form>
            </Form>
          </div>
        </DialogContent>
      </Dialog>
    </Card>
  )
}

function recoveryCodeSummary(remaining: number): string {
  if (remaining === 0) {
    return 'You have no unused recovery codes left. Losing every second factor would lock you out; turn two-factor authentication off and on again to get a new set.'
  }
  const codes = remaining === 1 ? '1 unused code' : `${remaining} unused codes`
  return `${codes} left. A recovery code signs you in once when you cannot use your other factors.`
}

function RecoveryCodeList({ codes }: { codes: string[] }) {
  return (
    <div className="space-y-2">
      <div className="grid grid-cols-2 gap-2 rounded-md bg-muted p-3 font-mono text-sm">
        {codes.map((code) => (
          <code key={code}>{code}</code>
        ))}
      </div>
      <CopyButton
        value={codes.join('\n')}
        variant="outline"
        size="sm"
        label="Copy recovery codes"
      >
        Copy codes
      </CopyButton>
    </div>
  )
}

function TotpRecoveryCodes({
  codes,
  alreadyEnabled,
}: {
  codes: string[]
  alreadyEnabled: boolean
}) {
  if (codes.length > 0) {
    return (
      <div className="space-y-2 text-sm">
        <div className="font-medium">Recovery codes</div>
        <p className="text-muted-foreground">
          Save these somewhere secure before you continue. Each code can be used
          once, and they are shown only now.
        </p>
        <RecoveryCodeList codes={codes} />
      </div>
    )
  }
  if (alreadyEnabled) {
    return (
      <p className="text-sm text-muted-foreground">
        The recovery codes you already have stay valid and cover this app too.
      </p>
    )
  }
  return (
    <Alert variant="destructive">
      <AlertCircle className="h-4 w-4" />
      <AlertDescription>
        Recovery codes could not be prepared. Close this dialog and start the
        setup again.
      </AlertDescription>
    </Alert>
  )
}

function PasskeyAvailabilityNote({
  configured,
  reason,
  setupPath,
  origin,
  rpId,
  onConfiguredHost,
  browserSupported,
  atLimit,
  maxPasskeys,
}: {
  configured: boolean
  reason: string | null
  setupPath: string | null
  origin: string | null
  rpId: string | null
  onConfiguredHost: boolean
  browserSupported: boolean
  atLimit: boolean
  maxPasskeys: number
}) {
  const isAdmin = useIsInstanceAdmin()
  if (!configured) {
    return (
      <Alert variant="warning">
        <AlertCircle className="h-4 w-4" />
        <AlertDescription className="space-y-2">
          <p className="[overflow-wrap:anywhere]">
            Passkeys are not available on this instance yet.{' '}
            {reason ?? 'The instance address is not configured for them.'}
            {!isAdmin && ' Ask an administrator to set the external URL.'}
          </p>
          {/* Only an administrator can open the settings form. */}
          {isAdmin && setupPath && (
            <Button asChild variant="outline" size="sm">
              <Link to={setupPath}>Set external URL</Link>
            </Button>
          )}
        </AlertDescription>
      </Alert>
    )
  }
  if (!onConfiguredHost) {
    return (
      <Alert variant="warning">
        <AlertCircle className="h-4 w-4" />
        <AlertDescription className="space-y-2">
          <p className="[overflow-wrap:anywhere]">
            Passkeys on this instance are tied to <strong>{rpId}</strong>, but
            this page is open on <strong>{window.location.hostname}</strong>.
            Open the console on its configured address to add or use one.
          </p>
          {origin && (
            <Button asChild variant="outline" size="sm">
              <a href={`${origin}/account`} title={origin}>
                Open configured address
              </a>
            </Button>
          )}
        </AlertDescription>
      </Alert>
    )
  }
  if (!browserSupported) {
    return (
      <Alert variant="warning">
        <AlertCircle className="h-4 w-4" />
        <AlertDescription>
          This browser cannot use passkeys on this page. They need a current
          browser and a secure (HTTPS) connection.
        </AlertDescription>
      </Alert>
    )
  }
  if (atLimit) {
    return (
      <Alert>
        <AlertCircle className="h-4 w-4" />
        <AlertDescription>
          An account can hold up to {maxPasskeys} passkeys. Remove one to add
          another.
        </AlertDescription>
      </Alert>
    )
  }
  return null
}

function PasskeyTable({
  loading,
  failed,
  passkeys,
  busy,
  onRename,
  onRemove,
}: {
  loading: boolean
  failed: boolean
  passkeys: PasskeyResponse[]
  busy: boolean
  onRename: (passkey: PasskeyResponse) => void
  onRemove: (passkey: PasskeyResponse) => void
}) {
  if (loading) {
    return (
      <div className="space-y-2">
        <Skeleton className="h-10 w-full" />
        <Skeleton className="h-10 w-full" />
      </div>
    )
  }
  if (failed) {
    return (
      <Alert variant="destructive">
        <AlertCircle className="h-4 w-4" />
        <AlertDescription>Your passkeys could not be loaded.</AlertDescription>
      </Alert>
    )
  }
  if (passkeys.length === 0) {
    return null
  }
  // The dates have columns of their own only where the card is wide enough;
  // below that they sit under the name, which wraps, so the actions stay in
  // view without scrolling sideways.
  return (
    <div className="@container">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Name</TableHead>
            <TableHead className="hidden @xl:table-cell">Added</TableHead>
            <TableHead className="hidden @xl:table-cell">Last used</TableHead>
            <TableHead className="w-[96px] text-right">Actions</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {passkeys.map((passkey) => (
            <TableRow key={passkey.id}>
              <TableCell className="font-medium [overflow-wrap:anywhere]">
                {passkey.name}
                <div className="text-xs font-normal text-muted-foreground @xl:hidden">
                  Added <TimeAgo date={passkey.created_at} />
                  {' · '}
                  {passkey.last_used_at ? (
                    <>
                      Last used <TimeAgo date={passkey.last_used_at} />
                    </>
                  ) : (
                    'Never used'
                  )}
                </div>
              </TableCell>
              <TableCell className="hidden text-muted-foreground @xl:table-cell">
                <TimeAgo date={passkey.created_at} />
              </TableCell>
              <TableCell className="hidden text-muted-foreground @xl:table-cell">
                {passkey.last_used_at ? (
                  <TimeAgo date={passkey.last_used_at} />
                ) : (
                  'Never'
                )}
              </TableCell>
              <TableCell>
                <div className="flex justify-end gap-1">
                  <Button
                    variant="ghost"
                    size="icon"
                    aria-label={`Rename passkey ${passkey.name}`}
                    onClick={() => onRename(passkey)}
                    disabled={busy}
                  >
                    <Pencil className="h-4 w-4" />
                  </Button>
                  <Button
                    variant="ghost"
                    size="icon"
                    aria-label={`Remove passkey ${passkey.name}`}
                    onClick={() => onRemove(passkey)}
                    disabled={busy}
                  >
                    <Trash2 className="h-4 w-4" />
                  </Button>
                </div>
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </div>
  )
}

function SecondFactorsSkeleton() {
  return (
    <Card>
      <CardHeader>
        <Skeleton className="h-6 w-[240px]" />
        <Skeleton className="h-4 w-[360px] max-w-full" />
      </CardHeader>
      <CardContent className="space-y-6">
        <div className="flex items-center justify-between gap-3">
          <div className="space-y-2">
            <Skeleton className="h-4 w-[160px]" />
            <Skeleton className="h-4 w-[280px] max-w-full" />
          </div>
          <Skeleton className="h-10 w-[88px]" />
        </div>
        <div className="flex items-center justify-between gap-3 border-t pt-6">
          <div className="space-y-2">
            <Skeleton className="h-4 w-[120px]" />
            <Skeleton className="h-4 w-[320px] max-w-full" />
          </div>
          <Skeleton className="h-10 w-[120px]" />
        </div>
      </CardContent>
    </Card>
  )
}
