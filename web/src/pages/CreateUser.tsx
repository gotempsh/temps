// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  addTeamMemberMutation,
  createUserMutation,
  getApiKeyPermissionsOptions,
  getApprovalsStatusOptions,
  listTeamsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type { TeamRole } from '@/api/client'
import { RolePermissionDetails } from '@/components/users/RolePermissionDetails'
import { TeamFieldHint } from '@/components/users/TeamFieldHint'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { PageHeader } from '@/components/layout/PageContainer'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Form,
  FormControl,
  FormDescription,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { isApprovalRequired } from '@/lib/approvals'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import {
  PASSWORD_REQUIREMENTS,
  generateCompliantPassword,
  passwordRequirementResults,
  passwordSchemaFor,
} from '@/lib/password-policy'
import { useText, type AreaTranslator } from '@/i18n'
import { Callout } from '@temps-sdk/ds'
import { problemDetail } from '@/lib/api-problem'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  ArrowLeft,
  Check,
  Circle,
  Eye,
  EyeOff,
  Loader2,
  WandSparkles,
} from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { Link, useNavigate } from 'react-router'
import { toast } from 'sonner'
import { z } from 'zod'
import { reportSubmitFailure } from '@/lib/unhandled-rejections'

const createUserSchemaFor = (t: AreaTranslator<'auth'>) =>
  z.object({
    name: z.string().min(3, 'Name must be at least 3 characters'),
    email: z.email('Enter a valid email address'),
    password: passwordSchemaFor(t),
    role: z.enum(['user', 'admin']),
    mustChangePassword: z.boolean(),
    teamId: z.string(),
    teamRole: z.enum(['owner', 'admin', 'deployer', 'viewer']),
  })

/** While approvals are on nobody chooses the password of a new account. */
const createHeldUserSchemaFor = (t: AreaTranslator<'auth'>) =>
  createUserSchemaFor(t).extend({ password: z.string() })

type CreateUserFormData = z.infer<ReturnType<typeof createUserSchemaFor>>

const ROLE_OPTIONS = [
  {
    value: 'user' as const,
    label: 'User',
    description:
      'Can deploy and operate every existing and future service, but cannot manage users or system settings.',
  },
  {
    value: 'admin' as const,
    label: 'Administrator',
    description:
      'Full control of services, users, roles, settings, and system resources.',
  },
]

const TEAM_ROLE_OPTIONS: Array<{
  value: TeamRole
  label: string
  description: string
}> = [
  { value: 'viewer', label: 'Viewer', description: 'Can view team services.' },
  {
    value: 'deployer',
    label: 'Deployer',
    description: 'Can view and deploy team services.',
  },
  {
    value: 'admin',
    label: 'Team admin',
    description: 'Can operate services and manage team members.',
  },
  {
    value: 'owner',
    label: 'Team owner',
    description: 'Full control of the team and its service access.',
  },
]

export function CreateUser() {
  usePageTitle('Create user')
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const { setBreadcrumbs } = useBreadcrumbs()
  const [showPassword, setShowPassword] = useState(false)
  const [teamAssignmentFailure, setTeamAssignmentFailure] = useState<{
    userId: number
    teamId: number
    role: TeamRole
  } | null>(null)
  const pendingTeamAssignment = useRef<{
    teamId: number
    role: TeamRole
  } | null>(null)

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Users', href: '/settings/users' },
      { label: 'Create user' },
    ])
  }, [setBreadcrumbs])

  const permissionsQuery = useQuery({
    ...getApiKeyPermissionsOptions({}),
  })
  const teamsQuery = useQuery(
    listTeamsOptions({ query: { page: 1, page_size: 100 } })
  )

  const teamsStatus = teamsQuery.isPending
    ? 'pending'
    : teamsQuery.isError
      ? 'error'
      : teamsQuery.data?.teams.length
        ? 'available'
        : 'empty'

  const approvals = useQuery({ ...getApprovalsStatusOptions() })
  const approvalsOn = approvals.data?.configured === true

  // The password rules are worded once, for every page that sets one.
  const authText = useText('auth')
  const form = useForm<CreateUserFormData>({
    resolver: zodResolver(
      approvalsOn
        ? createHeldUserSchemaFor(authText)
        : createUserSchemaFor(authText)
    ),
    defaultValues: {
      name: '',
      email: '',
      password: '',
      role: 'user',
      mustChangePassword: true,
      teamId: '',
      teamRole: 'viewer',
    },
  })

  const password = useWatch({ control: form.control, name: 'password' })
  const selectedRole = useWatch({ control: form.control, name: 'role' })
  const selectedTeamId = useWatch({ control: form.control, name: 'teamId' })
  const selectedTeamRole = useWatch({ control: form.control, name: 'teamRole' })
  const requirementResults = passwordRequirementResults(password)

  // Used right after the account is created and again on retry; either way the
  // account already exists, which is what the operator needs to know. The
  // banner below the form keeps the retry guidance on screen.
  const addTeamMember = useMutation({
    ...addTeamMemberMutation(),
    meta: {
      errorTitle:
        'Team assignment failed. The account exists, so retrying is safe',
    },
  })

  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const createUser = useMutation({
    ...createUserMutation(),
    meta: { errorTitle: 'Failed to create user' },
    onError: (error, variables) => {
      if (handleSensitiveActionError(error, () => createUser.mutate(variables)))
        return
      toast.error('Failed to create user', {
        description: problemDetail(error, 'Check the details and try again.'),
      })
    },
    onSuccess: async (createdUser) => {
      const teamAssignment = pendingTeamAssignment.current
      if (teamAssignment) {
        try {
          await addTeamMember.mutateAsync({
            path: { team_id: teamAssignment.teamId },
            body: {
              user_id: createdUser.user.id,
              role: teamAssignment.role,
            },
          })
          toast.success('User created and added to the team')
        } catch {
          setTeamAssignmentFailure({
            userId: createdUser.user.id,
            teamId: teamAssignment.teamId,
            role: teamAssignment.role,
          })
          await queryClient.invalidateQueries({ queryKey: ['listUsers'] })
          return
        }
      } else {
        toast.success('User created successfully')
      }
      await queryClient.invalidateQueries({ queryKey: ['listUsers'] })
      navigate('/settings/users')
    },
  })

  const handleSubmit = async (data: CreateUserFormData) => {
    if (teamAssignmentFailure) return
    pendingTeamAssignment.current = data.teamId
      ? { teamId: Number(data.teamId), role: data.teamRole }
      : null
    try {
      await createUser.mutateAsync({
        body: {
          username: data.name,
          email: data.email,
          roles: [data.role],
          // Without a password there is none to change at first sign-in.
          ...(approvalsOn
            ? { must_change_password: false }
            : {
                password: data.password,
                must_change_password: data.mustChangePassword,
              }),
        },
      })
    } catch (error) {
      if (isApprovalRequired(error)) {
        // Recorded for a second person; the app-wide notice says so. The team
        // is chosen once the account exists.
        navigate('/settings/users')
        return
      }
      // The mutation's error handler already shows the failure toast with the
      // server's reason. Letting the rejection reach react-hook-form's submit
      // handler would also surface it as an unhandled rejection, thrown as a
      // bare object with no message or stack.
      reportSubmitFailure(error)
    }
  }

  const retryTeamAssignment = async () => {
    if (!teamAssignmentFailure) return
    try {
      await addTeamMember.mutateAsync({
        path: { team_id: teamAssignmentFailure.teamId },
        body: {
          user_id: teamAssignmentFailure.userId,
          role: teamAssignmentFailure.role,
        },
      })
      setTeamAssignmentFailure(null)
      toast.success('User added to the team')
      navigate('/settings/users')
    } catch {
      // The app-wide mutation handler already toasts this failure.
    }
  }

  const selectedRoleAvailable = permissionsQuery.data?.roles.some(
    (role) => role.name === selectedRole
  )

  return (
    <div className="space-y-6">
      {/* Outside the form: the dialog submits a form of its own. */}
      {verificationDialog}
      <div className="space-y-1">
        <Button type="button" variant="ghost" size="sm" asChild>
          <Link to="/settings/users">
            <ArrowLeft className="size-4 shrink-0" />
            Back to users
          </Link>
        </Button>
        <PageHeader
          title="Create user"
          description="Create login credentials, choose the platform role, and review every permission before granting access."
        />
      </div>

      <Form {...form}>
        <form
          onSubmit={(event) => {
            void form.handleSubmit(handleSubmit)(event)
          }}
          className="grid gap-6 lg:grid-cols-[minmax(0,3fr)_minmax(20rem,2fr)] lg:items-start"
        >
          <div className="min-w-0 space-y-6">
            <Card>
              <CardHeader>
                <CardTitle>Account details</CardTitle>
              </CardHeader>
              <CardContent className="space-y-5">
                <div className="grid gap-5 sm:grid-cols-2">
                  <FormField
                    control={form.control}
                    name="name"
                    render={({ field }) => (
                      <FormItem>
                        <FormLabel>Name</FormLabel>
                        <FormControl>
                          <Input
                            placeholder="Alex Morgan"
                            autoComplete="name"
                            {...field}
                          />
                        </FormControl>
                        <FormMessage />
                      </FormItem>
                    )}
                  />
                  <FormField
                    control={form.control}
                    name="email"
                    render={({ field }) => (
                      <FormItem>
                        <FormLabel>Email</FormLabel>
                        <FormControl>
                          <Input
                            type="email"
                            placeholder="alex@example.com"
                            autoComplete="email"
                            {...field}
                          />
                        </FormControl>
                        <FormMessage />
                      </FormItem>
                    )}
                  />
                </div>

                {approvalsOn ? (
                  <Callout tone="info" title="The new user sets their password">
                    Approvals are on, so another administrator approves this
                    account first and you do not choose its password. Once it is
                    approved, its owner uses “Forgot password”, or an
                    administrator resets the password.
                  </Callout>
                ) : (
                  <>
                    <FormField
                      control={form.control}
                      name="password"
                      render={({ field }) => (
                        <FormItem>
                          <FormLabel>Temporary password</FormLabel>
                          <FormControl>
                            <div className="relative">
                              <Input
                                type={showPassword ? 'text' : 'password'}
                                placeholder="Enter a temporary password"
                                autoComplete="new-password"
                                className="pr-20"
                                {...field}
                              />
                              <Tooltip>
                                <TooltipTrigger asChild>
                                  <Button
                                    type="button"
                                    variant="ghost"
                                    size="icon"
                                    className="absolute inset-y-0 right-10 text-muted-foreground hover:text-foreground"
                                    onClick={() => {
                                      field.onChange(
                                        generateCompliantPassword()
                                      )
                                      setShowPassword(true)
                                    }}
                                    aria-label="Generate a secure temporary password"
                                  >
                                    <WandSparkles className="size-4 shrink-0" />
                                  </Button>
                                </TooltipTrigger>
                                <TooltipContent>
                                  Generate secure password
                                </TooltipContent>
                              </Tooltip>
                              <Button
                                type="button"
                                variant="ghost"
                                size="icon"
                                className="absolute inset-y-0 right-0"
                                onClick={() =>
                                  setShowPassword((visible) => !visible)
                                }
                              >
                                {showPassword ? (
                                  <EyeOff className="size-4 shrink-0" />
                                ) : (
                                  <Eye className="size-4 shrink-0" />
                                )}
                                <span className="sr-only">
                                  {showPassword
                                    ? 'Hide password'
                                    : 'Show password'}
                                </span>
                              </Button>
                            </div>
                          </FormControl>
                          <FormDescription>
                            The password must meet every requirement below.
                          </FormDescription>
                          <FormMessage />
                          <ul role="list" className="grid gap-2 sm:grid-cols-2">
                            {PASSWORD_REQUIREMENTS.map((requirement, index) => {
                              const met =
                                requirementResults[index]?.met ?? false
                              return (
                                <li
                                  key={requirement.id}
                                  className="flex items-baseline gap-2 text-base text-muted-foreground sm:text-sm"
                                >
                                  {met ? (
                                    <Check className="size-4 h-lh shrink-0 stroke-emerald-600" />
                                  ) : (
                                    <Circle className="size-4 h-lh shrink-0 stroke-muted-foreground" />
                                  )}
                                  <div>
                                    {authText(
                                      `password.rule.${requirement.id}`
                                    )}
                                  </div>
                                </li>
                              )
                            })}
                          </ul>
                        </FormItem>
                      )}
                    />

                    <FormField
                      control={form.control}
                      name="mustChangePassword"
                      render={({ field }) => (
                        <FormItem className="rounded-lg bg-muted/50 p-4">
                          <div className="flex items-start gap-3">
                            <FormControl>
                              <Checkbox
                                checked={field.value}
                                onCheckedChange={field.onChange}
                              />
                            </FormControl>
                            <div className="min-w-0 space-y-1">
                              <FormLabel>
                                Require a new password at first sign-in
                              </FormLabel>
                              <FormDescription className="text-pretty text-base sm:text-sm">
                                The temporary password only starts a protected
                                password-change session. The user cannot access
                                the platform until they choose a new password.
                              </FormDescription>
                            </div>
                          </div>
                        </FormItem>
                      )}
                    />
                  </>
                )}
              </CardContent>
            </Card>

            <Card>
              <CardHeader>
                <CardTitle>Role</CardTitle>
              </CardHeader>
              <CardContent>
                <FormField
                  control={form.control}
                  name="role"
                  render={({ field }) => (
                    <FormItem>
                      <FormControl>
                        <RadioGroup
                          value={field.value}
                          onValueChange={field.onChange}
                          className="grid gap-3 sm:grid-cols-2"
                        >
                          {ROLE_OPTIONS.map((role) => (
                            <Label
                              key={role.value}
                              htmlFor={`role-${role.value}`}
                              className="flex cursor-pointer items-start gap-3 rounded-lg border border-border/60 p-4 has-[[data-state=checked]]:border-primary has-[[data-state=checked]]:bg-primary/5"
                            >
                              <RadioGroupItem
                                id={`role-${role.value}`}
                                value={role.value}
                                className="shrink-0"
                              />
                              <div className="min-w-0 space-y-1">
                                <div className="font-medium">{role.label}</div>
                                <p className="text-pretty text-base font-normal text-muted-foreground sm:text-sm">
                                  {role.description}
                                </p>
                              </div>
                            </Label>
                          ))}
                        </RadioGroup>
                      </FormControl>
                      <FormMessage />
                    </FormItem>
                  )}
                />
              </CardContent>
            </Card>

            <Card>
              <CardHeader>
                <CardTitle>Team membership</CardTitle>
              </CardHeader>
              <CardContent className="space-y-5">
                <div className="grid gap-5 sm:grid-cols-2">
                  <FormField
                    control={form.control}
                    name="teamId"
                    render={({ field }) => (
                      <FormItem>
                        <FormLabel>Team</FormLabel>
                        <Select
                          value={field.value || '__none__'}
                          onValueChange={(value) =>
                            field.onChange(value === '__none__' ? '' : value)
                          }
                          disabled={teamsQuery.isLoading || teamsQuery.isError}
                        >
                          <FormControl>
                            <SelectTrigger>
                              <SelectValue
                                placeholder={
                                  teamsQuery.isLoading
                                    ? 'Loading teams…'
                                    : 'No team'
                                }
                              />
                            </SelectTrigger>
                          </FormControl>
                          <SelectContent>
                            <SelectItem value="__none__">No team</SelectItem>
                            {teamsQuery.data?.teams.map((team) => (
                              <SelectItem key={team.id} value={String(team.id)}>
                                {team.name}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                        <FormDescription
                          className={
                            teamsQuery.isError ? 'text-destructive' : undefined
                          }
                        >
                          <TeamFieldHint status={teamsStatus} />
                        </FormDescription>
                        <FormMessage />
                      </FormItem>
                    )}
                  />

                  <FormField
                    control={form.control}
                    name="teamRole"
                    render={({ field }) => (
                      <FormItem>
                        <FormLabel>Team role</FormLabel>
                        <Select
                          value={field.value}
                          onValueChange={field.onChange}
                          disabled={!selectedTeamId}
                        >
                          <FormControl>
                            <SelectTrigger>
                              <SelectValue />
                            </SelectTrigger>
                          </FormControl>
                          <SelectContent>
                            {TEAM_ROLE_OPTIONS.map((role) => (
                              <SelectItem key={role.value} value={role.value}>
                                {role.label}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                        <FormDescription>
                          {
                            TEAM_ROLE_OPTIONS.find(
                              (role) => role.value === selectedTeamRole
                            )?.description
                          }
                        </FormDescription>
                        <FormMessage />
                      </FormItem>
                    )}
                  />
                </div>

                {approvalsOn && selectedTeamId && (
                  <Callout tone="info" title="Add them to the team later">
                    The account does not exist until it is approved. Add it to
                    the team from the team’s page then.
                  </Callout>
                )}

                {selectedTeamId && (
                  <div className="rounded-lg border border-border/60 bg-muted/40 p-4 text-sm text-muted-foreground">
                    Team membership and the platform role are separate. A User
                    still has all-service access from their platform role;
                    joining a team does not narrow those permissions.
                  </div>
                )}
              </CardContent>
            </Card>

            <div className="flex flex-col-reverse gap-3 sm:flex-row sm:justify-end">
              {teamAssignmentFailure ? (
                <Alert className="w-full text-left">
                  <AlertTitle>
                    Account created; team assignment pending
                  </AlertTitle>
                  <AlertDescription className="space-y-3">
                    <p>
                      The account is ready, but it has not been added to the
                      selected team. Retry safely without creating a duplicate
                      account.
                    </p>
                    <div className="flex flex-wrap gap-3">
                      <Button
                        type="button"
                        onClick={retryTeamAssignment}
                        disabled={addTeamMember.isPending}
                      >
                        {addTeamMember.isPending && (
                          <Loader2 className="size-4 shrink-0 animate-spin" />
                        )}
                        Retry team assignment
                      </Button>
                      <Button type="button" variant="outline" asChild>
                        <Link to="/settings/users">Finish without team</Link>
                      </Button>
                    </div>
                  </AlertDescription>
                </Alert>
              ) : (
                <>
                  <Button type="button" variant="outline" asChild>
                    <Link to="/settings/users">Cancel</Link>
                  </Button>
                  <Button
                    type="submit"
                    disabled={
                      createUser.isPending ||
                      addTeamMember.isPending ||
                      permissionsQuery.isLoading ||
                      permissionsQuery.isError ||
                      !selectedRoleAvailable
                    }
                  >
                    {createUser.isPending && (
                      <Loader2 className="size-4 shrink-0 animate-spin" />
                    )}
                    {createUser.isPending ? 'Creating user…' : 'Create user'}
                  </Button>
                </>
              )}
            </div>
          </div>

          <Card className="min-w-0 lg:sticky lg:top-4">
            <CardHeader>
              <CardTitle>
                {selectedRole === 'admin' ? 'Administrator' : 'User'} access
              </CardTitle>
            </CardHeader>
            <CardContent>
              <RolePermissionDetails roleNames={[selectedRole]} />
            </CardContent>
          </Card>
        </form>
      </Form>
    </div>
  )
}
