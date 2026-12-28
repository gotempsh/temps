// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

'use client'

import {
  deleteNotificationProviderMutation as deleteProviderSafelyMutation,
  getAccountEmailSetupOptions,
  testNotificationProviderMutation as testProviderMutation,
  updateNotificationEmailProviderMutation,
  updateNotificationProviderMutation,
  updateSlackProviderMutation,
  updateWebhookProviderMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { revealNotificationProviderConfig } from '@/api/client/sdk.gen'
import type {
  AccountEmailSetupResponse,
  NotificationProviderResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { CreateActionButton } from '@/components/ui/create-action-button'
import { fmtDateTime, fmtRelativeTime } from '@temps-sdk/ds'
import {
  Dialog,
  DialogContent,
  DialogDescription,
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
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { AdminOnlyNote } from '@/components/ui/admin-only-note'
import { EmptyState } from '@/components/ui/empty-state'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { useCurrentUserRole } from '@/hooks/useCurrentUserRole'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { isForbiddenRead } from '@/lib/read-failure'
import { Switch } from '@/components/ui/switch'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Bell, EllipsisVertical, MailWarning } from 'lucide-react'
import { useNavigate } from 'react-router'
import { withReturnTo } from '@/lib/safe-return-to'
import { useMemo, useState } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import {
  providerTestFailureMessage,
  providerTestSucceeded,
  providerTestSuccessMessage,
} from '@/lib/notification-provider-test'
import { ProviderForm } from './ProviderForm'
import { NotificationProviderIcon } from './NotificationProviderIcon'
import {
  allNotificationProvidersOptions,
  refreshProviderReads,
} from './provider-queries'
import {
  accountEmailNoticeState,
  accountEmailToggleMessage,
  canCarryAccountEmail,
  canChangeProvider,
  EMAIL_PROVIDER_ADMIN_ONLY,
  isMarkedButDisabled,
  markedButDisabledMessage,
} from './account-email'
import {
  ProviderFormData,
  providerUpdateSchema,
  telegramConfigFromForm,
} from './schemas'

interface ExtendedNotificationProvider extends NotificationProviderResponse {
  provider_type: 'email' | 'slack' | 'webhook' | 'cloudflare' | 'telegram'
  config: {
    // Slack config
    webhook_url?: string
    channel?: string
    slack_username?: string

    // Email config
    smtp_host?: string
    smtp_port?: number
    username?: string
    password?: string
    from_address?: string
    from_name?: string
    to_addresses?: string[]

    // Webhook config
    url?: string
    method?: 'POST' | 'PUT' | 'PATCH'
    headers?: Record<string, string>
    timeout_secs?: number

    // Cloudflare config
    account_id?: string
    api_token?: string

    // Telegram config
    bot_token?: string
    chat_id?: string
    message_thread_id?: number | null
  }
}

/** Where a Telegram provider posts, as shown in the providers list. */
function telegramDestination(
  config: ExtendedNotificationProvider['config'] | undefined
): string {
  if (!config?.chat_id) return 'No chat configured'
  return config.message_thread_id
    ? `Chat ${config.chat_id}, topic ${config.message_thread_id}`
    : `Chat ${config.chat_id}`
}

interface ProvidersManagementProps {
  /** Forwarded to the add-provider wizard so it returns to the task. */
  returnTo?: string | null
}

export function ProvidersManagement({
  returnTo = null,
}: ProvidersManagementProps = {}) {
  const navigate = useNavigate()
  const addProviderHref = withReturnTo('/settings/notifications/new', returnTo)
  const [editingProvider, setEditingProvider] =
    useState<ExtendedNotificationProvider | null>(null)
  const [isEditDialogOpen, setIsEditDialogOpen] = useState(false)

  const {
    data: providers,
    isLoading,
    error: providersError,
    isFetching,
    refetch,
  } = useQuery(allNotificationProvidersOptions())
  // Whether account emails are sent is read from every provider by the
  // server, not from the rows on screen.
  const accountEmailSetup = useQuery(getAccountEmailSetupOptions())
  const queryClient = useQueryClient()
  // A change to a provider can change whether account emails are sent, which
  // the app-wide setup banner and the sign-in pages read from the email status.
  const refreshProviders = () => {
    void refreshProviderReads(queryClient)
  }
  // Keep a saved change on screen even if the refetch that follows fails:
  // a switch showing the old value would send the same change again.
  //
  // Only the field the request changed is written. The two switches of a row
  // save independently, so a reply can arrive after a newer save of the other
  // switch, and its copy of that field is older than what is on screen.
  // Returns the row as it now stands, or the reply when the row is not cached.
  const storeSavedField = <F extends 'enabled' | 'use_for_account_email'>(
    saved: NotificationProviderResponse,
    field: F
  ): NotificationProviderResponse => {
    const queryKey = allNotificationProvidersOptions().queryKey
    queryClient.setQueryData<NotificationProviderResponse[]>(queryKey, (rows) =>
      rows?.map((row) =>
        row.id === saved.id ? { ...row, [field]: saved[field] } : row
      )
    )
    return (
      queryClient
        .getQueryData<NotificationProviderResponse[]>(queryKey)
        ?.find((row) => row.id === saved.id) ?? saved
    )
  }
  // Creating a provider is offered to administrators only; for anyone else it
  // would just lead to a refusal.
  const canManageProviders = useIsInstanceAdmin()
  const currentRole = useCurrentUserRole()

  const updateEmailMutation = useMutation({
    ...updateNotificationEmailProviderMutation(),
    meta: {
      errorTitle: 'Failed to update email provider',
    },
    onSuccess: () => {
      toast.success('Email provider updated successfully')
      setIsEditDialogOpen(false)
      setEditingProvider(null)
      refreshProviders()
    },
  })

  const updateSlackMutation = useMutation({
    ...updateSlackProviderMutation(),
    meta: {
      errorTitle: 'Failed to update Slack provider',
    },
    onSuccess: () => {
      toast.success('Slack provider updated successfully')
      setIsEditDialogOpen(false)
      setEditingProvider(null)
      refreshProviders()
    },
  })

  const updateWebhookMutation = useMutation({
    ...updateWebhookProviderMutation(),
    meta: {
      errorTitle: 'Failed to update Webhook provider',
    },
    onSuccess: () => {
      toast.success('Webhook provider updated successfully')
      setIsEditDialogOpen(false)
      setEditingProvider(null)
      refreshProviders()
    },
  })

  // Cloudflare uses the generic notification-provider endpoint (provider_type
  // + opaque config) rather than a dedicated typed mutation.
  const updateCloudflareMutation = useMutation({
    ...updateNotificationProviderMutation(),
    meta: {
      errorTitle: 'Failed to update Cloudflare provider',
    },
    onSuccess: () => {
      toast.success('Cloudflare provider updated successfully')
      setIsEditDialogOpen(false)
      setEditingProvider(null)
      refreshProviders()
    },
  })

  const updateTelegramMutation = useMutation({
    ...updateNotificationProviderMutation(),
    meta: {
      errorTitle: 'Failed to update Telegram provider',
    },
    onSuccess: () => {
      toast.success('Telegram provider updated successfully')
      setIsEditDialogOpen(false)
      setEditingProvider(null)
      refreshProviders()
    },
  })

  const toggleEnabledMutation = useMutation({
    ...updateNotificationProviderMutation(),
    meta: {
      errorTitle: 'Failed to update provider status',
    },
    onSuccess: (provider) => {
      toast.success('Provider status updated successfully')
      storeSavedField(provider, 'enabled')
      refreshProviders()
    },
  })

  const accountEmailMutation = useMutation({
    ...updateNotificationProviderMutation(),
    meta: {
      errorTitle: 'Failed to change the account email provider',
    },
    onSuccess: (provider) => {
      // Advice from the row as it now stands: the reply's `enabled` may be
      // older than an enable saved meanwhile.
      const row = storeSavedField(provider, 'use_for_account_email')
      const { tone, message } = accountEmailToggleMessage(row)
      if (tone === 'warning') toast.warning(message)
      else toast.success(message)
      refreshProviders()
    },
  })

  const deleteMutation = useMutation({
    ...deleteProviderSafelyMutation(),
    meta: {
      errorTitle: 'Failed to delete provider',
    },
    onSuccess: () => {
      toast.success('Provider deleted successfully')
      refreshProviders()
    },
  })

  const testMutation = useMutation({
    ...testProviderMutation(),
    // handleTest shows the failure with the provider's reason and a Retry
    // action; the global error toast would only add a generic duplicate.
    onError: () => {},
  })

  const editForm = useForm<ProviderFormData>({
    resolver: zodResolver(providerUpdateSchema),
    defaultValues: {
      name: '',
      provider_type: 'email',
      config: {},
    },
  })

  const onEditSubmit = async (data: ProviderFormData) => {
    if (!editingProvider) return

    try {
      if (data.provider_type === 'slack') {
        await updateSlackMutation.mutateAsync({
          path: { id: editingProvider.id },
          body: {
            name: data.name,
            enabled: editingProvider.enabled,
            config: {
              webhook_url: data.config.webhook_url!,
              channel: data.config.channel ?? null,
            },
          },
        })
      } else if (data.provider_type === 'webhook') {
        await updateWebhookMutation.mutateAsync({
          path: { id: editingProvider.id },
          body: {
            name: data.name,
            enabled: editingProvider.enabled,
            config: {
              url: data.config.url!,
              method: data.config.method || 'POST',
              headers: (data.config.headers || {}) as Record<string, string>,
              timeout_secs: data.config.timeout_secs || 30,
            },
          },
        })
      } else if (data.provider_type === 'cloudflare') {
        await updateCloudflareMutation.mutateAsync({
          path: { id: editingProvider.id },
          body: {
            name: data.name,
            enabled: editingProvider.enabled,
            config: {
              account_id: data.config.account_id!,
              api_token: data.config.api_token!,
              from_address: data.config.from_address!,
              from_name: data.config.from_name || undefined,
              to_addresses: data.config.to_addresses!,
            },
          },
        })
      } else if (data.provider_type === 'telegram') {
        await updateTelegramMutation.mutateAsync({
          path: { id: editingProvider.id },
          body: {
            name: data.name,
            enabled: editingProvider.enabled,
            config: telegramConfigFromForm(data.config),
          },
        })
      } else {
        await updateEmailMutation.mutateAsync({
          path: { id: editingProvider.id },
          body: {
            name: data.name,
            enabled: editingProvider.enabled,
            config: {
              smtp_host: data.config.smtp_host!,
              smtp_port: data.config.smtp_port!,
              username: data.config.use_credentials
                ? data.config.smtp_username || ''
                : '',
              password: data.config.use_credentials
                ? data.config.password || ''
                : '',
              from_address: data.config.from_address!,
              to_addresses: data.config.to_addresses!,
              from_name: data.config.from_name || undefined,
              tls_mode: data.config.tls_mode || undefined,
              starttls_required: data.config.starttls_required,
              accept_invalid_certs: data.config.accept_invalid_certs,
            },
          },
        })
      }
    } catch {
      // The mutation's error handler already shows the failure toast; the
      // rejection must not escape react-hook-form's submit handler as an
      // unhandled promise rejection.
    }
  }

  const handleRevealCredential = async (field: string) => {
    if (!editingProvider) {
      throw new Error('No notification provider is selected')
    }

    const { data } = await revealNotificationProviderConfig({
      path: {
        id: editingProvider.id,
        field,
      },
      throwOnError: true,
    })
    return data.value
  }

  const [providerToDelete, setProviderToDelete] =
    useState<ExtendedNotificationProvider | null>(null)

  // `mutate`, not `mutateAsync`: a failed delete is reported by the mutation's
  // error handler and must not also surface as an unhandled rejection.
  const handleConfirmDelete = () => {
    if (!providerToDelete) return
    deleteMutation.mutate({ path: { id: providerToDelete.id } })
    setProviderToDelete(null)
  }

  const handleTest = async (provider: ExtendedNotificationProvider) => {
    const toastId = toast.loading('Sending test notification...')
    const retry = { label: 'Retry', onClick: () => void handleTest(provider) }
    try {
      const result = await testMutation.mutateAsync({
        path: { id: provider.id },
      })
      if (providerTestSucceeded(result)) {
        toast.success(providerTestSuccessMessage(result), { id: toastId })
      } else {
        toast.error('Test notification failed', {
          id: toastId,
          description: providerTestFailureMessage(result),
          action: retry,
        })
      }
    } catch (error) {
      toast.error('Test notification failed', {
        id: toastId,
        description: providerTestFailureMessage(undefined, error),
        action: retry,
      })
    }
  }

  const handleEdit = (provider: ExtendedNotificationProvider) => {
    navigate(`/settings/notifications/${provider.id}`)
  }

  const handleToggleEnabled = (provider: ExtendedNotificationProvider) => {
    toggleEnabledMutation.mutate({
      path: { id: provider.id },
      body: {
        name: provider.name,
        enabled: !provider.enabled,
      },
    })
  }

  const handleToggleAccountEmail = (provider: ExtendedNotificationProvider) => {
    accountEmailMutation.mutate({
      path: { id: provider.id },
      body: { use_for_account_email: !provider.use_for_account_email },
    })
  }

  const hasProviders = useMemo(
    () => providers && providers.length > 0,
    [providers]
  )
  const watchedProviderType = useWatch({
    control: editForm.control,
    name: 'provider_type',
  })
  const isLoadingProviderType = useMemo(
    () =>
      watchedProviderType === 'email'
        ? updateEmailMutation.isPending
        : watchedProviderType === 'slack'
          ? updateSlackMutation.isPending
          : watchedProviderType === 'cloudflare'
            ? updateCloudflareMutation.isPending
            : watchedProviderType === 'telegram'
              ? updateTelegramMutation.isPending
              : updateWebhookMutation.isPending,
    [
      watchedProviderType,
      updateEmailMutation.isPending,
      updateSlackMutation.isPending,
      updateCloudflareMutation.isPending,
      updateTelegramMutation.isPending,
      updateWebhookMutation.isPending,
    ]
  )
  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between gap-4">
        <p className="text-sm text-muted-foreground">
          Providers apply to all projects. A route decides which alerts reach
          each one.
        </p>
        {/* Only one of this and the empty-state button is ever mounted, so
            the `N` shortcut is registered exactly once either way. */}
        {hasProviders && canManageProviders && (
          <CreateActionButton
            onClick={() => navigate(addProviderHref)}
            label="Add provider"
          />
        )}
      </div>

      {!canManageProviders && (
        <AdminOnlyNote action="add or change providers" role={currentRole} />
      )}

      <AccountEmailNotice
        setup={accountEmailSetup.data}
        error={accountEmailSetup.error}
        onRetry={() => void accountEmailSetup.refetch()}
        retrying={accountEmailSetup.isFetching}
        canManage={canManageProviders}
      />

      {providersError && hasProviders && (
        // The list on screen is the last one read; say so and offer a retry
        // instead of passing it off as current.
        <ReadFailure
          resource="Notification providers"
          error={providersError}
          cached
          onRetry={
            isForbiddenRead(providersError) ? undefined : () => void refetch()
          }
          retrying={isFetching}
        />
      )}

      {providersError && !hasProviders ? (
        // A failed or refused read is not an empty list: it must not claim no
        // provider exists and invite the user to add one.
        <ReadFailure
          resource="Notification providers"
          error={providersError}
          onRetry={
            isForbiddenRead(providersError) ? undefined : () => void refetch()
          }
          retrying={isFetching}
        />
      ) : isLoading ? (
        <div
          role="status"
          aria-label="Loading notification providers"
          className="space-y-3 rounded-lg border p-4"
        >
          {Array.from({ length: 3 }, (_, index) => (
            <Skeleton key={index} className="h-12 w-full" />
          ))}
        </div>
      ) : !hasProviders ? (
        <EmptyState
          size="compact"
          icon={Bell}
          title="No notification providers configured"
          description="Add your first notification provider to start receiving alerts about your deployments and infrastructure."
          action={
            canManageProviders ? (
              <CreateActionButton
                onClick={() => navigate(addProviderHref)}
                label="Add provider"
              />
            ) : undefined
          }
        />
      ) : (
        <ul
          aria-label="Notification providers"
          className="divide-y rounded-lg border"
        >
          {providers?.map((provider) => {
            const typedProvider = provider as ExtendedNotificationProvider
            const config = typedProvider.config
            const destination =
              provider.provider_type === 'email' ||
              provider.provider_type === 'cloudflare'
                ? config?.from_address
                  ? `From ${config.from_address}`
                  : 'No sender address configured'
                : provider.provider_type === 'telegram'
                  ? telegramDestination(config)
                  : provider.provider_type === 'slack'
                    ? config?.channel && config.channel !== '***'
                      ? config.channel
                      : config?.webhook_url
                        ? 'Webhook configured'
                        : 'No webhook configured'
                    : config?.url
                      ? 'Webhook configured'
                      : 'No webhook configured'
            const canChange = canChangeProvider(provider, canManageProviders)
            return (
              <li
                key={provider.id}
                className="flex flex-wrap items-start gap-4 p-4 sm:items-center sm:p-5"
              >
                <span className="flex size-9 shrink-0 items-center justify-center rounded-md bg-muted">
                  <NotificationProviderIcon provider={provider.provider_type} />
                </span>
                <div className="min-w-0 flex-1 basis-48 space-y-1">
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                    <h3 className="text-sm font-medium">{provider.name}</h3>
                    <span className="text-xs text-muted-foreground capitalize">
                      {provider.provider_type}
                    </span>
                  </div>
                  <p className="break-words text-sm text-muted-foreground">
                    {destination}
                  </p>
                  {!canChange && (
                    <p className="text-xs text-muted-foreground">
                      {EMAIL_PROVIDER_ADMIN_ONLY}
                    </p>
                  )}
                  {isMarkedButDisabled(provider) && (
                    <p className="text-xs text-warning-strong">
                      {markedButDisabledMessage(provider.name)}
                    </p>
                  )}
                  <p className="text-xs text-muted-foreground">
                    {Array.isArray(config?.to_addresses) &&
                      config.to_addresses.length > 0 && (
                        <span>
                          {config.to_addresses.length}{' '}
                          {config.to_addresses.length === 1
                            ? 'recipient'
                            : 'recipients'}{' '}
                          ·{' '}
                        </span>
                      )}
                    Updated{' '}
                    <time
                      dateTime={new Date(provider.updated_at).toISOString()}
                      title={fmtDateTime(provider.updated_at)}
                    >
                      {fmtRelativeTime(provider.updated_at)}
                    </time>
                  </p>
                </div>
                <div className="flex shrink-0 flex-wrap items-center gap-3">
                  {canCarryAccountEmail(provider) && (
                    <label className="flex items-center gap-2 text-xs text-muted-foreground">
                      Account emails
                      <Switch
                        aria-label={`Use ${provider.name} for account emails`}
                        title={
                          canManageProviders
                            ? 'Send password reset and email verification through this provider'
                            : EMAIL_PROVIDER_ADMIN_ONLY
                        }
                        checked={provider.use_for_account_email}
                        onCheckedChange={() =>
                          handleToggleAccountEmail(typedProvider)
                        }
                        disabled={
                          !canManageProviders || accountEmailMutation.isPending
                        }
                      />
                    </label>
                  )}
                  <span className="text-xs text-muted-foreground">
                    {provider.enabled ? 'Enabled' : 'Disabled'}
                  </span>
                  <Switch
                    aria-label={`Enable ${provider.name}`}
                    checked={provider.enabled}
                    onCheckedChange={() => handleToggleEnabled(typedProvider)}
                    disabled={!canChange || toggleEnabledMutation.isPending}
                    title={canChange ? undefined : EMAIL_PROVIDER_ADMIN_ONLY}
                    className="data-[state=checked]:bg-primary"
                  />
                  {/* Every action on an email provider is refused for a
                      member, so there is no menu to offer. */}
                  {canChange && (
                    <DropdownMenu>
                      <DropdownMenuTrigger asChild>
                        <Button
                          variant="ghost"
                          size="icon"
                          className="h-8 w-8"
                          aria-label={`Actions for ${provider.name}`}
                        >
                          <EllipsisVertical className="h-4 w-4" />
                        </Button>
                      </DropdownMenuTrigger>
                      <DropdownMenuContent align="end">
                        <DropdownMenuItem
                          onClick={() => handleEdit(typedProvider)}
                        >
                          Edit
                        </DropdownMenuItem>
                        <DropdownMenuItem
                          onClick={() => handleTest(typedProvider)}
                        >
                          Test
                        </DropdownMenuItem>
                        {/* Deleting a provider needs an administrator,
                          whatever its type. */}
                        {canManageProviders && (
                          <>
                            <DropdownMenuSeparator />
                            <DropdownMenuItem
                              className="text-destructive"
                              onClick={() => setProviderToDelete(typedProvider)}
                            >
                              Delete
                            </DropdownMenuItem>
                          </>
                        )}
                      </DropdownMenuContent>
                    </DropdownMenu>
                  )}
                </div>
              </li>
            )
          })}
        </ul>
      )}

      <Dialog open={isEditDialogOpen} onOpenChange={setIsEditDialogOpen}>
        <DialogContent className="max-w-2xl max-h-[90vh] flex flex-col">
          <DialogHeader>
            <DialogTitle>Edit provider</DialogTitle>
            <DialogDescription>
              Update your notification provider settings.
            </DialogDescription>
          </DialogHeader>
          <div className="flex-1 overflow-y-auto">
            <ProviderForm
              form={editForm}
              onSubmit={onEditSubmit}
              isEdit
              isLoading={isLoadingProviderType}
              revealScopeKey={`${editingProvider?.id}:${editingProvider?.updated_at}`}
              onRevealCredential={handleRevealCredential}
            />
          </div>
        </DialogContent>
      </Dialog>

      <ConfirmDeleteDialog
        open={providerToDelete !== null}
        onOpenChange={(open) => {
          if (!open) setProviderToDelete(null)
        }}
        resourceType="notification provider"
        resourceName={providerToDelete?.name ?? ''}
        consequences="Notification routes that use it will stop delivering to it."
        onConfirm={handleConfirmDelete}
      />
    </div>
  )
}

interface AccountEmailNoticeProps {
  /** The server's account email setup; undefined while it loads. */
  setup: AccountEmailSetupResponse | undefined
  error: unknown
  onRetry: () => void
  retrying: boolean
  canManage: boolean
}

/**
 * Says that password reset and email verification are not sent, and the one
 * step that fixes it: add an email provider, mark one, or enable the marked
 * one.
 */
function AccountEmailNotice({
  setup,
  error,
  onRetry,
  retrying,
  canManage,
}: AccountEmailNoticeProps) {
  if (error) {
    // Unknown is not "not configured": say the check failed and offer it
    // again instead of asking for a provider that may already be set.
    return (
      <ReadFailure
        resource="Account email setup"
        error={error}
        onRetry={isForbiddenRead(error) ? undefined : onRetry}
        retrying={retrying}
      />
    )
  }
  if (!setup) return null
  const state = accountEmailNoticeState(setup)
  if (state.kind === 'configured') return null
  if (state.kind === 'marked-disabled') {
    return (
      <Alert variant={canManage ? 'warning' : 'default'}>
        <MailWarning className="h-4 w-4" />
        <AlertTitle>The account email provider is disabled</AlertTitle>
        <AlertDescription>
          {canManage
            ? markedButDisabledMessage(state.providerName)
            : `Password reset and email verification are not sent. An administrator must enable ${state.providerName}.`}
        </AlertDescription>
      </Alert>
    )
  }
  const fix =
    state.kind === 'no-email-provider'
      ? 'Add an email provider and turn on Account emails for it.'
      : 'Turn on Account emails for an enabled email provider below. Choose only a mail server you trust: it receives every password reset link.'
  return (
    <Alert variant={canManage ? 'warning' : 'default'}>
      <MailWarning className="h-4 w-4" />
      <AlertTitle>No provider is set for account emails</AlertTitle>
      <AlertDescription>
        Password reset and email verification are not sent.{' '}
        {canManage ? fix : 'An administrator must choose the provider.'}
      </AlertDescription>
    </Alert>
  )
}
