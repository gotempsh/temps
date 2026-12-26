// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getEncryptionStatusOptions,
  startDataKeysMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { EncryptionStatusResponse } from '@/api/client/types.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { ConfirmDialog } from '@/components/ui/confirm-dialog'
import { Progress } from '@/components/ui/progress'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { isForbiddenRead } from '@/lib/read-failure'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertTriangle } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import {
  problemDetail,
  refreshInterval,
  storedSecretsSummary,
  unreadableRows,
} from './stored-secrets'

/** What protects the stored secrets, and sealing them with data keys. */
export function StoredSecretsCard() {
  const queryClient = useQueryClient()
  const [confirming, setConfirming] = useState(false)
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
      toast.success('Data keys are ready')
    },
    onError: (err, variables) => {
      if (handleSensitiveActionError(err, () => start.mutate(variables))) return
      toast.error(problemDetail(err) ?? 'Failed to start using data keys')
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
        <StoredSecretsState status={data} />
        {data.state === 'encryption_key' && (
          <Button
            type="button"
            onClick={() => setConfirming(true)}
            disabled={start.isPending}
          >
            Use data keys
          </Button>
        )}
        <ConfirmDialog
          open={confirming}
          onOpenChange={setConfirming}
          title="Use data keys?"
          description="Temps releases from before data keys cannot read the stored secrets any more. Update every separate `temps proxy` first, and take a backup if you may want to go back."
          confirmLabel="Use data keys"
          destructive={false}
          onConfirm={() => {
            setConfirming(false)
            start.mutate({})
          }}
        />
        {verificationDialog}
      </CardContent>
    </Card>
  )
}

function StoredSecretsState({ status }: { status: EncryptionStatusResponse }) {
  const summary = storedSecretsSummary(status)
  const unreadable = status.reencryption?.unreadable ?? []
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
      {unreadable.length > 0 && (
        <Alert>
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>{unreadableRows(unreadable)} cannot be read</AlertTitle>
          <AlertDescription>
            <p>
              No key of this server opens them, so they were left as they are.
              Enter these secrets again.
            </p>
            <ul className="mt-2 font-mono text-xs">
              {unreadable.map((entry) => (
                <li
                  key={`${entry.table}.${entry.column}`}
                  className="[overflow-wrap:anywhere]"
                >
                  {entry.table}.{entry.column}: {entry.rows}
                </li>
              ))}
            </ul>
          </AlertDescription>
        </Alert>
      )}
    </div>
  )
}
