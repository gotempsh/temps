// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getEncryptionStatusOptions,
  giveUpUnreadableSecretsMutation,
  startDataKeysMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { checkStoredSecrets } from '@/api/client/sdk.gen'
import type {
  EncryptionStatusResponse,
  StoredSecretsCheckResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { ConfirmDialog } from '@/components/ui/confirm-dialog'
import { Progress } from '@/components/ui/progress'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { isForbiddenRead } from '@/lib/read-failure'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import { toast } from 'sonner'
import { StartBackupStatus } from './StartBackupStatus'
import {
  Finding,
  type GiveUp,
  StoredSecretsFindings,
} from './StoredSecretsFindings'
import {
  giveUpQuestion,
  problemDetail,
  refreshInterval,
  storedSecretsSummary,
  unreadableRows,
  valuesLabel,
} from './stored-secrets'
import { UseDataKeysDialog } from './UseDataKeysDialog'

/** What protects the stored secrets, and sealing them with data keys. */
export function StoredSecretsCard() {
  const queryClient = useQueryClient()
  const [confirming, setConfirming] = useState(false)
  const [givingUp, setGivingUp] = useState<GiveUp | null>(null)
  const { data, isLoading, error, refetch } = useQuery({
    ...getEncryptionStatusOptions(),
    refetchInterval: (query) => refreshInterval(query.state.data),
  })
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const start = useMutation({
    ...startDataKeysMutation(),
    onSuccess: (next) => {
      queryClient.setQueryData(getEncryptionStatusOptions().queryKey, next)
      toast.success(
        next.state === 'backing_up'
          ? 'Backing up the database'
          : 'Data keys are ready'
      )
    },
    onError: (err, variables) => {
      if (handleSensitiveActionError(err, () => start.mutate(variables))) return
      toast.error(problemDetail(err) ?? 'Failed to start using data keys')
    },
  })

  // Opens every stored secret, so it runs when asked to and is not kept.
  const check = useMutation({
    mutationFn: async (_: { thenStart: boolean }) => {
      const { data } = await checkStoredSecrets({ throwOnError: true })
      return data
    },
    onSuccess: (_result, { thenStart }) => {
      if (thenStart) setConfirming(true)
    },
    onError: (err) =>
      toast.error(problemDetail(err) ?? 'Failed to check the stored secrets'),
  })

  const giveUp = useMutation({
    ...giveUpUnreadableSecretsMutation(),
    onSuccess: ({ values }, { body }) => {
      const rows = unreadableRows([values])
      toast.success(
        body.action === 'delete' ? `${rows} deleted` : `${rows} left as is`
      )
      void queryClient.invalidateQueries({
        queryKey: getEncryptionStatusOptions().queryKey,
      })
      // What was found before is not up to date any more.
      if (check.data) check.mutate({ thenStart: false })
    },
    onError: (err, variables) => {
      if (handleSensitiveActionError(err, () => giveUp.mutate(variables)))
        return
      toast.error(problemDetail(err) ?? 'Failed to change the stored secrets')
    },
  })

  if (isLoading) {
    return (
      <Card>
        <CardContent className="space-y-4">
          <Skeleton className="h-5 w-2/3" />
          <Skeleton className="h-9 w-32" />
        </CardContent>
      </Card>
    )
  }
  if (error || !data) {
    return (
      <Card>
        <CardContent>
          <ReadFailure
            resource="Stored secrets"
            error={error}
            onRetry={isForbiddenRead(error) ? undefined : () => void refetch()}
          />
        </CardContent>
      </Card>
    )
  }
  return (
    <Card>
      <CardContent className="space-y-4">
        <StoredSecretsState status={data} onGiveUp={setGivingUp} />
        {check.data && !confirming && (
          <CheckResult check={check.data} onGiveUp={setGivingUp} />
        )}
        <div className="flex flex-wrap gap-2">
          {data.state === 'encryption_key' && (
            <Button
              type="button"
              onClick={() => check.mutate({ thenStart: true })}
              disabled={check.isPending || start.isPending}
            >
              Use data keys
            </Button>
          )}
          <Button
            type="button"
            variant="outline"
            onClick={() => check.mutate({ thenStart: false })}
            disabled={check.isPending || start.isPending}
          >
            {check.isPending ? 'Checking…' : 'Check secrets'}
          </Button>
        </div>
        <UseDataKeysDialog
          key={check.submittedAt}
          open={confirming}
          onOpenChange={setConfirming}
          check={check.data}
          onConfirm={(body) => {
            setConfirming(false)
            start.mutate({ body })
          }}
        />
        <ConfirmDialog
          open={givingUp !== null}
          onOpenChange={(open) => !open && setGivingUp(null)}
          {...giveUpQuestion(givingUp)}
          destructive={givingUp?.action === 'delete'}
          onConfirm={() => {
            if (!givingUp) return
            const { values, action } = givingUp
            setGivingUp(null)
            giveUp.mutate({
              body: { table: values.table, column: values.column, action },
            })
          }}
        />
        {verificationDialog}
      </CardContent>
    </Card>
  )
}

function StoredSecretsState({
  status,
  onGiveUp,
}: {
  status: EncryptionStatusResponse
  onGiveUp: (choice: GiveUp) => void
}) {
  const summary = storedSecretsSummary(status)
  const found = status.reencryption?.old_format_found
  return (
    <div className="space-y-4">
      <div className="space-y-1">
        <p className="text-sm font-medium">{summary.title}</p>
        <p className="text-sm text-muted-foreground">{summary.detail}</p>
      </div>
      <dl className="text-sm">
        <dt className="text-muted-foreground">Key provider</dt>
        <dd className="font-mono [overflow-wrap:anywhere]">{status.key_ref}</dd>
      </dl>
      {summary.percent !== undefined && (
        <Progress
          value={summary.percent}
          aria-label="Secrets encrypted again"
        />
      )}
      <StartBackupStatus backup={status.backup} />
      <StoredSecretsFindings
        unreadable={status.reencryption?.unreadable}
        unregistered={status.reencryption?.unregistered}
        onGiveUp={onGiveUp}
      />
      {found && (
        <Finding
          title="Secrets in the old format turned up"
          text={`Found ${new Date(found.found_at).toLocaleString()}, after everything was encrypted with data keys: an older Temps wrote them, or someone put them back from a backup. They are encrypted again.`}
          lines={found.values.map(valuesLabel)}
        />
      )}
    </div>
  )
}

function CheckResult({
  check,
  onGiveUp,
}: {
  check: StoredSecretsCheckResponse
  onGiveUp: (choice: GiveUp) => void
}) {
  return (
    <div className="space-y-4" role="status">
      {check.every_value_opens && (
        <p className="text-sm">
          Every known stored secret opens: {check.rows} rows in {check.columns}{' '}
          columns.
        </p>
      )}
      <StoredSecretsFindings
        unreadable={check.unreadable}
        undecided={check.undecided}
        oldFormat={check.old_format}
        unregistered={check.unregistered}
        connections={check.other_connections}
        onGiveUp={onGiveUp}
      />
      {check.accepted > 0 && (
        <p className="text-sm text-muted-foreground">
          {check.accepted} more cannot be read and were accepted as lost.
        </p>
      )}
    </div>
  )
}
