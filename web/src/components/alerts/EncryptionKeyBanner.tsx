// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { KeyRound } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import type { EncryptionKeyResponse } from '@/api/client'
import {
  getEncryptionKeyOptions,
  getEncryptionKeyQueryKey,
  keepEncryptionKeyMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { ConfirmDialog } from '@/components/ui/confirm-dialog'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import {
  isStepUpRequired,
  requiresMfaSetup,
  sensitiveActionErrorMessage,
} from '@/lib/sensitiveActionProblem'

const HOST_COMMAND = 'temps encryption-key keep'

/**
 * App-wide notice while it is not clear that the server runs with the right
 * encryption key. It cannot be dismissed: Temps records no key and encrypts
 * nothing stored until the original is back, or an administrator keeps this one.
 *
 * The key is judged when the server starts, so the answer changes only with a
 * restart or with that decision.
 */
export function EncryptionKeyBanner() {
  const isAdmin = useIsInstanceAdmin()
  const { data } = useQuery({
    ...getEncryptionKeyOptions(),
    staleTime: 5 * 60 * 1000,
    enabled: isAdmin,
  })
  // The key the person looks at while they decide, whatever is read meanwhile.
  const [seen, setSeen] = useState<EncryptionKeyResponse | null>(null)
  const [asking, setAsking] = useState(false)
  const { keep, isKeeping, verificationDialog } = useKeepEncryptionKey()
  if (!isAdmin || data?.state !== 'does_not_fit') return null

  return (
    <div
      role="alert"
      className="flex flex-col gap-2 border-b border-destructive/30 bg-destructive/10 px-4 py-2 text-sm sm:flex-row sm:items-start"
    >
      <div className="flex min-w-0 flex-1 items-start gap-2">
        <KeyRound className="mt-0.5 size-4 shrink-0 text-destructive" />
        <p className="min-w-0 flex-1 [overflow-wrap:anywhere]">
          {data.started_in_spite_of_the_record ? (
            <StartedInSpite of={data} />
          ) : (
            <DoesNotFit of={data} />
          )}
        </p>
      </div>
      {data.can_be_kept && (
        <Button
          variant="outline"
          size="sm"
          className="self-start max-sm:ml-6"
          title="This is the right key, or the original is lost"
          disabled={isKeeping}
          onClick={() => {
            setSeen(data)
            setAsking(true)
          }}
        >
          Keep this key
        </Button>
      )}
      <ConfirmDialog
        open={asking}
        onOpenChange={setAsking}
        title="Keep this encryption key?"
        description={seen && <WhatKeepingMeans of={seen} />}
        confirmLabel="Keep this key"
        onConfirm={() => {
          if (seen) keep(seen)
        }}
      />
      {verificationDialog}
    </div>
  )
}

function useKeepEncryptionKey() {
  const queryClient = useQueryClient()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const { mutate, isPending } = useMutation(keepEncryptionKeyMutation())

  const keep = (key: EncryptionKeyResponse) =>
    mutate(
      { body: { key: key.key } },
      {
        onSuccess: (answer) => {
          queryClient.setQueryData(getEncryptionKeyQueryKey(), answer)
          toast.success('This key is kept', {
            description:
              key.secrets_tried > key.secrets_opened
                ? 'Enter the secrets that do not open again.'
                : undefined,
          })
        },
        onError: (error) => {
          // Its secret would be refused as well.
          if (
            key.refuses_secrets &&
            isStepUpRequired(error) &&
            requiresMfaSetup(error)
          ) {
            toast.error('You have no second factor', {
              description: `None can be set up while new secrets are refused. Run ${HOST_COMMAND} on the server.`,
            })
            return
          }
          if (handleSensitiveActionError(error, () => keep(key))) return
          toast.error('The key was not kept', {
            description: sensitiveActionErrorMessage(error, 'Try again.'),
          })
          // Another key, or somebody decided already.
          void queryClient.invalidateQueries({
            queryKey: getEncryptionKeyQueryKey(),
          })
        },
      }
    )
  return { keep, isKeeping: isPending, verificationDialog }
}

function KeyFile({ of }: { of: EncryptionKeyResponse }) {
  return of.source ? <code>{of.source}</code> : <>the encryption_key file</>
}

function DoesNotFit({ of }: { of: EncryptionKeyResponse }) {
  // It can be the right one, with a few secrets of a key lost long ago.
  const isUnclear = of.can_be_kept && !of.refuses_secrets
  return (
    <>
      <span className="font-medium">
        {isUnclear
          ? 'This may not be the right encryption key'
          : 'The encryption key does not fit the stored secrets'}
      </span>
      {of.secrets_tried > 0 &&
        ` (it opened ${of.secrets_opened} of ${of.secrets_tried} secrets)`}
      .{' '}
      {of.refuses_secrets
        ? 'Nothing stored was changed, and new secrets are not saved.'
        : 'Nothing stored was changed.'}{' '}
      {isUnclear
        ? 'If another key belongs here, put it back'
        : 'Put the original key back'}
      {of.source && (
        <>
          {' '}
          at <KeyFile of={of} />
        </>
      )}{' '}
      and restart Temps.
      {of.can_be_kept &&
        (isUnclear
          ? ' If not, keep this one.'
          : ' If it is lost, keep this one.')}
    </>
  )
}

function StartedInSpite({ of }: { of: EncryptionKeyResponse }) {
  return (
    <>
      <span className="font-medium">
        Started with --start-with-unopened-data-keys
      </span>
      , although another encryption key is on record. New secrets are encrypted
      with the key in <KeyFile of={of} />, and the key on record does not open
      them. Put the original key back there and restart Temps.
    </>
  )
}

/** Spans: the dialog shows it in one paragraph. */
function WhatKeepingMeans({ of }: { of: EncryptionKeyResponse }) {
  const unopened = of.secrets_tried - of.secrets_opened
  return (
    <span className="block space-y-3 [overflow-wrap:anywhere]">
      <span className="block">
        <code>{of.key}</code>, read from <KeyFile of={of} />
      </span>
      {unopened > 0 && (
        <span className="block">
          {unopened} of the {of.secrets_tried} stored secrets do not open. They
          stay unreadable, and what you still need has to be entered again
          {of.unopened.length > 0 && <> ({of.unopened.join(', ')})</>}.
        </span>
      )}
      {of.not_judged.length > 0 && (
        <span className="block">
          Some values cannot be judged ({of.not_judged.join(', ')}). They may
          not open either.
        </span>
      )}
      <span className="block">
        Temps will then refuse to start with any other key file. This cannot be
        undone.
      </span>
      <span className="block">
        Without a second factor that works, run <code>{HOST_COMMAND}</code> on
        the server.
      </span>
    </span>
  )
}
