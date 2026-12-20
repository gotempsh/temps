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

import type { UserAccessActionTarget } from './user-access-action'
import {
  userAccessActionCopy,
  userAccessActionDone,
} from './user-access-action'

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
