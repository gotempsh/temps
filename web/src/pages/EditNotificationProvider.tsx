// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect, useState } from 'react'
import { useParams, useNavigate } from 'react-router'
import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import { useForm } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { toast } from 'sonner'
import {
  providerTestFailureMessage,
  providerTestSucceeded,
  providerTestSuccessMessage,
} from '@/lib/notification-provider-test'
import {
  getNotificationProviderOptions,
  updateNotificationEmailProviderMutation,
  updateNotificationProviderMutation,
  updateSlackProviderMutation,
  updateWebhookProviderMutation,
  testNotificationProviderMutation as testProvider2Mutation,
  deleteNotificationProviderMutation as deleteProvider2Mutation,
} from '@/api/client/@tanstack/react-query.gen'
import { revealNotificationProviderConfig } from '@/api/client/sdk.gen'
import type { NotificationProviderResponse } from '@/api/client/types.gen'
import { ProviderForm } from '@/components/monitoring/ProviderForm'
import {
  ProviderFormData,
  providerUpdateSchema,
  telegramConfigFromForm,
} from '@/components/monitoring/schemas'
import { useLoadProviderIntoForm } from '@/components/monitoring/provider-form-values'
import { refreshProviderReads } from '@/components/monitoring/provider-queries'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { ArrowLeft, Trash2, TestTube, Loader2 } from 'lucide-react'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { PageHeader } from '@/components/layout/PageContainer'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import {
  canChangeProvider,
  EMAIL_PROVIDER_ADMIN_ONLY,
} from '@/components/monitoring/account-email'

export function EditNotificationProvider() {
  const { id } = useParams<{ id: string }>()
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const { setBreadcrumbs } = useBreadcrumbs()
  const [showDeleteDialog, setShowDeleteDialog] = useState(false)
  // Deleting any provider, and any change to an email provider, needs an
  // instance administrator.
  const isInstanceAdmin = useIsInstanceAdmin()

  usePageTitle('Edit notification provider')

  const providerId = parseInt(id || '0')

  // Fetch provider data
  const {
    data: provider,
    isLoading,
    error,
  } = useQuery({
    ...getNotificationProviderOptions({ path: { id: providerId } }),
    enabled: !!id,
  })

  useEffect(() => {
    if (provider) {
      setBreadcrumbs([
        { label: 'Settings', href: '/settings' },
        { label: 'Notification providers', href: '/settings/notifications' },
        { label: provider.name || 'Edit Provider' },
      ])
    }
  }, [setBreadcrumbs, provider])

  const form = useForm<ProviderFormData>({
    resolver: zodResolver(providerUpdateSchema),
    defaultValues: {
      name: '',
      provider_type: 'email',
      config: {
        // Slack config
        webhook_url: '',
        channel: '',
        // Email config
        smtp_host: '',
        smtp_port: 587,
        use_credentials: false,
        smtp_username: '',
        password: '',
        from_name: '',
        from_address: '',
        to_addresses: [], // Array of email addresses
        tls_mode: 'Starttls', // Default TLS mode
        starttls_required: false,
        accept_invalid_certs: false,
        // Webhook config
        url: '',
        method: 'POST',
        headers: {},
        timeout_secs: 30,
      },
    },
  })

  // Newer provider data refreshes untouched fields and keeps unsaved edits.
  useLoadProviderIntoForm(provider, form)

  // Update mutations
  const updateEmailMutation = useMutation({
    ...updateNotificationEmailProviderMutation(),
    meta: {
      errorTitle: 'Failed to update email provider',
    },
    onSuccess: () => {
      toast.success('Email provider updated successfully')
      void refreshProviderReads(queryClient, providerId)
      navigate('/settings/notifications')
    },
  })

  const updateSlackMutation = useMutation({
    ...updateSlackProviderMutation(),
    meta: {
      errorTitle: 'Failed to update Slack provider',
    },
    onSuccess: () => {
      toast.success('Slack provider updated successfully')
      void refreshProviderReads(queryClient, providerId)
      navigate('/settings/notifications')
    },
  })

  const updateWebhookMutation = useMutation({
    ...updateWebhookProviderMutation(),
    meta: {
      errorTitle: 'Failed to update Webhook provider',
    },
    onSuccess: () => {
      toast.success('Webhook provider updated successfully')
      void refreshProviderReads(queryClient, providerId)
      navigate('/settings/notifications')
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
      void refreshProviderReads(queryClient, providerId)
      navigate('/settings/notifications')
    },
  })

  const updateTelegramMutation = useMutation({
    ...updateNotificationProviderMutation(),
    meta: {
      errorTitle: 'Failed to update Telegram provider',
    },
    onSuccess: () => {
      toast.success('Telegram provider updated successfully')
      void refreshProviderReads(queryClient, providerId)
      navigate('/settings/notifications')
    },
  })

  const testMutation = useMutation({
    ...testProvider2Mutation(),
    // handleTest shows the failure with the provider's reason and a Retry
    // action; the global error toast would only add a generic duplicate.
    onError: () => {},
  })

  // Delete mutation
  const deleteMutation = useMutation({
    ...deleteProvider2Mutation(),
    meta: {
      errorTitle: 'Failed to delete provider',
    },
    onSuccess: () => {
      toast.success('Provider deleted successfully')
      void refreshProviderReads(queryClient, providerId)
      navigate('/settings/notifications')
    },
  })

  const handleSubmit = async (data: ProviderFormData) => {
    if (!provider) return

    const shouldSendCredentials = data.config.use_credentials

    if (data.provider_type === 'slack') {
      await updateSlackMutation.mutateAsync({
        path: { id: provider.id },
        body: {
          name: data.name,
          enabled: provider.enabled,
          config: {
            webhook_url: data.config.webhook_url!,
            channel: data.config.channel ?? null,
          },
        },
      })
    } else if (data.provider_type === 'webhook') {
      await updateWebhookMutation.mutateAsync({
        path: { id: provider.id },
        body: {
          name: data.name,
          enabled: provider.enabled,
          config: {
            url: data.config.url!,
            method: data.config.method || 'POST',
            headers: (data.config.headers as Record<string, string>) || {},
            timeout_secs: data.config.timeout_secs || 30,
          },
        },
      })
    } else if (data.provider_type === 'cloudflare') {
      await updateCloudflareMutation.mutateAsync({
        path: { id: provider.id },
        body: {
          name: data.name,
          enabled: provider.enabled,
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
        path: { id: provider.id },
        body: {
          name: data.name,
          enabled: provider.enabled,
          config: telegramConfigFromForm(data.config),
        },
      })
    } else {
      await updateEmailMutation.mutateAsync({
        path: { id: provider.id },
        body: {
          name: data.name,
          enabled: provider.enabled,
          config: {
            smtp_host: data.config.smtp_host!,
            smtp_port: data.config.smtp_port!,
            username: shouldSendCredentials
              ? data.config.smtp_username || ''
              : '',
            password: shouldSendCredentials ? data.config.password || '' : '',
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
  }

  const handleRevealCredential = async (field: string) => {
    const { data } = await revealNotificationProviderConfig({
      path: {
        id: provider!.id,
        field,
      },
      throwOnError: true,
    })
    return data.value
  }

  const handleTest = async () => {
    if (!provider) return

    const toastId = toast.loading('Sending test notification...')
    const retry = { label: 'Retry', onClick: () => void handleTest() }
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

  const handleDelete = () => {
    if (!provider) return
    deleteMutation.mutate({ path: { id: provider.id } })
  }

  if (isLoading) {
    return (
      <div className="flex items-center justify-center min-h-[400px]">
        <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
      </div>
    )
  }

  if (error || !provider) {
    return (
      <div className="space-y-6">
        <Alert variant="destructive">
          <AlertDescription>
            Failed to load provider. Please check the ID and try again.
          </AlertDescription>
        </Alert>
        <Button
          onClick={() => navigate('/settings/notifications')}
          variant="outline"
        >
          <ArrowLeft className="h-4 w-4 mr-2" />
          Back to providers
        </Button>
      </div>
    )
  }

  if (!canChangeProvider(provider, isInstanceAdmin)) {
    return (
      <ReadOnlyEmailProvider
        provider={provider}
        onBack={() => navigate('/settings/notifications')}
      />
    )
  }

  const isSubmitting =
    updateEmailMutation.isPending ||
    updateSlackMutation.isPending ||
    updateWebhookMutation.isPending ||
    updateCloudflareMutation.isPending ||
    updateTelegramMutation.isPending

  return (
    <div className="w-full min-w-0 space-y-6">
      <div className="flex items-start gap-4">
        <Button
          onClick={() => navigate('/settings/notifications')}
          variant="ghost"
          size="sm"
        >
          <ArrowLeft className="h-4 w-4 mr-2" />
          Back
        </Button>
        <PageHeader
          className="min-w-0 flex-1"
          title="Edit provider"
          description="Update your notification provider settings"
          actions={
            <>
              <Button
                onClick={handleTest}
                variant="outline"
                disabled={testMutation.isPending}
              >
                <TestTube className="h-4 w-4 mr-2" />
                Test
              </Button>
              {isInstanceAdmin && (
                <Button
                  onClick={() => setShowDeleteDialog(true)}
                  variant="destructive"
                  disabled={deleteMutation.isPending}
                >
                  <Trash2 className="h-4 w-4 mr-2" />
                  Delete
                </Button>
              )}
            </>
          }
        />
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Provider configuration</CardTitle>
          <CardDescription>
            Update the configuration for your {provider.provider_type}{' '}
            notification provider
          </CardDescription>
        </CardHeader>
        <CardContent>
          <ProviderForm
            form={form}
            onSubmit={handleSubmit}
            isEdit={true}
            isLoading={isSubmitting}
            revealScopeKey={`${provider.id}:${provider.updated_at}`}
            onRevealCredential={handleRevealCredential}
          />
        </CardContent>
      </Card>

      <ConfirmDeleteDialog
        open={showDeleteDialog}
        onOpenChange={setShowDeleteDialog}
        resourceType={`${provider.provider_type} notification provider`}
        resourceName={provider.name}
        confirmLabel="Delete provider"
        consequences="Notification preferences that deliver through it will stop sending."
        isPending={deleteMutation.isPending}
        onConfirm={handleDelete}
      />
    </div>
  )
}

/**
 * An email provider seen by someone who is not an instance administrator:
 * every change, test and delete would be refused, so the page shows what the
 * provider is and who can change it instead of a form that fails on save.
 */
function ReadOnlyEmailProvider({
  provider,
  onBack,
}: {
  provider: NotificationProviderResponse
  onBack: () => void
}) {
  const config = provider.config as { from_address?: unknown } | null
  const sender =
    typeof config?.from_address === 'string' ? config.from_address : null
  return (
    <div className="w-full min-w-0 space-y-6">
      <div className="flex items-start gap-4">
        <Button onClick={onBack} variant="ghost" size="sm">
          <ArrowLeft className="h-4 w-4 mr-2" />
          Back
        </Button>
        <PageHeader className="min-w-0 flex-1" title={provider.name} />
      </div>
      <Alert>
        <AlertDescription>{EMAIL_PROVIDER_ADMIN_ONLY}.</AlertDescription>
      </Alert>
      <Card>
        <CardContent className="pt-6">
          <dl className="grid grid-cols-1 gap-4 text-sm sm:grid-cols-3">
            <div>
              <dt className="text-muted-foreground">Sender</dt>
              <dd className="[overflow-wrap:anywhere]">
                {sender ?? 'Not set'}
              </dd>
            </div>
            <div>
              <dt className="text-muted-foreground">Status</dt>
              <dd>{provider.enabled ? 'Enabled' : 'Disabled'}</dd>
            </div>
            <div>
              <dt className="text-muted-foreground">Account emails</dt>
              <dd>{provider.use_for_account_email ? 'On' : 'Off'}</dd>
            </div>
          </dl>
        </CardContent>
      </Card>
    </div>
  )
}
