// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  listOidcProvidersOptions,
  resetUserSsoLinkMutation,
  revokeUserSessionsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { problemDetail } from '@/lib/api-problem'
import { isApprovalRequired } from '@/lib/approvals'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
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
  const queryClient = useQueryClient()
  const name = target ? target.name || target.email : ''
  const resetting = target?.action === 'reset_sso_link'

  // A reset is about one provider: it lets that provider link again, and
  // must not open the account to any other.
  const [chosen, setChosen] = useState<{ user: number; provider: number }>()
  const providers = useQuery({
    ...listOidcProvidersOptions(),
    enabled: resetting,
  })
  // A choice made for one person does not carry over to the next; a single
  // provider needs no choice.
  const providerId =
    chosen && chosen.user === target?.id
      ? chosen.provider
      : providers.data?.length === 1
        ? providers.data[0].id
        : undefined
  const provider = providers.data?.find((p) => p.id === providerId)

  // Both actions withdraw a role request waiting for a decision.
  const refreshRoleRequests = () => {
    void queryClient.invalidateQueries({
      predicate: (query) => {
        const key = query.queryKey[0] as { _id?: string } | undefined
        return key?._id === 'listSsoRoleElevations'
      },
    })
  }

  const onError = (error: unknown, retry: () => void) => {
    // Held for a second person, as the app-wide notice says: nothing is left
    // to do here.
    if (isApprovalRequired(error)) {
      onClose()
      return
    }
    if (handleSensitiveActionError(error, retry)) return
    toast.error('The action failed', {
      description: problemDetail(error, 'Try again in a moment.'),
    })
  }
  const resetLink = useMutation({
    ...resetUserSsoLinkMutation(),
    onSuccess: (data) => {
      toast.success(
        userAccessActionDone(
          'reset_sso_link',
          name,
          data.sessions_revoked,
          provider?.name
        )
      )
      refreshRoleRequests()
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
      refreshRoleRequests()
      onClose()
    },
    onError: (error, variables) =>
      onError(error, () => revokeSessions.mutate(variables)),
  })

  const pending = resetLink.isPending || revokeSessions.isPending
  const copy = target ? userAccessActionCopy(target.action) : null
  const run = () => {
    if (!target) return
    if (target.action === 'revoke_sessions') {
      revokeSessions.mutate({ path: { user_id: target.id } })
    } else if (provider) {
      resetLink.mutate({
        path: { user_id: target.id, provider_id: provider.id },
      })
    }
  }

  return (
    <>
      {verificationDialog}
      <ConfirmDeleteDialog
        open={target !== null}
        onOpenChange={(open) => !open && onClose()}
        verb={copy?.verb ?? 'Confirm'}
        resourceType={copy?.resourceType ?? 'access for'}
        resourceName={name}
        consequences={
          resetting ? (
            <div className="space-y-3">
              <p>{copy?.consequences}</p>
              <ProviderChoice
                providers={providers.data}
                error={
                  providers.isError
                    ? problemDetail(
                        providers.error,
                        'Could not load the SSO providers.'
                      )
                    : undefined
                }
                value={provider?.id}
                onChange={(id) =>
                  target && setChosen({ user: target.id, provider: id })
                }
              />
            </div>
          ) : (
            copy?.consequences
          )
        }
        confirmDisabled={resetting && !provider}
        irreversible={false}
        isPending={pending}
        onConfirm={run}
      />
    </>
  )
}

/** Which provider's link is reset. */
function ProviderChoice({
  providers,
  error,
  value,
  onChange,
}: {
  providers: { id: number; name: string }[] | undefined
  error: string | undefined
  value: number | undefined
  onChange: (id: number) => void
}) {
  if (!providers) {
    return error ? (
      <p className="text-destructive">{error}</p>
    ) : (
      <Skeleton className="h-9 w-full" />
    )
  }
  if (providers.length === 0) {
    return <p>No SSO provider is configured.</p>
  }
  return (
    <div className="space-y-2">
      <Label htmlFor="reset-sso-provider">Provider</Label>
      <Select
        value={value === undefined ? '' : String(value)}
        onValueChange={(id) => onChange(Number(id))}
      >
        <SelectTrigger id="reset-sso-provider">
          <SelectValue placeholder="Choose a provider" />
        </SelectTrigger>
        <SelectContent>
          {providers.map((provider) => (
            <SelectItem key={provider.id} value={String(provider.id)}>
              {provider.name}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
    </div>
  )
}
