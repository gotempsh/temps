// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMemo } from 'react'
import { zodResolver } from '@hookform/resolvers/zod'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { useNavigate, useParams } from 'react-router'
import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Button } from '@/components/ui/button'
import { PageHeader } from '@/components/layout/PageContainer'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { Badge } from '@/components/ui/badge'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Separator } from '@/components/ui/separator'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import {
  ArrowLeft,
  Shield,
  Calendar,
  Clock,
  AlertCircle,
  Activity,
  Network,
} from 'lucide-react'
import { toast } from 'sonner'
import { format } from 'date-fns'
import { z } from 'zod'
import {
  updateApiKey,
  type ApiKeyResponse,
  type UpdateApiKeyRequest,
} from '@/api/client'
import {
  getApiKeyOptions,
  getApiKeyQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { usePageTitle } from '@/hooks/usePageTitle'
import { announceMutationFailure } from '@/lib/mutation-error-toast'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { isVerifiedNotFound } from '@/lib/read-failure'
import {
  invalidateApiKeyQueries,
  keyChangeWasSaved,
} from '@/lib/api-key-queries'
import { AGENT_KEY_ROLE } from '@/components/api-keys/api-key-display'
import {
  earliestExpiryDate,
  expiryDateInput,
  expiryForUpdate,
} from './api-key-expiry'
import {
  allowedNetworksField,
  networksForUpdate,
  networksText,
} from './api-key-networks'

function editSchema(hasStoredExpiry: boolean) {
  return z.object({
    name: z.string().trim().min(1, 'Name the key'),
    is_active: z.boolean(),
    // The server keeps the stored expiry when none is sent, so an emptied
    // date would report success and change nothing.
    expires_at: z
      .string()
      .refine(
        (date) => date !== '' || !hasStoredExpiry,
        'Pick a new date, or create a new key that never expires and revoke this one.'
      ),
    allowed_networks: allowedNetworksField,
  })
}
type EditValues = z.infer<ReturnType<typeof editSchema>>

function valuesOf(key: ApiKeyResponse): EditValues {
  return {
    name: key.name,
    is_active: key.is_active,
    expires_at: expiryDateInput(key.expires_at),
    allowed_networks: networksText(key.allowed_cidrs),
  }
}

/** The toast for a refused submit, by the first field at fault. */
const INVALID_TITLES = {
  name: 'The key needs a name',
  expires_at: 'The expiration date cannot be removed',
  allowed_networks: 'The allowed networks are not valid',
} as const

export default function ApiKeyEdit() {
  usePageTitle('Edit API key')
  const navigate = useNavigate()
  const { id } = useParams<{ id: string }>()
  const queryClient = useQueryClient()

  const apiKeyId = Number(id)
  const validId = Number.isInteger(apiKeyId) && apiKeyId > 0
  // Same query as the detail page. The generated options throw the server's
  // Problem Details on a non-2xx response instead of resolving `undefined`.
  const apiKeyQuery = useQuery({
    ...getApiKeyOptions({ path: { id: apiKeyId } }),
    enabled: validId,
  })
  const { data: apiKey, isLoading, error: apiKeyError } = apiKeyQuery

  const hasStoredExpiry = Boolean(apiKey?.expires_at)
  const schema = useMemo(() => editSchema(hasStoredExpiry), [hasStoredExpiry])
  const form = useForm<EditValues>({
    resolver: zodResolver(schema),
    mode: 'onChange',
    defaultValues: {
      name: '',
      is_active: true,
      expires_at: '',
      allowed_networks: '',
    },
    // Fills the form from the stored key, also one already in the cache on
    // the first render, and again when its settings change on the server.
    values: apiKey && valuesOf(apiKey),
  })
  const [isActive, expiresAt] = useWatch({
    control: form.control,
    name: ['is_active', 'expires_at'],
  })
  const networksError = form.formState.errors.allowed_networks?.message

  // Widening or clearing the allowed networks is a sensitive action: with MFA
  // on, the dialog verifies the user and then saves without a second submit.
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()

  const updateMutation = useMutation({
    mutationFn: (data: UpdateApiKeyRequest) =>
      updateApiKey({
        path: { id: parseInt(id!) },
        body: data,
        throwOnError: true,
      }),
    meta: {
      errorTitle: 'Failed to update API key',
    },
    onSuccess: () => {
      invalidateApiKeyQueries(queryClient)
      queryClient.invalidateQueries({
        queryKey: getApiKeyQueryKey({ path: { id: apiKeyId } }),
      })
      toast.success('API key updated successfully')
      navigate('/settings/keys')
    },
    // Replaces the app-wide failure toast, so any other failure is announced
    // here the same way.
    onError: (error, data, _result, context) => {
      if (handleSensitiveActionError(error, () => updateMutation.mutate(data)))
        return
      announceMutationFailure(
        error as { title?: string | null; detail?: string | null },
        context
      )
    },
    // An update saved before the agent proxy confirmed the cut stands: show
    // the stored key again. Any other failure saved nothing, and keeps the
    // edits on the form.
    onSettled: (_data, error) => {
      if (!keyChangeWasSaved(error)) return
      void invalidateApiKeyQueries(queryClient)
      void queryClient.invalidateQueries({
        queryKey: getApiKeyQueryKey({ path: { id: apiKeyId } }),
      })
    },
  })

  const handleSubmit = form.handleSubmit(
    (values) =>
      updateMutation.mutate({
        name: values.name,
        is_active: values.is_active,
        // An untouched date keeps the stored expiry, time of day included.
        expires_at: expiryForUpdate(values.expires_at, apiKey?.expires_at),
        // An untouched list is not sent, so the stored one stays; an emptied
        // one removes the restriction.
        allowed_cidrs: networksForUpdate(
          values.allowed_networks,
          apiKey?.allowed_cidrs
        ),
      }),
    (errors) => {
      for (const field of ['name', 'expires_at', 'allowed_networks'] as const) {
        const description = errors[field]?.message
        if (!description) continue
        toast.error(INVALID_TITLES[field], { description })
        return
      }
    }
  )

  if (isLoading) {
    return (
      <div className="w-full min-w-0 space-y-6">
        <div className="flex items-center gap-4">
          <Skeleton className="h-10 w-10" />
          <div className="space-y-2">
            <Skeleton className="h-8 w-48" />
            <Skeleton className="h-4 w-64" />
          </div>
        </div>
        <Card>
          <CardHeader>
            <Skeleton className="h-6 w-32" />
            <Skeleton className="h-4 w-48" />
          </CardHeader>
          <CardContent className="space-y-6">
            <Skeleton className="h-10 w-full" />
            <Skeleton className="h-10 w-full" />
            <Skeleton className="h-20 w-full" />
          </CardContent>
        </Card>
      </div>
    )
  }

  if (!apiKey && apiKeyError && !isVerifiedNotFound(apiKeyError)) {
    return (
      <div className="w-full min-w-0 space-y-4">
        <ReadFailure
          resource="API key"
          error={apiKeyError}
          onRetry={() => void apiKeyQuery.refetch()}
          retrying={apiKeyQuery.isFetching}
        />
        <Button variant="ghost" onClick={() => navigate('/settings/keys')}>
          <ArrowLeft className="mr-2 h-4 w-4" />
          Back to API keys
        </Button>
      </div>
    )
  }

  if (!apiKey) {
    return (
      <div className="w-full min-w-0 space-y-6">
        <Card>
          <CardContent className="py-12 text-center">
            <AlertCircle className="h-12 w-12 text-muted-foreground mx-auto mb-4" />
            <h3 className="text-lg font-medium">API key not found</h3>
            <p className="text-muted-foreground mt-2">
              The API key you&apos;re looking for doesn&apos;t exist or has been
              deleted.
            </p>
            <Button className="mt-4" onClick={() => navigate('/settings/keys')}>
              Back to API keys
            </Button>
          </CardContent>
        </Card>
      </div>
    )
  }

  const expiryChanged =
    expiresAt !== '' && expiresAt !== expiryDateInput(apiKey.expires_at)
  const isExpired =
    apiKey.expires_at && new Date(apiKey.expires_at) < new Date()

  return (
    <div className="w-full min-w-0 space-y-6">
      {/* Outside the form: the dialog's own submit must not reach it. */}
      {verificationDialog}
      <div className="flex items-start gap-4">
        <Button
          aria-label="Back"
          variant="ghost"
          size="icon"
          onClick={() => navigate('/settings/keys')}
        >
          <ArrowLeft className="h-4 w-4" />
        </Button>
        <PageHeader
          className="min-w-0 flex-1"
          title="Edit API key"
          description="Update settings for your API key"
        />
      </div>

      {/* Editing stale settings would save over changes made since, so a
          failed refresh is called out above the form. */}
      {apiKeyError && (
        <ReadFailure
          resource="API key"
          error={apiKeyError}
          cached
          onRetry={() => apiKeyQuery.refetch()}
          retrying={apiKeyQuery.isFetching}
        />
      )}

      <form onSubmit={handleSubmit} className="space-y-6">
        {/* Key Information Card */}
        <Card>
          <CardHeader>
            <CardTitle>Key information</CardTitle>
            <CardDescription>
              View and manage your API key details
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-6">
            {/* Read-only Information */}
            <div className="grid gap-4 p-4 bg-muted/50 rounded-lg">
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                <div>
                  <Label className="text-muted-foreground text-xs">
                    Key prefix
                  </Label>
                  <p className="font-mono text-sm mt-1">
                    {apiKey.key_prefix}...
                  </p>
                </div>
                <div>
                  <Label className="text-muted-foreground text-xs">
                    Created
                  </Label>
                  <p className="text-sm mt-1">
                    {format(new Date(apiKey.created_at), 'PPP')}
                  </p>
                </div>
                <div>
                  <Label className="text-muted-foreground text-xs">
                    Last used
                  </Label>
                  <p className="text-sm mt-1">
                    {apiKey.last_used_at
                      ? format(new Date(apiKey.last_used_at), 'PPP')
                      : 'Never'}
                  </p>
                </div>
                <div>
                  <Label className="text-muted-foreground text-xs">Role</Label>
                  <Badge variant="outline" className="mt-1">
                    {apiKey.role_type}
                  </Badge>
                </div>
              </div>
            </div>

            <Separator />

            {/* Editable Fields */}
            <div className="space-y-4">
              <div className="space-y-2">
                <Label htmlFor="name">Name</Label>
                <Input id="name" {...form.register('name')} required />
                <p className="text-sm text-muted-foreground">
                  A descriptive name to help you identify this key
                </p>
              </div>

              {/* Deactivating an agent key revokes it for good; it is
                  revoked from its vault, with a confirmation. */}
              {apiKey.role_type !== AGENT_KEY_ROLE && (
                <div className="flex items-center justify-between">
                  <div className="space-y-1">
                    <Label
                      htmlFor="is_active"
                      className="flex items-center gap-2"
                    >
                      <Activity className="h-4 w-4" />
                      Active status
                    </Label>
                    <p className="text-sm text-muted-foreground">
                      Disable this key to temporarily revoke access
                    </p>
                  </div>
                  <Controller
                    control={form.control}
                    name="is_active"
                    render={({ field }) => (
                      <Switch
                        id="is_active"
                        ref={field.ref}
                        checked={field.value}
                        onCheckedChange={field.onChange}
                        onBlur={field.onBlur}
                      />
                    )}
                  />
                </div>
              )}

              <div className="space-y-2">
                <Label htmlFor="expires_at" className="flex items-center gap-2">
                  <Calendar className="h-4 w-4" />
                  Expiration date
                </Label>
                <Input
                  id="expires_at"
                  type="date"
                  {...form.register('expires_at')}
                  // Only a newly picked date must be in the future: an
                  // already-expired key can still be renamed or deactivated.
                  min={expiryChanged ? earliestExpiryDate() : undefined}
                  required={hasStoredExpiry}
                  aria-describedby="expires_at_hint"
                />
                <p
                  id="expires_at_hint"
                  className="text-sm text-muted-foreground"
                >
                  {hasStoredExpiry
                    ? 'The key stops working on this date. Pick a new date to change it; an expiration date cannot be removed.'
                    : 'Leave empty for no expiration, or pick the date the key stops working.'}
                </p>
                {isExpired && (
                  <Alert variant="destructive">
                    <AlertCircle className="h-4 w-4" />
                    <AlertDescription>
                      This key has expired and can no longer be used.
                    </AlertDescription>
                  </Alert>
                )}
              </div>

              <div className="space-y-2">
                <Label
                  htmlFor="allowed_networks"
                  className="flex items-center gap-2"
                >
                  <Network className="h-4 w-4" />
                  Allowed networks
                </Label>
                <Textarea
                  id="allowed_networks"
                  rows={3}
                  placeholder={'203.0.113.0/24\n2001:db8::/32'}
                  {...form.register('allowed_networks')}
                  aria-invalid={networksError !== undefined}
                  aria-describedby="allowed_networks_hint"
                  className="font-mono text-sm"
                />
                <p
                  id="allowed_networks_hint"
                  role={networksError ? 'alert' : undefined}
                  className={
                    networksError
                      ? 'text-sm text-destructive'
                      : 'text-sm text-muted-foreground'
                  }
                >
                  {networksError ??
                    'IP addresses or CIDRs the key is accepted from, one per line. Leave empty to accept it from any address. Widening them may ask you to verify.'}
                </p>
              </div>
            </div>
          </CardContent>
        </Card>

        {/* Permissions Card */}
        {apiKey.permissions && apiKey.permissions.length > 0 && (
          <Card>
            <CardHeader>
              <CardTitle className="flex items-center gap-2">
                <Shield className="h-5 w-5" />
                Permissions
              </CardTitle>
              <CardDescription>
                Permissions cannot be changed after creation
              </CardDescription>
            </CardHeader>
            <CardContent>
              <div className="space-y-4">
                {apiKey.role_type !== 'custom' ? (
                  <div className="p-4 bg-muted/50 rounded-lg">
                    <p className="text-sm font-medium mb-2">
                      Role: {apiKey.role_type}
                    </p>
                    <p className="text-xs text-muted-foreground">
                      This key uses a predefined role with the following
                      permissions:
                    </p>
                  </div>
                ) : (
                  <div className="p-4 bg-muted/50 rounded-lg">
                    <p className="text-sm font-medium">Custom permissions</p>
                    <p className="text-xs text-muted-foreground">
                      This key has custom permissions configured
                    </p>
                  </div>
                )}

                <div className="flex flex-wrap gap-2">
                  {apiKey.permissions.map((permission) => (
                    <Badge key={permission} variant="secondary">
                      {permission}
                    </Badge>
                  ))}
                </div>

                <p className="text-sm text-muted-foreground">
                  Total: {apiKey.permissions.length} permission
                  {apiKey.permissions.length !== 1 ? 's' : ''}
                </p>
              </div>
            </CardContent>
          </Card>
        )}

        {/* Usage Statistics Card */}
        <Card>
          <CardHeader>
            <CardTitle className="flex items-center gap-2">
              <Clock className="h-5 w-5" />
              Usage information
            </CardTitle>
            <CardDescription>
              Track when and how this API key is being used
            </CardDescription>
          </CardHeader>
          <CardContent>
            <div className="grid gap-4">
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                <div className="space-y-1">
                  <Label className="text-muted-foreground text-xs">
                    Status
                  </Label>
                  <div>
                    {isActive ? (
                      <Badge variant="default">Active</Badge>
                    ) : (
                      <Badge variant="secondary">Inactive</Badge>
                    )}
                    {isExpired && (
                      <Badge variant="destructive" className="ml-2">
                        Expired
                      </Badge>
                    )}
                  </div>
                </div>
                <div className="space-y-1">
                  <Label className="text-muted-foreground text-xs">
                    Last activity
                  </Label>
                  <p className="text-sm">
                    {apiKey.last_used_at
                      ? `${format(new Date(apiKey.last_used_at), 'PPp')}`
                      : 'No activity recorded'}
                  </p>
                </div>
              </div>
            </div>
          </CardContent>
        </Card>

        {/* Action Buttons */}
        <div className="flex justify-between">
          <Button
            type="button"
            variant="outline"
            onClick={() => navigate('/settings/keys')}
          >
            Cancel
          </Button>
          <Button type="submit" disabled={updateMutation.isPending}>
            {updateMutation.isPending ? 'Saving...' : 'Save'}
          </Button>
        </div>
      </form>
    </div>
  )
}
