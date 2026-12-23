// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { KeyRound, MoreVertical, Plus } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import { Status } from '@temps-sdk/ds'
import {
  checkRegistryLoginMutation,
  deleteRegistryLoginMutation,
  listRegistryLoginsOptions,
  updateRegistryLoginMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { RegistryLoginResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { EmptyState } from '@/components/ui/empty-state'
import { ReadFailure } from '@/components/ui/read-failure'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { Skeleton } from '@/components/ui/skeleton'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { useNow } from '@/hooks/useNow'
import { problemDetail } from '@/lib/api-problem'
import { isForbiddenRead } from '@/lib/read-failure'
import {
  refreshRegistryLogins,
  registryLoginState,
  shownRegistry,
} from '@/lib/registry-logins'
import { RegistryLoginForm } from './RegistryLoginForm'

const PAGE_SIZE = 20

function usedBy(login: RegistryLoginResponse): string {
  if (!login.project_ids) return 'every service'
  const count = login.project_ids.length
  return count === 1 ? '1 service' : `${count} services`
}

function RegistryLoginRow({
  login,
  now,
  busy,
  onEdit,
  onCheck,
  onToggle,
  onDelete,
}: {
  login: RegistryLoginResponse
  now: number
  busy: boolean
  onEdit: () => void
  onCheck: () => void
  onToggle: () => void
  onDelete: () => void
}) {
  const state = registryLoginState(login, now)
  return (
    <li className="flex items-start gap-3 px-4 py-3">
      <div className="min-w-0 flex-1 space-y-0.5">
        <div className="flex flex-wrap items-center gap-2">
          <p className="text-sm font-medium [overflow-wrap:anywhere]">
            {login.name}
          </p>
          <Status tone={state.tone} label={state.label} />
        </div>
        <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
          <code>{shownRegistry(login)}</code> as <code>{login.username}</code> ·{' '}
          {usedBy(login)}
          {login.expires_at && <> · expires {login.expires_at.slice(0, 10)}</>}
          {login.checked_at && (
            <>
              {' '}
              · checked <TimeAgo date={login.checked_at} />
            </>
          )}
        </p>
        {login.status_detail && login.enabled && (
          <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
            {login.status_detail}
          </p>
        )}
        {login.from_settings && (
          <p className="text-xs text-muted-foreground">
            This release also keeps an unencrypted copy, so the previous version
            can still pull after a downgrade.
          </p>
        )}
      </div>
      <Button variant="outline" size="sm" onClick={onEdit}>
        Edit
      </Button>
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button
            variant="ghost"
            size="icon"
            className="size-8"
            aria-label={`Actions for ${login.name}`}
          >
            <MoreVertical className="size-4" />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuItem disabled={busy} onSelect={onCheck}>
            Check now
          </DropdownMenuItem>
          <DropdownMenuItem disabled={busy} onSelect={onToggle}>
            {login.enabled ? 'Turn off' : 'Turn on'}
          </DropdownMenuItem>
          <DropdownMenuSeparator />
          <DropdownMenuItem className="text-destructive" onSelect={onDelete}>
            Delete
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
    </li>
  )
}

/** The accounts private images are pulled with, and adding one. */
export function RegistryLogins() {
  const queryClient = useQueryClient()
  const now = useNow(60_000)
  const [page, setPage] = useState(1)
  const [editing, setEditing] = useState<RegistryLoginResponse | 'new' | null>(
    null
  )
  const [toDelete, setToDelete] = useState<RegistryLoginResponse | null>(null)
  const logins = useQuery(
    listRegistryLoginsOptions({ query: { page, page_size: PAGE_SIZE } })
  )
  const refresh = () => refreshRegistryLogins(queryClient)
  const failed = (title: string) => (error: unknown) =>
    toast.error(title, {
      description: problemDetail(error, 'Try again in a moment.'),
    })

  const check = useMutation({
    ...checkRegistryLoginMutation(),
    onSuccess: (checked) => {
      if (checked.status === 'working')
        toast.success(`${checked.registry} accepts this login`)
      else
        toast.warning(`${checked.registry}: not confirmed`, {
          description: checked.status_detail ?? undefined,
        })
    },
    onError: failed('The login was not checked'),
    onSettled: refresh,
  })
  const toggle = useMutation({
    ...updateRegistryLoginMutation(),
    onSuccess: (saved) =>
      toast.success(saved.enabled ? 'Login turned on' : 'Login turned off'),
    onError: failed('The login was not changed'),
    onSettled: refresh,
  })
  const remove = useMutation({
    ...deleteRegistryLoginMutation(),
    onSuccess: () => {
      toast.success('Registry login deleted')
      setToDelete(null)
    },
    onError: failed('The login was not deleted'),
    onSettled: refresh,
  })

  const items = logins.data?.items ?? []
  const total = logins.data?.total ?? 0
  const lastPage = Math.max(1, Math.ceil(total / PAGE_SIZE))
  // Deleting the last login of the last page leaves that page empty.
  if (logins.data && page > lastPage) setPage(lastPage)
  const add = (
    <Button size="sm" onClick={() => setEditing('new')}>
      <Plus className="mr-2 size-4" aria-hidden="true" />
      Add login
    </Button>
  )
  return (
    <section aria-labelledby="registry-logins" className="space-y-3">
      <div className="flex items-center justify-between gap-2">
        <h2 id="registry-logins" className="text-base font-semibold">
          Logins
        </h2>
        {editing === null && total > 0 && add}
      </div>
      <RegistryLoginForm
        open={editing !== null}
        login={editing === 'new' ? null : editing}
        onDone={() => setEditing(null)}
      />
      {logins.isError && (
        <ReadFailure
          resource="registry logins"
          error={logins.error}
          cached={logins.data !== undefined}
          onRetry={
            isForbiddenRead(logins.error)
              ? undefined
              : () => void logins.refetch()
          }
          retrying={logins.isFetching}
        />
      )}
      {logins.isPending ? (
        <Skeleton className="h-28 w-full" />
      ) : logins.data === undefined ? null : total === 0 ? (
        editing === null && (
          <EmptyState
            size="compact"
            icon={KeyRound}
            title="No registry login"
            description="Images are pulled without a login. Add one to deploy private images, such as ghcr.io/example/app:v1."
            action={add}
          />
        )
      ) : (
        <>
          <ul role="list" className="divide-y rounded-lg border">
            {items.map((login) => (
              <RegistryLoginRow
                key={login.id}
                login={login}
                now={now}
                busy={check.isPending || toggle.isPending}
                onEdit={() => setEditing(login)}
                onCheck={() => check.mutate({ path: { login_id: login.id } })}
                onToggle={() =>
                  toggle.mutate({
                    path: { login_id: login.id },
                    body: {
                      enabled: !login.enabled,
                      expected_revision: login.revision,
                    },
                  })
                }
                onDelete={() => setToDelete(login)}
              />
            ))}
          </ul>
          {total > PAGE_SIZE && (
            <ResponsivePagination
              page={page}
              pageSize={PAGE_SIZE}
              total={total}
              totalPages={lastPage}
              onPageChange={setPage}
            />
          )}
        </>
      )}
      <ConfirmDeleteDialog
        open={toDelete !== null}
        onOpenChange={(open) => {
          if (!open) setToDelete(null)
        }}
        resourceType="registry login"
        resourceName={toDelete?.name ?? ''}
        confirmLabel="Delete login"
        consequences="Private images from this registry can no longer be pulled with it. Running containers are not touched."
        isPending={remove.isPending}
        onConfirm={() => {
          if (toDelete) remove.mutate({ path: { login_id: toDelete.id } })
        }}
      />
    </section>
  )
}
