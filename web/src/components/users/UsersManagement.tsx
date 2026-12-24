// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

'use client'

import { PageHeader } from '@/components/layout/PageContainer'

import {
  assignRoleMutation,
  deleteUserMutation,
  removeRoleMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { RouteUserWithRoles } from '@/api/client/types.gen'
import { Avatar, AvatarFallback, AvatarImage } from '@/components/ui/avatar'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { CreateActionButton } from '@/components/ui/create-action-button'
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { EmptyState } from '@/components/ui/empty-state'
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import { isForbiddenRead } from '@/lib/read-failure'
import { AdminOnlyNote } from '@/components/ui/admin-only-note'
import { useAuth } from '@/contexts/AuthContext'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import {
  Edit2,
  KeyRound,
  Link2Off,
  LogOut,
  MoreHorizontal,
  Plus,
  Shield,
  ShieldOff,
  Trash2,
  UserPlus,
} from 'lucide-react'
import { useState } from 'react'
import { Link, useNavigate } from 'react-router'
import { toast } from 'sonner'
import { ResetMfaDialog, ResetMfaTarget } from './ResetMfaDialog'
import { PendingRoleElevationsCard } from './PendingRoleElevationsCard'
import { UserAccessActionDialog } from './UserAccessActionDialog'
import type { UserAccessActionTarget } from './user-access-action'
import { ResetPasswordDialog, ResetPasswordTarget } from './ResetPasswordDialog'
import { RolePermissionDetails } from './RolePermissionDetails'

const availableRoles = [
  {
    value: 'admin',
    label: 'Administrator',
    description: 'Full control of services, users, settings, and the system.',
  },
  {
    value: 'user',
    label: 'User',
    description: 'Can deploy and operate every existing and future service.',
  },
]

interface UsersManagementProps {
  users?: RouteUserWithRoles[]
  isLoading: boolean
  /** The user list read's error. A failed read is never an empty list. */
  error?: unknown
  /** Whether the user list is being re-read (drives the Retry button). */
  retrying?: boolean
  reloadUsers: () => void
  onEditUser: (user: { id: number; name: string; email: string }) => void
}

export function UsersManagement({
  users,
  isLoading,
  error,
  retrying = false,
  reloadUsers,
  onEditUser,
}: UsersManagementProps) {
  const [userToDelete, setUserToDelete] = useState<RouteUserWithRoles | null>(
    null
  )
  const [userToManageRoles, setUserToManageRoles] =
    useState<RouteUserWithRoles | null>(null)
  const [userToResetPassword, setUserToResetPassword] =
    useState<ResetPasswordTarget | null>(null)
  const [userToResetMfa, setUserToResetMfa] = useState<ResetMfaTarget | null>(
    null
  )
  const [userAccessAction, setUserAccessAction] =
    useState<UserAccessActionTarget | null>(null)
  const { user: currentUser } = useAuth()
  // Creating a user needs `users:write`, which only instance administrators
  // hold; offering it to anyone else just leads to a refusal.
  const canManageUsers = useIsInstanceAdmin()
  const queryClient = useQueryClient()
  const navigate = useNavigate()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  // Checked before the empty branch: a refused or failed read must not tell
  // the operator there are no users and invite them to create one.
  const readFailed = error != null

  const deleteUser = useMutation({
    ...deleteUserMutation(),
    meta: {
      errorTitle: 'Failed to delete user',
    },
    onSuccess: () => {
      toast.success('User deleted successfully')
      setUserToDelete(null)
      reloadUsers()
    },
  })

  const assignRole = useMutation({
    ...assignRoleMutation(),
    meta: {
      errorTitle: 'Failed to assign role',
    },
    onSuccess: (_, variables) => {
      toast.success('Role updated successfully')
      // Update local state to reflect the change
      if (userToManageRoles) {
        setUserToManageRoles((prev) => {
          if (!prev) return null
          return {
            ...prev,
            roles: [
              {
                id: Date.now(),
                created_at: new Date().toISOString(),
                updated_at: new Date().toISOString(),
                name: variables.body.role_type,
              },
            ],
          }
        })
      }
      queryClient.invalidateQueries({ queryKey: ['listUsers'] })
      reloadUsers()
    },
    onError: (error, variables) => {
      if (
        handleSensitiveActionError(error, () => assignRole.mutate(variables))
      ) {
        return
      }
      const problem = error as { detail?: string; message?: string }
      toast.error(problem.detail || problem.message || 'Failed to assign role')
    },
  })

  const removeRole = useMutation({
    ...removeRoleMutation(),
    meta: {
      errorTitle: 'Failed to remove role',
    },
    onSuccess: (_, variables) => {
      // Update local state to reflect the change
      if (userToManageRoles) {
        setUserToManageRoles((prev) => {
          if (!prev) return null
          return {
            ...prev,
            roles: prev.roles.filter(
              (r) => r.name !== variables.path.role_type
            ),
          }
        })
      }
      queryClient.invalidateQueries({ queryKey: ['listUsers'] })
      reloadUsers()
    },
  })

  const handleRoleChange = async (
    userId: number,
    roleType: string,
    currentRoles: string[]
  ) => {
    // Remove all existing roles first (since only one role can be active)
    // confirm-delete-guard: ignore -- part of switching a user's role, which the role dialog confirms
    for (const existingRole of currentRoles) {
      if (existingRole !== roleType) {
        await removeRole.mutateAsync({
          path: {
            user_id: userId,
            role_type: existingRole,
          },
        })
      }
    }

    // Check if the user already has this role
    const hasRole = currentRoles.includes(roleType)

    if (!hasRole) {
      // Assign the new role
      await assignRole.mutateAsync({
        path: {
          user_id: userId,
        },
        // The target user is the path's user_id.
        body: {
          role_type: roleType,
        },
      })
    }

    // Keep the dialog open - don't close it
    // The user list will be refreshed automatically via onSuccess callbacks
  }

  return (
    <div className="space-y-4">
      {verificationDialog}
      <ResetPasswordDialog
        user={userToResetPassword}
        onClose={() => setUserToResetPassword(null)}
      />
      <ResetMfaDialog
        user={userToResetMfa}
        onClose={() => setUserToResetMfa(null)}
      />
      <UserAccessActionDialog
        target={userAccessAction}
        onClose={() => setUserAccessAction(null)}
      />
      <PageHeader
        title="Users"
        description="Manage user access and roles"
        actions={
          // Not rendered at all for a role that cannot use it: a disabled
          // administrative action only invites the question why.
          canManageUsers ? (
            <CreateActionButton
              onClick={() => navigate('/settings/users/new')}
              label="Add user"
              icon={<UserPlus className="h-4 w-4" />}
            />
          ) : undefined
        }
      />

      <PendingRoleElevationsCard enabled={canManageUsers} />

      {!canManageUsers && (
        <AdminOnlyNote
          action="add, edit or remove users"
          role={currentUser?.role}
        />
      )}

      <ConfirmDeleteDialog
        open={userToDelete !== null}
        onOpenChange={(open) => {
          if (!open) setUserToDelete(null)
        }}
        resourceType="user"
        resourceName={
          userToDelete?.user.name ||
          userToDelete?.user.username ||
          userToDelete?.user.email ||
          `#${userToDelete?.user.id ?? ''}`
        }
        consequences={
          userToDelete?.user.email
            ? `${userToDelete.user.email} will lose access to the platform and its sessions will end.`
            : 'This user will lose access to the platform and its sessions will end.'
        }
        isPending={deleteUser.isPending}
        onConfirm={() => {
          if (userToDelete)
            deleteUser.mutate({ path: { user_id: userToDelete.user.id } })
        }}
      />

      <Dialog
        open={!!userToManageRoles}
        onOpenChange={(open) => !open && setUserToManageRoles(null)}
      >
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>Manage user role</DialogTitle>
            <p className="text-sm text-muted-foreground">
              Select a role for{' '}
              {userToManageRoles?.user.name || userToManageRoles?.user.username}
              . Only one role can be active at a time.
            </p>
          </DialogHeader>
          <div className="py-4">
            {userToManageRoles && (
              <RadioGroup
                value={
                  Array.from(
                    new Map(
                      userToManageRoles.roles.map((r) => [r.name, r])
                    ).values()
                  )[0]?.name || 'user'
                }
                onValueChange={(value) => {
                  const currentRoles = Array.from(
                    new Map(
                      userToManageRoles.roles.map((r) => [r.name, r])
                    ).values()
                  ).map((r) => r.name)
                  handleRoleChange(
                    userToManageRoles.user.id,
                    value,
                    currentRoles
                  )
                }}
                disabled={assignRole.isPending || removeRole.isPending}
                className="space-y-3"
              >
                {availableRoles.map((role) => {
                  const uniqueRoles = Array.from(
                    new Map(
                      userToManageRoles.roles.map((r) => [r.name, r])
                    ).values()
                  )
                  const isActive = uniqueRoles.some(
                    (r) => r.name === role.value
                  )
                  return (
                    <div
                      key={role.value}
                      className="flex items-start space-x-3 p-3 rounded-lg border bg-card hover:bg-accent/50 transition-colors cursor-pointer"
                    >
                      <RadioGroupItem
                        value={role.value}
                        id={role.value}
                        className="mt-1"
                      />
                      <Label
                        htmlFor={role.value}
                        className="flex-1 cursor-pointer space-y-1"
                      >
                        <div className="flex items-center gap-2">
                          <div className="text-sm font-medium">
                            {role.label}
                          </div>
                          {isActive && (
                            <Badge variant="secondary" className="text-xs">
                              Active
                            </Badge>
                          )}
                        </div>
                        <div className="text-sm text-muted-foreground">
                          {role.description}
                        </div>
                      </Label>
                    </div>
                  )
                })}
              </RadioGroup>
            )}
            {userToManageRoles && (
              <div className="mt-6 border-t border-border/60 pt-6">
                <RolePermissionDetails
                  roleNames={Array.from(
                    new Set(userToManageRoles.roles.map((role) => role.name))
                  )}
                />
              </div>
            )}
          </div>
          <DialogFooter>
            <Button
              variant="secondary"
              onClick={() => setUserToManageRoles(null)}
              disabled={assignRole.isPending || removeRole.isPending}
            >
              {assignRole.isPending || removeRole.isPending
                ? 'Updating...'
                : 'Close'}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {readFailed && !!users?.length && (
        <ReadFailure
          resource="Users"
          error={error}
          cached
          onRetry={reloadUsers}
          retrying={retrying}
        />
      )}

      {isLoading ? (
        <Card>
          <div className="p-4 space-y-4">
            {[...Array(3)].map((_, i) => (
              <div
                key={i}
                className="flex items-center justify-between py-4 animate-pulse"
              >
                <div className="flex items-center gap-4">
                  <div className="h-10 w-10 rounded-full bg-muted" />
                  <div className="space-y-2">
                    <div className="h-4 w-32 bg-muted rounded" />
                    <div className="h-4 w-48 bg-muted rounded" />
                  </div>
                </div>
                <div className="h-8 w-8 bg-muted rounded" />
              </div>
            ))}
          </div>
        </Card>
      ) : readFailed && !users?.length ? (
        <ReadFailure
          resource="Users"
          error={error}
          onRetry={isForbiddenRead(error) ? undefined : reloadUsers}
          retrying={retrying}
        />
      ) : !users?.length ? (
        <EmptyState
          size="compact"
          icon={UserPlus}
          title="No users found"
          description="Get started by creating a new user."
          action={
            canManageUsers ? (
              <Button onClick={() => navigate('/settings/users/new')}>
                <Plus className="mr-2 h-4 w-4" />
                Add user
              </Button>
            ) : undefined
          }
        />
      ) : (
        <Card>
          <div className="divide-y">
            {users.map((user) => (
              <div
                key={user.user.id}
                className="relative flex items-center justify-between p-4 transition-colors hover:bg-accent/40"
              >
                <div className="min-w-0 flex-1">
                  <div className="flex items-center gap-4">
                    <Avatar className="h-10 w-10">
                      <AvatarImage src={user.user.image} />
                      <AvatarFallback>
                        {user.user.username?.slice(0, 2).toUpperCase() ||
                          user.user.name?.slice(0, 2).toUpperCase() ||
                          'U'}
                      </AvatarFallback>
                    </Avatar>
                    <div>
                      <div className="flex items-center gap-2">
                        <h3 className="truncate font-medium">
                          {/* Stretched over the row (after:inset-0), so the
                              whole row opens the user without the row itself
                              being a control that contains another one. */}
                          <Link
                            to={`/settings/users/${user.user.id}`}
                            className="after:absolute after:inset-0 focus-visible:outline-none focus-visible:after:ring-2 focus-visible:after:ring-inset focus-visible:after:ring-ring"
                          >
                            {user.user.name || user.user.username}
                          </Link>
                        </h3>
                        <div className="flex flex-wrap gap-1">
                          {/* Deduplicate roles by name to prevent showing duplicates */}
                          {Array.from(
                            new Map(
                              user.roles.map((role) => [role.name, role])
                            ).values()
                          ).map((role) => (
                            <Badge
                              key={role.id}
                              variant="secondary"
                              className="text-xs"
                            >
                              {role.name}
                            </Badge>
                          ))}
                        </div>
                      </div>
                      <p className="text-sm text-muted-foreground">
                        {user.user.email}
                      </p>
                    </div>
                  </div>
                </div>
                <div className="relative z-10 ml-4">
                  {/* Always mounted; keyed on the permission so a menu left
                      open when access is revoked does not spring back open
                      when it is granted again. */}
                  <DropdownMenu key={canManageUsers ? 'manage' : 'view'}>
                    {canManageUsers && (
                      <>
                        <DropdownMenuTrigger asChild>
                          <Button variant="ghost" size="icon">
                            <MoreHorizontal className="h-4 w-4" />
                            <span className="sr-only">Open menu</span>
                          </Button>
                        </DropdownMenuTrigger>
                        <DropdownMenuContent align="end">
                          <DropdownMenuItem
                            onClick={() =>
                              onEditUser({
                                id: user.user.id,
                                name:
                                  user.user.username || user.user.name || '',
                                email: user.user.email || '',
                              })
                            }
                          >
                            <Edit2 className="mr-2 h-4 w-4" />
                            Edit
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            onClick={() => setUserToManageRoles(user)}
                          >
                            <Shield className="mr-2 h-4 w-4" />
                            Manage roles
                          </DropdownMenuItem>
                          {currentUser?.id === user.user.id ? (
                            <DropdownMenuItem
                              onClick={() => navigate('/account')}
                            >
                              <KeyRound className="mr-2 h-4 w-4" />
                              Change your password
                            </DropdownMenuItem>
                          ) : (
                            <DropdownMenuItem
                              disabled={!!user.user.deleted_at}
                              onClick={() =>
                                setUserToResetPassword({
                                  id: user.user.id,
                                  name:
                                    user.user.name || user.user.username || '',
                                  email: user.user.email || '',
                                })
                              }
                            >
                              <KeyRound className="mr-2 h-4 w-4" />
                              Reset password
                            </DropdownMenuItem>
                          )}
                          {currentUser?.id !== user.user.id && (
                            <DropdownMenuItem
                              // Kept visible when there is nothing to reset,
                              // so admins learn the recovery path exists.
                              disabled={
                                !user.user.mfa_enabled || !!user.user.deleted_at
                              }
                              onClick={() =>
                                setUserToResetMfa({
                                  id: user.user.id,
                                  name:
                                    user.user.name || user.user.username || '',
                                  email: user.user.email || '',
                                })
                              }
                            >
                              <ShieldOff className="mr-2 h-4 w-4" />
                              {user.user.mfa_enabled
                                ? 'Reset MFA'
                                : 'Reset MFA (not enrolled)'}
                            </DropdownMenuItem>
                          )}
                          {currentUser?.id !== user.user.id && (
                            <>
                              <DropdownMenuItem
                                disabled={!!user.user.deleted_at}
                                onClick={() =>
                                  setUserAccessAction({
                                    id: user.user.id,
                                    name:
                                      user.user.name ||
                                      user.user.username ||
                                      '',
                                    email: user.user.email || '',
                                    action: 'reset_sso_link',
                                  })
                                }
                              >
                                <Link2Off className="mr-2 h-4 w-4" />
                                Reset SSO link
                              </DropdownMenuItem>
                              <DropdownMenuItem
                                onClick={() =>
                                  setUserAccessAction({
                                    id: user.user.id,
                                    name:
                                      user.user.name ||
                                      user.user.username ||
                                      '',
                                    email: user.user.email || '',
                                    action: 'revoke_sessions',
                                  })
                                }
                              >
                                <LogOut className="mr-2 h-4 w-4" />
                                Sign out everywhere
                              </DropdownMenuItem>
                            </>
                          )}
                          <DropdownMenuSeparator />
                          <DropdownMenuItem
                            onClick={() => setUserToDelete(user)}
                            className="text-destructive"
                          >
                            <Trash2 className="mr-2 h-4 w-4" />
                            Delete
                          </DropdownMenuItem>
                        </DropdownMenuContent>
                      </>
                    )}
                  </DropdownMenu>
                </div>
              </div>
            ))}
          </div>
        </Card>
      )}
    </div>
  )
}
