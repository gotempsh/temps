// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  deleteOidcProviderMutation,
  listOidcProviderUsersOptions,
  listOidcProvidersOptions,
  listOidcProvidersQueryKey,
  testOidcProviderMutation,
  updateOidcProviderMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  OidcProviderResponse,
  OidcProviderUserResponse,
  OidcTestConnectionResponse,
  UpdateOidcProviderRequest,
} from '@/api/client/types.gen'
import { OidcProviderForm } from '@/components/settings/OidcProviderForm'
import { OidcRoleMappingsCard } from '@/components/settings/OidcRoleMappingsCard'
import {
  getOidcRedirectUri,
  isOidcEditFormValid,
  oidcProviderUpdate,
  problemMessage,
  providerToFormValues,
  type UsersToUnlink,
  usersToUnlink,
} from '@/components/settings/oidc-provider-constants'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { PageHeader } from '@/components/layout/PageContainer'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { usePageTitle } from '@/hooks/usePageTitle'
import { isApprovalRequired } from '@/lib/approvals'
import { saveWithVerificationRetry } from '@/lib/sensitiveActionProblem'
import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import {
  AlertCircle,
  ArrowLeft,
  Cloud,
  KeyRound,
  ShieldCheck,
  Trash2,
  Users as UsersIcon,
} from 'lucide-react'
import { useEffect, useMemo, useRef, useState } from 'react'
import { Link, useNavigate, useParams } from 'react-router'
import { toast } from 'sonner'
import { ScrollRegion } from '@/components/ui/scroll-region'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'

/**
 * ADR-045 §4: tooltip shown on the disabled delete control for the provider
 * Temps Cloud provisions for console access — matches the wording used on
 * the SSO provider list (`AuthSettingsPage.tsx`).
 */
const MANAGED_BY_CLOUD_TOOLTIP =
  'Managed by Temps Cloud. Turn off "Console access through Temps Cloud" on the Temps Cloud settings page to remove it.'

function formatDate(iso: string): string {
  try {
    return new Date(iso).toLocaleString()
  } catch {
    return iso
  }
}

export function OidcProviderDetailPage() {
  usePageTitle('SSO provider')
  const params = useParams<{ providerId: string }>()
  const providerId = Number(params.providerId)
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const { setBreadcrumbs } = useBreadcrumbs()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const [testResult, setTestResult] =
    useState<OidcTestConnectionResponse | null>(null)
  const [deleteOpen, setDeleteOpen] = useState(false)
  // A save the server refused because it would unlink users, until the
  // administrator accepts that or not.
  const [unlinkingSave, setUnlinkingSave] = useState<{
    providerId: number
    body: UpdateOidcProviderRequest
    onSaved: () => void
    unlinks: UsersToUnlink
  } | null>(null)

  const providersQuery = useQuery(listOidcProvidersOptions())
  const provider: OidcProviderResponse | undefined =
    providersQuery.data?.find((p) => p.id === providerId) ?? undefined

  const [usersPage, setUsersPage] = useState(1)
  const usersQuery = useQuery({
    ...listOidcProviderUsersOptions({
      path: { provider_id: providerId },
      query: { page: usersPage, page_size: PROVIDER_USERS_PER_PAGE },
    }),
    enabled: Number.isFinite(providerId) && providerId > 0,
    placeholderData: keepPreviousData,
  })

  const redirectUri = useMemo(() => getOidcRedirectUri(), [])

  const onPage = useRef(false)
  useEffect(() => {
    onPage.current = true
    return () => {
      onPage.current = false
    }
  }, [])
  const updateProvider = useMutation({
    ...updateOidcProviderMutation(),
    // Replaces the app-wide error toast. On this page each save answers its
    // own refusal: identity verification, the unlink question or a toast.
    // Those handlers do not run once the page is left, and nobody is there to
    // be asked, so then any refusal is announced here. A save held for a
    // second person is not one, and the app-wide notice already says so.
    onError: (error) => {
      if (onPage.current || isApprovalRequired(error)) return
      toast.error('The SSO provider was not saved', {
        description: problemMessage(error, 'Open the provider and try again.'),
      })
    },
    onSuccess: async () => {
      toast.success('SSO provider saved')
      await queryClient.invalidateQueries({
        predicate: (query) => {
          const key = query.queryKey[0] as { _id?: string } | undefined
          return (
            key?._id === 'listOidcProviders' ||
            // An accepted unlink empties the users panel.
            key?._id === 'listOidcProviderUsers'
          )
        },
      })
    },
  })
  // The retry after identity verification keeps the editor's `onSaved`, so a
  // save that needed verification still moves the editor's baseline.
  const saveProvider = saveWithVerificationRetry<{
    path: { provider_id: number }
    body: UpdateOidcProviderRequest
  }>(
    updateProvider.mutate,
    handleSensitiveActionError,
    (error, { path, body }, onSaved) => {
      const unlinks = usersToUnlink(error)
      if (!unlinks) {
        toast.error(problemMessage(error, 'Failed to update SSO provider'))
        return
      }
      setUnlinkingSave({ providerId: path.provider_id, body, onSaved, unlinks })
    }
  )
  const acceptUnlink = () => {
    if (!unlinkingSave) return
    const { providerId: savedId, body, onSaved } = unlinkingSave
    setUnlinkingSave(null)
    saveProvider(
      { path: { provider_id: savedId }, body: { ...body, unlink_users: true } },
      onSaved
    )
  }

  const deleteProvider = useMutation({
    ...deleteOidcProviderMutation(),
    onSuccess: async () => {
      toast.success('SSO provider removed')
      await queryClient.invalidateQueries({
        queryKey: listOidcProvidersQueryKey(),
      })
      navigate('/settings/auth')
    },
    onError: (error) => {
      setDeleteOpen(false)
      toast.error(problemMessage(error, 'Failed to delete SSO provider'))
    },
  })

  const testProvider = useMutation({
    ...testOidcProviderMutation(),
    onSuccess: (response) => {
      setTestResult(response ?? null)
    },
    onError: (error) => {
      setTestResult({
        success: false,
        message: problemMessage(error, 'Connection test failed'),
      })
    },
  })

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Authentication', href: '/settings/auth' },
      { label: provider?.name ?? 'Provider' },
    ])
  }, [setBreadcrumbs, provider?.name])

  if (!Number.isFinite(providerId) || providerId <= 0) {
    return (
      <div className="space-y-4">
        <Alert variant="destructive">
          <AlertCircle className="h-4 w-4" />
          <AlertTitle>Invalid provider</AlertTitle>
          <AlertDescription>
            The provider ID in the URL is not valid.
          </AlertDescription>
        </Alert>
        <Button variant="outline" onClick={() => navigate('/settings/auth')}>
          <ArrowLeft className="mr-2 h-4 w-4" />
          Back to authentication
        </Button>
      </div>
    )
  }

  if (providersQuery.isPending) {
    return (
      <div className="space-y-4">
        <Skeleton className="h-8 w-64" />
        <Skeleton className="h-96 w-full" />
      </div>
    )
  }

  if (!provider) {
    // "Not found" is only provable from a list read that succeeded and lacks
    // this id. A failed or refused list read says nothing about the provider.
    return (
      <div className="space-y-4">
        {providersQuery.isError ? (
          <ReadFailure
            resource="SSO provider"
            error={providersQuery.error}
            onRetry={() => providersQuery.refetch()}
            retrying={providersQuery.isFetching}
          />
        ) : (
          <Alert variant="destructive">
            <AlertCircle className="h-4 w-4" />
            <AlertTitle>Provider not found</AlertTitle>
            <AlertDescription>
              The OIDC provider you requested does not exist or was deleted.
            </AlertDescription>
          </Alert>
        )}
        <Button variant="outline" onClick={() => navigate('/settings/auth')}>
          <ArrowLeft className="mr-2 h-4 w-4" />
          Back to authentication
        </Button>
      </div>
    )
  }

  return (
    <div className="space-y-6">
      {verificationDialog}
      <UnlinkUsersDialog
        unlinks={
          unlinkingSave?.providerId === provider.id
            ? unlinkingSave.unlinks
            : undefined
        }
        onCancel={() => setUnlinkingSave(null)}
        onAccept={acceptUnlink}
      />
      <div>
        <div className="flex items-start gap-3">
          <Button
            variant="ghost"
            size="icon"
            onClick={() => navigate('/settings/auth')}
            aria-label="Back to authentication"
          >
            <ArrowLeft className="h-4 w-4" />
          </Button>
          <PageHeader
            className="min-w-0 flex-1"
            title={provider.name}
            verdict={
              <>
                <Badge variant="outline">{provider.template}</Badge>
                {provider.managed_by_cloud && (
                  <Badge className="gap-1">
                    <Cloud className="h-3 w-3" aria-hidden="true" />
                    Managed by Temps Cloud
                  </Badge>
                )}
                {!provider.enabled && (
                  <Badge variant="secondary">Disabled</Badge>
                )}
              </>
            }
            description={provider.issuer_url}
          />
        </div>
      </div>

      {/* A failed refresh keeps the last-known settings on screen, but they
          may have changed: say so and offer Retry rather than present them
          as current. */}
      {providersQuery.isError && (
        <ReadFailure
          resource="SSO provider"
          error={providersQuery.error}
          cached
          onRetry={() => providersQuery.refetch()}
          retrying={providersQuery.isFetching}
        />
      )}

      {/* Keyed by provider: a save still in flight for the provider shown
          before must not move the next one's baseline when it finishes. */}
      <ProviderEditor
        key={provider.id}
        provider={provider}
        redirectUri={redirectUri}
        onSave={(body, onSaved) =>
          saveProvider({ path: { provider_id: provider.id }, body }, onSaved)
        }
        saving={updateProvider.isPending}
        onTest={() => {
          setTestResult(null)
          testProvider.mutate({ path: { provider_id: provider.id } })
        }}
        testing={testProvider.isPending}
        onDelete={() => setDeleteOpen(true)}
        deleting={deleteProvider.isPending}
        testResult={testResult}
      />

      <OidcRoleMappingsCard
        readOnly={provider.managed_by_cloud}
        providerId={provider.id}
        defaultRole={provider.default_role}
      />

      <UsersForProviderCard
        loading={usersQuery.isLoading}
        error={
          usersQuery.error
            ? problemMessage(usersQuery.error, 'Failed to load users')
            : null
        }
        users={usersQuery.data?.items ?? []}
        page={usersPage}
        total={usersQuery.data?.total ?? 0}
        onPageChange={setUsersPage}
      />

      <ConfirmDeleteDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        resourceType="SSO provider"
        resourceName={provider.name}
        consequences="Users that signed in through it will no longer be able to use SSO. Their Temps accounts stay intact and can fall back to password login."
        confirmLabel="Delete provider"
        isPending={deleteProvider.isPending}
        onConfirm={() =>
          deleteProvider.mutate({ path: { provider_id: provider.id } })
        }
      />
    </div>
  )
}

function ProviderEditor({
  provider,
  redirectUri,
  onSave,
  saving,
  onTest,
  testing,
  onDelete,
  deleting,
  testResult,
}: {
  provider: OidcProviderResponse
  redirectUri: string
  /** `onSaved` runs once the server has stored `body`. */
  onSave: (body: UpdateOidcProviderRequest, onSaved: () => void) => void
  saving: boolean
  onTest: () => void
  testing: boolean
  onDelete: () => void
  deleting: boolean
  testResult: OidcTestConnectionResponse | null
}) {
  const [form, setForm] = useState(() => providerToFormValues(provider))
  // The form as it was filled from the server, to tell what the
  // administrator changed from what another administrator may have saved.
  const [loaded, setLoaded] = useState(() => providerToFormValues(provider))
  const reload = () => {
    const values = providerToFormValues(provider)
    setForm(values)
    setLoaded(values)
  }

  const handleSubmit = () => {
    if (!isOidcEditFormValid(form)) {
      toast.error('Fill in name, issuer URL, and client ID')
      return
    }
    const saved = form
    // Once stored, what was saved is the new baseline: changing the policy
    // back afterwards is a change again.
    onSave(oidcProviderUpdate(form, loaded), () => setLoaded(saved))
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <KeyRound className="h-5 w-5" />
          Connection
        </CardTitle>
        <CardDescription>
          Update connection settings, then test before enabling on the login
          screen.
        </CardDescription>
      </CardHeader>
      <CardContent>
        <OidcProviderForm
          mode="edit"
          value={form}
          onChange={setForm}
          redirectUri={redirectUri}
          onCancel={reload}
          onSubmit={handleSubmit}
          submitting={saving}
          submitLabel="Save"
          disabled={provider.managed_by_cloud}
          footer={
            <div className="space-y-4">
              <div className="flex flex-wrap gap-2">
                <Button
                  type="button"
                  variant="outline"
                  onClick={onTest}
                  disabled={testing}
                >
                  {testing ? 'Testing…' : 'Test connection'}
                </Button>
                {provider.managed_by_cloud ? (
                  <Tooltip>
                    <TooltipTrigger asChild>
                      <span>
                        <Button type="button" variant="destructive" disabled>
                          <Trash2 className="mr-2 h-4 w-4" />
                          Delete provider
                        </Button>
                      </span>
                    </TooltipTrigger>
                    <TooltipContent>{MANAGED_BY_CLOUD_TOOLTIP}</TooltipContent>
                  </Tooltip>
                ) : (
                  <Button
                    type="button"
                    variant="destructive"
                    onClick={onDelete}
                    disabled={deleting}
                  >
                    <Trash2 className="mr-2 h-4 w-4" />
                    Delete provider
                  </Button>
                )}
              </div>
              {testResult && (
                <Alert variant={testResult.success ? 'default' : 'destructive'}>
                  <AlertTitle>
                    {testResult.success ? 'Connection OK' : 'Connection failed'}
                  </AlertTitle>
                  <AlertDescription>{testResult.message}</AlertDescription>
                </Alert>
              )}
            </div>
          }
        />
      </CardContent>
    </Card>
  )
}

/**
 * Asked before saving a provider that would sign in other people from now
 * on. `users` is undefined while there is nothing to ask.
 */
function UnlinkUsersDialog({
  unlinks,
  onCancel,
  onAccept,
}: {
  unlinks: UsersToUnlink | undefined
  onCancel: () => void
  onAccept: () => void
}) {
  // Kept while the dialog closes, so its text does not change on the way out.
  const [shown, setShown] = useState(unlinks)
  if (unlinks && unlinks !== shown) setShown(unlinks)
  const users = shown?.users ?? 0
  const heldAdmins = shown?.heldAdmins ?? 0
  return (
    <AlertDialog
      open={unlinks !== undefined}
      onOpenChange={(open) => {
        if (!open) onCancel()
      }}
    >
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>
            {users === 1 ? 'Unlink 1 user?' : `Unlink ${users} users?`}
          </AlertDialogTitle>
          <AlertDialogDescription asChild>
            <div className="space-y-2">
              <p>
                The provider would sign in other people after this change.
                Everyone linked to it is signed out, which can include you, and
                links again at their next sign-in. Pending role requests are
                withdrawn.
              </p>
              {heldAdmins > 0 && (
                <p className="font-medium text-foreground">
                  {heldAdmins === 1
                    ? '1 of them is an administrator'
                    : `${heldAdmins} of them are administrators`}
                  , and this provider confirms admin access. SSO is refused for
                  them until they sign in another way and allow the next link on
                  their Account page, or another administrator resets their SSO
                  link.
                </p>
              )}
            </div>
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>Cancel</AlertDialogCancel>
          <AlertDialogAction onClick={onAccept}>
            Save and unlink
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}

/** Users listed per page on a provider, newest first. */
const PROVIDER_USERS_PER_PAGE = 20

function UsersForProviderCard({
  loading,
  error,
  users,
  page,
  total,
  onPageChange,
}: {
  loading: boolean
  error: string | null
  users: OidcProviderUserResponse[]
  page: number
  total: number
  onPageChange: (page: number) => void
}) {
  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <UsersIcon className="h-5 w-5" />
          Users
        </CardTitle>
        <CardDescription>
          Temps accounts that have signed in through this provider. Newly
          provisioned users only appear after their first successful SSO login.
        </CardDescription>
      </CardHeader>
      <CardContent>
        {loading ? (
          <div className="space-y-2">
            {[0, 1, 2].map((idx) => (
              <Skeleton key={idx} className="h-12 w-full rounded-md" />
            ))}
          </div>
        ) : error ? (
          <Alert variant="destructive">
            <AlertCircle className="h-4 w-4" />
            <AlertTitle>Could not load users</AlertTitle>
            <AlertDescription>{error}</AlertDescription>
          </Alert>
        ) : users.length === 0 ? (
          <div className="rounded-lg border border-dashed p-8 text-center">
            <UsersIcon className="mx-auto mb-3 h-8 w-8 text-muted-foreground" />
            <p className="text-sm font-medium">No users yet</p>
            <p className="mt-1 text-sm text-muted-foreground">
              Users will show up here after they sign in for the first time.
            </p>
          </div>
        ) : (
          <>
            <ScrollRegion regionLabel="Users who signed in through this provider, scrollable">
              <table className="w-full min-w-[640px] text-sm">
                <thead>
                  <tr className="text-left text-xs uppercase text-muted-foreground">
                    <th className="px-2 py-2 font-medium">User</th>
                    <th className="px-2 py-2 font-medium">IdP subject</th>
                    <th className="hidden px-2 py-2 font-medium md:table-cell">
                      First seen
                    </th>
                    <th className="px-2 py-2 text-right font-medium">Status</th>
                  </tr>
                </thead>
                <tbody className="divide-y">
                  {users.map((user) => (
                    <tr key={user.id}>
                      <td className="px-2 py-2">
                        <Link
                          to={`/settings/users/${user.id}`}
                          className="hover:underline"
                        >
                          <div className="font-medium">{user.name}</div>
                          <div className="text-xs text-muted-foreground">
                            {user.email}
                          </div>
                        </Link>
                      </td>
                      <td className="px-2 py-2 font-mono text-xs text-muted-foreground">
                        {user.oidc_subject ?? '—'}
                      </td>
                      <td className="hidden px-2 py-2 text-xs text-muted-foreground md:table-cell">
                        {formatDate(user.created_at)}
                      </td>
                      <td className="px-2 py-2 text-right">
                        <div className="inline-flex items-center gap-1">
                          {user.mfa_enabled && (
                            <Badge variant="outline" className="gap-1">
                              <ShieldCheck className="h-3 w-3" />
                              MFA
                            </Badge>
                          )}
                          {!user.email_verified && (
                            <Badge variant="secondary">Unverified</Badge>
                          )}
                        </div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </ScrollRegion>
            {total > PROVIDER_USERS_PER_PAGE && (
              <ResponsivePagination
                page={page}
                pageSize={PROVIDER_USERS_PER_PAGE}
                total={total}
                totalPages={Math.ceil(total / PROVIDER_USERS_PER_PAGE)}
                onPageChange={onPageChange}
                ariaLabel="Provider user pagination"
              />
            )}
          </>
        )}
      </CardContent>
    </Card>
  )
}
