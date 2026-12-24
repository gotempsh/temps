// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useContext, useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import { toast } from 'sonner'
import { Button } from '@temps-sdk/ds'
import { updateConnectionMutation } from '@/api/client/@tanstack/react-query.gen'
import type { ConnectionResponse } from '@/api/client/types.gen'
import { ConfirmDialog } from '@/components/ui/confirm-dialog'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { canWriteGitConnections } from '@/lib/instance-admin'
import { scopeChanges, scopeLabel, sharingWarning } from './connection-scope'

/**
 * Who may use a git connection, with the change the viewer may make: the
 * owner shares or takes it back, an administrator only takes it back.
 * Sharing a token asks first, saying teammates then act with it.
 */
export function ConnectionScopeControl({
  connection,
  onChanged,
}: {
  connection: ConnectionResponse
  onChanged: () => void
}) {
  const user = useContext(AuthContext)?.user
  const isAdmin = useIsInstanceAdmin()
  const [confirmOpen, setConfirmOpen] = useState(false)
  const { canShare, canMakePersonal } = scopeChanges(connection, {
    userId: user?.id,
    isAdmin,
    canWrite: canWriteGitConnections(user?.role),
  })
  const warning = sharingWarning(connection)

  const mutation = useMutation({
    ...updateConnectionMutation(),
    onSuccess: (data) => {
      toast.success(
        data.scope === 'team'
          ? `${data.account_name} is shared with the team`
          : `${data.account_name} is personal again`
      )
      onChanged()
    },
    onError: (error) => {
      const problem = error as { detail?: string; title?: string }
      toast.error('Could not change who can use this connection', {
        description: problem?.detail || problem?.title,
      })
    },
  })

  const setScope = (scope: ConnectionResponse['scope']) =>
    mutation.mutate({
      path: { connection_id: connection.id },
      body: { scope },
    })

  return (
    <span className="inline-flex flex-wrap items-center gap-x-2 gap-y-1">
      <span>{scopeLabel(connection.scope)}</span>
      {connection.shared_by && (
        <span className="text-muted-foreground">
          shared by {connection.shared_by}
        </span>
      )}
      {canShare && (
        <Button
          variant="link"
          size="sm"
          className="h-auto p-0"
          disabled={mutation.isPending}
          onClick={() => (warning ? setConfirmOpen(true) : setScope('team'))}
        >
          Share
        </Button>
      )}
      {canMakePersonal && (
        <Button
          variant="link"
          size="sm"
          className="h-auto p-0"
          disabled={mutation.isPending}
          title="Only the person who connected it will be able to use it"
          onClick={() => setScope('personal')}
        >
          Make personal
        </Button>
      )}
      <ConfirmDialog
        open={confirmOpen}
        onOpenChange={setConfirmOpen}
        title="Share this token with the team?"
        description={warning ?? ''}
        confirmLabel="Share token"
        destructive={false}
        onConfirm={() => {
          setConfirmOpen(false)
          setScope('team')
        }}
      />
    </span>
  )
}
