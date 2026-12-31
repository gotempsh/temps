// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  createNotificationEmailProviderMutation,
  createNotificationProviderMutation,
  createSlackProviderMutation,
  createWebhookProviderMutation,
  testNotificationProviderMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { NotificationProviderResponse } from '@/api/client/types.gen'
import { Button, Callout, Status, Wizard, useUrlState } from '@temps-sdk/ds'
import { Badge } from '@/components/ui/badge'

import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { ArrowLeft, ArrowRight, MoreHorizontal } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { useForm } from 'react-hook-form'
import { NotificationProviderIcon } from '@/components/monitoring/NotificationProviderIcon'
import { useNavigate } from 'react-router'
import { toast } from 'sonner'
import {
  providerTestFailureMessage,
  providerTestSucceeded,
  providerTestSuccessMessage,
} from '@/lib/notification-provider-test'
import { ProviderForm } from '@/components/monitoring/ProviderForm'
import { refreshProviderReads } from '@/components/monitoring/provider-queries'
import {
  canChangeProvider,
  EMAIL_PROVIDER_ADD_ADMIN_ONLY,
} from '@/components/monitoring/account-email'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { extractProblemDetails } from '@/utils/errorHandling'
import { providerAddedMessage } from '@/components/monitoring/notificationRouteUtils'
import {
  ProviderFormData,
  providerSchema,
  telegramConfigFromForm,
} from '@/components/monitoring/schemas'
import { returnNavigation, safeReturnTo } from '@/lib/safe-return-to'
import { cn } from '@/lib/utils'

type Step = 'provider-type' | 'configuration' | 'complete'
type ProviderType =
  'email' | 'slack' | 'webhook' | 'cloudflare' | 'telegram' | 'coming-soon'

interface ProviderOption {
  id: ProviderType
  name: string
  description: string
  icon: React.ReactNode
  available: boolean
}

const providerLabels: Partial<Record<ProviderType, string>> = {
  email: 'Email',
  slack: 'Slack',
  webhook: 'Webhook',
  cloudflare: 'Cloudflare Email',
  telegram: 'Telegram',
}

const providerOptions: ProviderOption[] = [
  {
    id: 'email',
    name: 'Email',
    description: 'Send notifications via SMTP email server',
    icon: <NotificationProviderIcon provider="email" className="size-6" />,
    available: true,
  },
  {
    id: 'slack',
    name: 'Slack',
    description: 'Send notifications to Slack channels via webhooks',
    icon: <NotificationProviderIcon provider="slack" className="size-6" />,
    available: true,
  },
  {
    id: 'webhook',
    name: 'Webhook',
    description:
      'Send JSON payloads to any HTTP endpoint for custom integrations',
    icon: <NotificationProviderIcon provider="webhook" className="size-6" />,
    available: true,
  },
  {
    id: 'cloudflare',
    name: 'Cloudflare Email',
    description:
      'Send notification emails through Cloudflare Email Sending (no SMTP required)',
    icon: <NotificationProviderIcon provider="cloudflare" className="size-6" />,
    available: true,
  },
  {
    id: 'telegram',
    name: 'Telegram',
    description:
      'Send notifications to a Telegram chat, group or channel through your bot',
    icon: <NotificationProviderIcon provider="telegram" className="size-6" />,
    available: true,
  },
  {
    id: 'coming-soon',
    name: 'More Coming Soon',
    description: 'Additional providers like Discord, Teams, and more',
    icon: <MoreHorizontal className="h-6 w-6" />,
    available: false,
  },
]

export function AddNotificationProvider() {
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const { setBreadcrumbs } = useBreadcrumbs()
  const { get, patch } = useUrlState<'step' | 'provider' | 'returnTo'>()
  // Set when a task (e.g. an alert rule form) sent the user here to add a
  // provider first; finishing or cancelling goes back to that task.
  const returnTo = safeReturnTo(get('returnTo'))
  // Email providers can carry password reset mail, so only an instance
  // administrator may add one; the server refuses anyone else.
  const isInstanceAdmin = useIsInstanceAdmin()
  const allowedFor = (option: ProviderOption) =>
    option.available &&
    canChangeProvider({ provider_type: option.id }, isInstanceAdmin)
  const requestedProvider = get('provider')
  const selectedProvider =
    providerOptions.find(
      (option) => allowedFor(option) && option.id === requestedProvider
    )?.id ?? null
  // A link straight to the email form, opened by someone who cannot use it,
  // lands on the picker with the reason instead.
  const refusedProvider =
    requestedProvider !== null &&
    selectedProvider === null &&
    providerOptions.some(
      (option) => option.available && option.id === requestedProvider
    )
  const [createdProvider, setCreatedProvider] =
    useState<NotificationProviderResponse | null>(null)
  const complete = createdProvider !== null
  const currentStep: Step = complete
    ? 'complete'
    : selectedProvider && get('step') === 'configuration'
      ? 'configuration'
      : 'provider-type'
  const setCurrentStep = (step: Exclude<Step, 'complete'>) => patch({ step })
  const onProviderCreated =
    (kind: string) => (provider: NotificationProviderResponse) => {
      setCreatedProvider(provider)
      toast.success(providerAddedMessage(kind, provider))
      void refreshProviderReads(queryClient)
    }

  const headingRef = useRef<HTMLHeadingElement>(null)
  useEffect(() => {
    headingRef.current?.focus()
  }, [currentStep])

  usePageTitle('Add notification provider')

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Notification providers', href: '/settings/notifications' },
      { label: 'Add provider' },
    ])
  }, [setBreadcrumbs])

  const form = useForm<ProviderFormData>({
    resolver: zodResolver(providerSchema),
    defaultValues: {
      name: '',
      provider_type: (selectedProvider ??
        'email') as ProviderFormData['provider_type'],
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

  useEffect(() => {
    if (selectedProvider && selectedProvider !== 'coming-soon') {
      form.setValue('provider_type', selectedProvider)
    }
  }, [selectedProvider, form])

  const createEmailMutation = useMutation({
    ...createNotificationEmailProviderMutation(),
    meta: {
      errorTitle: 'Failed to add email provider',
    },
    onSuccess: onProviderCreated('Email'),
  })

  const createSlackMutation = useMutation({
    ...createSlackProviderMutation(),
    meta: {
      errorTitle: 'Failed to add Slack provider',
    },
    onSuccess: onProviderCreated('Slack'),
  })

  const createWebhookMutation = useMutation({
    ...createWebhookProviderMutation(),
    meta: {
      errorTitle: 'Failed to add Webhook provider',
    },
    onSuccess: onProviderCreated('Webhook'),
  })

  // Cloudflare uses the generic notification-provider endpoint (provider_type
  // + opaque config) rather than a dedicated typed mutation.
  const createCloudflareMutation = useMutation({
    ...createNotificationProviderMutation(),
    meta: {
      errorTitle: 'Failed to add Cloudflare provider',
    },
    onSuccess: onProviderCreated('Cloudflare'),
  })

  // Telegram also uses the generic endpoint, which validates its config.
  const createTelegramMutation = useMutation({
    ...createNotificationProviderMutation(),
    meta: {
      errorTitle: 'Failed to add Telegram provider',
    },
    onSuccess: onProviderCreated('Telegram'),
  })

  const testMutation = useMutation({
    ...testNotificationProviderMutation(),
    // A failed test answers with an error status and the provider's reason,
    // which the result callout below shows in place. Replacing the global
    // error toast avoids a second, generic "An error occurred".
    onError: () => {},
  })
  const sendTest = () => {
    if (!createdProvider) return
    testMutation.mutate({ path: { id: createdProvider.id } })
  }
  const leave = (fallback: string) =>
    returnTo ? navigate(returnTo, returnNavigation()) : navigate(fallback)

  const handleProviderSelect = (provider: ProviderType) => {
    if (provider === 'coming-soon') return
    if (!canChangeProvider({ provider_type: provider }, isInstanceAdmin)) return
    form.setValue(
      'provider_type',
      provider as Exclude<ProviderType, 'coming-soon'>
    )
    createEmailMutation.reset()
    createSlackMutation.reset()
    createWebhookMutation.reset()
    createCloudflareMutation.reset()
    createTelegramMutation.reset()
    patch({ provider, step: 'configuration' })
  }

  const handleBack = () => {
    if (currentStep === 'configuration') {
      setCurrentStep('provider-type')
    }
  }

  const onSubmit = async (data: ProviderFormData) => {
    if (data.provider_type === 'slack') {
      await createSlackMutation.mutateAsync({
        body: {
          name: data.name,
          enabled: true,
          config: {
            webhook_url: data.config.webhook_url!,
            channel: data.config.channel ?? null,
          },
        },
      })
    } else if (data.provider_type === 'webhook') {
      await createWebhookMutation.mutateAsync({
        body: {
          name: data.name,
          config: {
            url: data.config.url!,
            method: data.config.method || 'POST',
            headers: (data.config.headers || {}) as Record<string, string>,
            timeout_secs: data.config.timeout_secs || 30,
          },
        },
      })
    } else if (data.provider_type === 'cloudflare') {
      await createCloudflareMutation.mutateAsync({
        body: {
          name: data.name,
          provider_type: 'cloudflare',
          enabled: true,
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
      await createTelegramMutation.mutateAsync({
        body: {
          name: data.name,
          provider_type: 'telegram',
          enabled: true,
          config: telegramConfigFromForm(data.config),
        },
      })
    } else {
      await createEmailMutation.mutateAsync({
        body: {
          name: data.name,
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
  }

  const isLoading =
    createEmailMutation.isPending ||
    createSlackMutation.isPending ||
    createWebhookMutation.isPending ||
    createCloudflareMutation.isPending ||
    createTelegramMutation.isPending

  const mutationError =
    createEmailMutation.error ??
    createSlackMutation.error ??
    createWebhookMutation.error ??
    createCloudflareMutation.error ??
    createTelegramMutation.error

  return (
    <Wizard
      fullWidth
      title="Add notification provider"
      description="Choose a delivery method and configure where Temps sends notifications. Providers apply to all projects on this instance."
      currentStep={currentStep}
      steps={[
        { id: 'provider-type', label: 'Choose provider' },
        { id: 'configuration', label: 'Configure' },
        { id: 'complete', label: 'Ready' },
      ]}
      footer={
        currentStep === 'configuration' ? (
          <>
            <Button variant="ghost" disabled={isLoading} onClick={handleBack}>
              <ArrowLeft className="size-4" /> Back
            </Button>
            <Button
              type="submit"
              form="add-notification-provider-form"
              busy={isLoading}
              busyLabel="Adding provider…"
            >
              Add provider
            </Button>
          </>
        ) : currentStep === 'complete' ? (
          <>
            <Button
              variant="outline"
              busy={testMutation.isPending}
              busyLabel="Sending test…"
              onClick={sendTest}
            >
              Send test notification
            </Button>
            <Button onClick={() => leave('/settings/notifications?tab=routes')}>
              {returnTo ? 'Return to your task' : 'View notification routes'}
            </Button>
          </>
        ) : (
          <Button
            variant="outline"
            onClick={() => leave('/settings/notifications')}
          >
            Cancel
          </Button>
        )
      }
    >
      {currentStep === 'provider-type' && (
        <div className="space-y-5">
          <h2
            ref={headingRef}
            tabIndex={-1}
            className="text-lg font-semibold outline-none"
          >
            How should notifications reach you?
          </h2>
          {refusedProvider && (
            <Callout tone="warning" title="Choose another provider">
              {EMAIL_PROVIDER_ADD_ADMIN_ONLY}.
            </Callout>
          )}
          <div className="grid gap-3 sm:grid-cols-2">
            {providerOptions.map((provider) => {
              const adminOnly = provider.available && !allowedFor(provider)
              return (
                <Button
                  key={provider.id}
                  variant="outline"
                  disabled={!allowedFor(provider)}
                  onClick={() => handleProviderSelect(provider.id)}
                  className={cn(
                    'h-auto justify-start gap-3 whitespace-normal p-4 text-left',
                    selectedProvider === provider.id && 'border-primary'
                  )}
                >
                  <span
                    aria-hidden="true"
                    className="flex size-10 shrink-0 items-center justify-center rounded-md border"
                  >
                    {provider.icon}
                  </span>
                  <span className="min-w-0 flex-1">
                    <span className="block font-medium">{provider.name}</span>
                    <span className="mt-1 block text-sm font-normal text-muted-foreground">
                      {provider.description}
                    </span>
                    {!provider.available && (
                      <Badge variant="secondary" className="mt-2">
                        Coming soon
                      </Badge>
                    )}
                    {adminOnly && (
                      <span className="mt-2 block text-sm font-normal text-muted-foreground">
                        {EMAIL_PROVIDER_ADD_ADMIN_ONLY}
                      </span>
                    )}
                  </span>
                  {allowedFor(provider) && (
                    <ArrowRight
                      aria-hidden="true"
                      className="size-4 shrink-0"
                    />
                  )}
                </Button>
              )
            })}
          </div>
        </div>
      )}
      {currentStep === 'configuration' && selectedProvider && (
        <div className="space-y-6">
          <h2
            ref={headingRef}
            tabIndex={-1}
            className="text-lg font-semibold outline-none"
          >
            Configure {providerLabels[selectedProvider]}
          </h2>
          {mutationError &&
            (extractProblemDetails(mutationError)?.status === 403 ? (
              <Callout tone="error" title="Requires an administrator">
                Your role cannot add this provider. Ask an instance
                administrator to add it.
              </Callout>
            ) : (
              <Callout tone="error" title="Could not add provider">
                Check the configuration and try again.{' '}
                {mutationError instanceof Error ? mutationError.message : ''}
              </Callout>
            ))}
          <ProviderForm
            form={form}
            onSubmit={async (data) => {
              if (isLoading) return
              try {
                await onSubmit(data)
              } catch {
                /* Mutation state renders the retryable error above. */
              }
            }}
            isLoading={isLoading}
            isEdit={false}
            formId="add-notification-provider-form"
            hideSubmit
            hideProviderType
          />
        </div>
      )}
      {currentStep === 'complete' && (
        <div className="space-y-4">
          <h2
            ref={headingRef}
            tabIndex={-1}
            className="text-lg font-semibold outline-none"
          >
            Provider added
          </h2>
          {createdProvider?.route_notice ? (
            <Callout
              tone="warning"
              title="This provider does not receive every notification"
            >
              {createdProvider.route_notice}. Send a test to confirm messages
              arrive.
            </Callout>
          ) : (
            <>
              <Status tone="ok" label="Ready to send notifications" />
              <p className="text-sm text-muted-foreground">
                A route that sends every notification to{' '}
                {createdProvider?.name ?? 'this provider'} was created. It
                applies to all projects. Send a test to confirm messages arrive
                before you rely on it.
              </p>
            </>
          )}
          <ProviderTestResult
            isSuccess={testMutation.isSuccess}
            result={testMutation.data}
            error={testMutation.error}
          />
        </div>
      )}
    </Wizard>
  )
}

function ProviderTestResult({
  isSuccess,
  result,
  error,
}: {
  isSuccess: boolean
  result: { success: boolean; message?: string | null } | undefined
  error: unknown
}) {
  if (isSuccess && providerTestSucceeded(result)) {
    return <Status tone="ok" label={providerTestSuccessMessage(result)} />
  }
  if ((isSuccess && result && !result.success) || error) {
    return (
      <Callout tone="error" title="Test notification failed">
        {providerTestFailureMessage(result, error)}
      </Callout>
    )
  }
  return null
}
