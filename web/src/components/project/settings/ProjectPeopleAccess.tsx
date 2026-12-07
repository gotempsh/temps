// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * People with access to a project, and sharing it with one more person.
 *
 * A project's owners and admins share it here without an instance
 * administrator: look someone up by email (or exact name), pick a role no
 * higher than your own, and they are in. The first share restricts an open
 * project to the people and teams with access, keeping its creator as owner.
 */
import { grantDirectAccess, lookupProjectUser } from '@/api/client'
import {
  getMyProjectAccessOptions,
  listProjectPeopleOptions,
  revokeDirectAccessMutation,
  updateDirectAccessMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { ProjectPersonResponse, TeamRole } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { RoleSelect } from '@/pages/TeamDetail'
import { getErrorMessage } from '@/utils/errorHandling'
import { zodResolver } from '@hookform/resolvers/zod'
import { Callout, DataTable, PageState } from '@temps-sdk/ds'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Trash2, UserPlus } from 'lucide-react'
import { useState } from 'react'
import { Controller, useForm } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'
import {
  assignableRoles,
  invalidateProjectAccess,
  lastPage,
  lookupQueryFor,
} from './ProjectPeopleAccess-shared'

const PAGE_SIZE = 20

const shareSchema = z.object({
  who: z
    .string()
    .trim()
    .min(1, 'Enter their email or name')
    .max(320, 'At most 320 characters'),
  role: z.enum(['owner', 'admin', 'deployer', 'viewer']),
})
type ShareValues = z.infer<typeof shareSchema>

/** A permission plugin's role that grants less than any fixed role. */
const CUSTOM_ROLE = 'custom'

function teamsLine(person: ProjectPersonResponse): string {
  return person.teams
    .map((t) => `${t.team_name} (${t.role ?? CUSTOM_ROLE})`)
    .join(', ')
}

export function ProjectPeopleAccess({ projectId }: { projectId: number }) {
  const queryClient = useQueryClient()
  const [page, setPage] = useState(1)
  // The project travels with the person: if the page moves to another
  // project while the dialog is open, confirming still names this one.
  const [toRemove, setToRemove] = useState<{
    projectId: number
    person: ProjectPersonResponse
  } | null>(null)

  const me = useQuery(
    getMyProjectAccessOptions({ path: { project_id: projectId } })
  )
  const peopleOptions = listProjectPeopleOptions({
    path: { project_id: projectId },
    query: { page, page_size: PAGE_SIZE },
  })
  const people = useQuery(peopleOptions)

  const canManage = me.data?.can_manage_access ?? false
  const restricted = people.data?.restricted ?? me.data?.restricted ?? false
  const roles = assignableRoles(me.data)
  // A person whose direct role is above your own is shown, not edited.
  const canEdit = (person: ProjectPersonResponse) =>
    canManage &&
    person.direct_role !== null &&
    person.direct_role !== undefined &&
    roles.includes(person.direct_role)

  const total = people.data?.total ?? 0

  const refreshAccess = () => {
    void invalidateProjectAccess(queryClient, projectId)
  }

  const form = useForm<ShareValues>({
    resolver: zodResolver(shareSchema),
    defaultValues: { who: '', role: 'viewer' },
  })

  const share = useMutation({
    mutationFn: async (values: ShareValues) => {
      const { data: user } = await lookupProjectUser({
        path: { project_id: projectId },
        query: lookupQueryFor(values.who),
        throwOnError: true,
      })
      const { data } = await grantDirectAccess({
        path: { project_id: projectId },
        body: { user_id: user.id, role: values.role },
        throwOnError: true,
      })
      return data
    },
    onSuccess: (access, submitted) => {
      toast.success(`Shared with ${access.user.name}`)
      // The fields are locked while sharing; still, only clear what was
      // shared, never an entry typed since.
      if (form.getValues('who').trim() === submitted.who.trim()) {
        form.reset({ who: '', role: submitted.role })
      }
      refreshAccess()
    },
    onError: (err) => toast.error(getErrorMessage(err, 'Could not share')),
  })

  const update = useMutation({
    ...updateDirectAccessMutation(),
    onSuccess: (access) => {
      toast.success(`${access.user.name} is now ${access.role}`)
      refreshAccess()
    },
    onError: (err) =>
      toast.error(getErrorMessage(err, 'Could not change role')),
  })

  const revoke = useMutation({
    ...revokeDirectAccessMutation(),
    onSuccess: () => {
      toast.success('Access removed')
      setToRemove(null)
      // Removing the only person on the last page leaves it empty: go back
      // to the last page that still exists.
      setPage((current) => Math.min(current, lastPage(total - 1, PAGE_SIZE)))
      refreshAccess()
    },
    onError: (err) =>
      toast.error(getErrorMessage(err, 'Could not remove access')),
  })

  const rows = people.data?.people ?? []

  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <UserPlus className="h-4 w-4" />
          People with access
        </CardTitle>
        <CardDescription>
          {canManage
            ? restricted
              ? 'Share with someone by their email, with a role up to your own.'
              : 'Sharing restricts this service to the people and teams with access. You stay its owner.'
            : me.isError && me.data === undefined
              ? 'Your role on this service could not be loaded.'
              : 'Only owners and admins of this service can share it.'}
        </CardDescription>
      </CardHeader>
      <CardContent>
        <div className="space-y-4">
          {canManage && (
            <form
              className="flex flex-col gap-2 sm:flex-row sm:items-end"
              onSubmit={form.handleSubmit((values) => share.mutate(values))}
            >
              <div className="w-full space-y-1 sm:flex-1">
                <Label htmlFor="share-who">Email or name</Label>
                <Input
                  id="share-who"
                  placeholder="ana@example.com"
                  autoComplete="off"
                  readOnly={share.isPending}
                  {...form.register('who')}
                />
                {form.formState.errors.who && (
                  <p className="text-xs text-destructive">
                    {form.formState.errors.who.message}
                  </p>
                )}
              </div>
              <div className="w-full space-y-1 sm:w-[180px]">
                <Label htmlFor="share-role">Role</Label>
                <Controller
                  control={form.control}
                  name="role"
                  render={({ field }) => (
                    <RoleSelect
                      id="share-role"
                      value={field.value}
                      onChange={field.onChange}
                      roles={roles}
                      disabled={share.isPending}
                    />
                  )}
                />
              </div>
              <Button type="submit" disabled={share.isPending}>
                {share.isPending ? 'Sharing…' : 'Share'}
              </Button>
            </form>
          )}

          {me.isError && me.data === undefined && (
            <Callout tone="error" title="Could not load your access">
              {getErrorMessage(me.error, 'The access API did not respond.')}{' '}
              Sharing stays hidden until it loads.{' '}
              <Button
                variant="link"
                className="h-auto p-0"
                onClick={() => void me.refetch()}
              >
                Retry
              </Button>
            </Callout>
          )}
          {people.isError && people.data !== undefined && (
            <Callout tone="error" title="Could not refresh people with access">
              Showing the last loaded list.{' '}
              <Button
                variant="link"
                className="h-auto p-0"
                onClick={() => void people.refetch()}
              >
                Retry
              </Button>
            </Callout>
          )}
          {people.isError && people.data === undefined ? (
            <PageState
              variant="failed"
              size="compact"
              icon={UserPlus}
              title="Could not load people with access"
              description={getErrorMessage(
                people.error,
                'The access API did not respond.'
              )}
              action={
                <Button onClick={() => void people.refetch()}>Retry</Button>
              }
            />
          ) : !people.isLoading && !restricted ? (
            <PageState
              variant="empty"
              size="compact"
              icon={UserPlus}
              title="Not shared with anyone yet"
              description={
                people.data?.created_by
                  ? `Created by ${people.data.created_by.name}. Everyone on this Temps can reach it until it is shared.`
                  : 'Everyone on this Temps can reach it until it is shared.'
              }
            />
          ) : (
            <>
              <DataTable
                aria-label="People with access"
                rows={rows}
                rowKey={(person) => person.user.id}
                isLoading={people.isLoading}
                columns={[
                  {
                    key: 'person',
                    header: 'Person',
                    render: (person) => (
                      <div className="min-w-0">
                        <div className="font-medium [overflow-wrap:anywhere]">
                          {person.user.name}
                        </div>
                        {person.granted_by && (
                          <div className="text-xs text-muted-foreground">
                            Shared by {person.granted_by.name}
                          </div>
                        )}
                        {person.teams.length > 0 && (
                          <div className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
                            Through {teamsLine(person)}
                          </div>
                        )}
                      </div>
                    ),
                  },
                  {
                    key: 'role',
                    header: 'Role',
                    className: 'w-[180px]',
                    render: (person) =>
                      canEdit(person) && person.direct_role ? (
                        <div className="space-y-1">
                          <RoleSelect
                            value={person.direct_role}
                            roles={roles}
                            disabled={update.isPending}
                            onChange={(role: TeamRole) =>
                              update.mutate({
                                path: {
                                  project_id: projectId,
                                  user_id: person.user.id,
                                },
                                body: { role },
                              })
                            }
                          />
                          {person.role !== person.direct_role && (
                            <div className="text-xs text-muted-foreground">
                              Direct role. Effective:{' '}
                              <span className="capitalize">
                                {person.role ?? CUSTOM_ROLE}
                              </span>
                            </div>
                          )}
                        </div>
                      ) : (
                        <span className="capitalize">
                          {person.role ?? CUSTOM_ROLE}
                        </span>
                      ),
                  },
                  {
                    key: 'actions',
                    header: <span className="sr-only">Actions</span>,
                    className: 'w-10',
                    render: (person) =>
                      canEdit(person) ? (
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Remove access for ${person.user.name}`}
                          onClick={() => setToRemove({ projectId, person })}
                        >
                          <Trash2 className="size-4 text-destructive" />
                        </Button>
                      ) : null,
                  },
                ]}
              />
              {total > PAGE_SIZE && (
                <ResponsivePagination
                  page={page}
                  pageSize={PAGE_SIZE}
                  total={total}
                  totalPages={Math.ceil(total / PAGE_SIZE)}
                  onPageChange={setPage}
                  ariaLabel="People with access pages"
                />
              )}
            </>
          )}
        </div>
      </CardContent>

      <ConfirmDeleteDialog
        open={toRemove !== null}
        onOpenChange={(open) => {
          if (!open) setToRemove(null)
        }}
        verb="Remove"
        confirmLabel="Remove access"
        resourceType="access for"
        resourceName={toRemove?.person.user.name ?? ''}
        consequences="They lose access to this service immediately, unless a team also gives it to them."
        irreversible={false}
        isPending={revoke.isPending}
        onConfirm={() => {
          if (toRemove) {
            revoke.mutate({
              path: {
                project_id: toRemove.projectId,
                user_id: toRemove.person.user.id,
              },
            })
          }
        }}
      />
    </Card>
  )
}
