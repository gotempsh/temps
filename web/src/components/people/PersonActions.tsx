// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useNavigate } from 'react-router'
import { MoreHorizontal } from 'lucide-react'
import { notify } from '@temps-sdk/ds'
import {
  deleteAnalyticsPersonMutation,
  getAnalyticsPersonQueryKey,
  getAnalyticsPersonTimelineQueryKey,
  searchAnalyticsPersonsQueryKey,
  unlinkAnalyticsVisitorMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { PersonProfile, ProjectResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { queryKeyPrefix } from '@/lib/refresh'
import { personName } from './person-timeline'

/** Every cached read about people in a project, after a write changed them. */
function invalidatePeople(
  queryClient: ReturnType<typeof useQueryClient>,
  projectId: number
) {
  const scope = { path: { project_id: projectId } }
  for (const queryKey of [
    queryKeyPrefix(getAnalyticsPersonQueryKey, scope),
    queryKeyPrefix(getAnalyticsPersonTimelineQueryKey, scope),
    queryKeyPrefix(searchAnalyticsPersonsQueryKey, scope),
  ]) {
    void queryClient.invalidateQueries({ queryKey })
  }
}

/** "Unlink device" on one row of a person's devices. */
export function UnlinkDeviceButton({
  project,
  visitorId,
  label,
  profile,
}: {
  project: ProjectResponse
  visitorId: number
  label: string
  profile: PersonProfile
}) {
  const [open, setOpen] = useState(false)
  const queryClient = useQueryClient()
  const navigate = useNavigate()
  const unlink = useMutation({
    ...unlinkAnalyticsVisitorMutation(),
    meta: { errorTitle: 'Could not unlink the device' },
    onSuccess: () => {
      notify.ok(`${label} unlinked`)
      invalidatePeople(queryClient, project.id)
      // The last device gone means the person is gone too.
      if (profile.devices.length <= 1)
        void navigate(`/projects/${project.slug}/analytics/people`)
    },
  })
  return (
    <>
      <Button
        variant="ghost"
        size="sm"
        onClick={() => setOpen(true)}
        disabled={unlink.isPending}
      >
        Unlink device
      </Button>
      <ConfirmDeleteDialog
        open={open}
        onOpenChange={setOpen}
        verb="Unlink"
        resourceType="device"
        resourceName={label}
        irreversible={false}
        consequences={`${label} stops counting as this user and becomes an anonymous visitor. Your backend's next identify() can link it again.`}
        confirmLabel="Unlink device"
        onConfirm={() =>
          unlink.mutate({
            path: { project_id: project.id },
            body: { visitor_id: visitorId },
          })
        }
      />
    </>
  )
}

/** The profile header's "…" menu: delete the person, last and destructive. */
export function PersonMenu({
  project,
  profile,
}: {
  project: ProjectResponse
  profile: PersonProfile
}) {
  const [open, setOpen] = useState(false)
  const queryClient = useQueryClient()
  const navigate = useNavigate()
  const person = profile.person
  const remove = useMutation({
    ...deleteAnalyticsPersonMutation(),
    meta: { errorTitle: 'Could not delete the person' },
    onSuccess: (record) => {
      setOpen(false)
      invalidatePeople(queryClient, project.id)
      void navigate(
        `/projects/${project.slug}/analytics/people/deletions/${record.id}`
      )
    },
  })
  return (
    <>
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button variant="outline" size="icon" aria-label="Person actions">
            <MoreHorizontal className="size-4" />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuItem
            className="text-destructive focus:text-destructive"
            onSelect={() => setOpen(true)}
          >
            Delete person
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
      <ConfirmDeleteDialog
        open={open}
        onOpenChange={setOpen}
        resourceType="person"
        resourceName={personName(person)}
        requireTypedName
        isPending={remove.isPending}
        consequences={
          <span className="block space-y-2">
            <span className="block">
              Deletes their visitors, events, session replays, errors, request
              logs and the emails sent only to them.
            </span>
            <span className="block">
              Payment amounts and AI usage cost are kept, without their
              identity.
            </span>
          </span>
        }
        confirmLabel="Delete person"
        onConfirm={() =>
          remove.mutate(
            {
              path: { project_id: project.id },
              body: person.user_id
                ? { user_id: person.user_id }
                : {
                    visitor_id:
                      person.visitor_id ?? profile.devices[0]?.visitor_id,
                  },
            },
            { onError: () => setOpen(false) }
          )
        }
      />
    </>
  )
}
