// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  resetUserSsoLinkMutation,
  revokeUserSessionsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { problemDetail } from '@/lib/api-problem'
import { useMutation } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { toast } from 'sonner'

/** An administrative action on another user's sign-in. */
export type UserAccessAction = 'reset_sso_link' | 'revoke_sessions'

export type UserAccessActionTarget = {
  id: number
  name: string
  email: string
  action: UserAccessAction
}

/** What each action says before and after it runs. */
export function userAccessActionCopy(
  action: UserAccessAction,
  name: string
): { title: string; description: string; confirm: string } {
  switch (action) {
    case 'reset_sso_link':
      return {
        title: `Reset single sign-on for ${name}?`,
        description:
          'Unlinks the identity providers they sign in with and signs out all of their sessions. Their next single sign-on links an identity again. Use this when their account at the provider was replaced.',
        confirm: 'Reset link',
      }
    case 'revoke_sessions':
      return {
        title: `Sign out ${name} everywhere?`,
        description:
          'Ends every console session they have and their sign-ins to apps. Their password, second factor, roles and API keys are kept.',
        confirm: 'Sign out',
      }
  }
}

/** The toast after an action, from how many sessions it ended. */
export function userAccessActionDone(
  action: UserAccessAction,
  name: string,
  sessionsRevoked: number
): string {
  const sessions =
    sessionsRevoked === 1 ? '1 session' : `${sessionsRevoked} sessions`
  return action === 'reset_sso_link'
    ? `Single sign-on reset for ${name}; ${sessions} signed out`
    : `${name} signed out of ${sessions}`
}

type Props = {
  target: UserAccessActionTarget | null
  onClose: () => void
}

/** Confirms and runs an administrative action on another user's sign-in. */
export function UserAccessActionDialog({ target, onClose }: Props) {
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const name = target ? target.name || target.email : ''

  const onError = (error: unknown, retry: () => void) => {
    if (handleSensitiveActionError(error, retry)) return
    toast.error('The action failed', {
      description: problemDetail(error, 'Try again in a moment.'),
    })
  }
  const resetLink = useMutation({
    ...resetUserSsoLinkMutation(),
    onSuccess: (data) => {
      toast.success(
        userAccessActionDone('reset_sso_link', name, data.sessions_revoked)
      )
      onClose()
    },
    onError: (error, variables) =>
      onError(error, () => resetLink.mutate(variables)),
  })
  const revokeSessions = useMutation({
    ...revokeUserSessionsMutation(),
    onSuccess: (data) => {
      toast.success(
        userAccessActionDone('revoke_sessions', name, data.sessions_revoked)
      )
      onClose()
    },
    onError: (error, variables) =>
      onError(error, () => revokeSessions.mutate(variables)),
  })

  const pending = resetLink.isPending || revokeSessions.isPending
  const copy = target ? userAccessActionCopy(target.action, name) : null
  const run = () => {
    if (!target) return
    const options = { path: { user_id: target.id } }
    if (target.action === 'reset_sso_link') resetLink.mutate(options)
    else revokeSessions.mutate(options)
  }

  return (
    <>
      {verificationDialog}
      <Dialog
        open={target !== null}
        onOpenChange={(open) => !open && !pending && onClose()}
      >
        <DialogContent className="sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>{copy?.title}</DialogTitle>
            <DialogDescription>{copy?.description}</DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={onClose} disabled={pending}>
              Cancel
            </Button>
            <Button variant="destructive" onClick={run} disabled={pending}>
              {pending && <Loader2 className="mr-2 h-4 w-4 animate-spin" />}
              {copy?.confirm}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  )
}
