// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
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
} from 'lucide-react'
import { toast } from 'sonner'
import { format } from 'date-fns'
import { updateApiKey, type UpdateApiKeyRequest } from '@/api/client'
import {
  getApiKeyOptions,
  getApiKeyQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { usePageTitle } from '@/hooks/usePageTitle'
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

export default function ApiKeyEdit() {
  usePageTitle('Edit API key')
  const navigate = useNavigate()
  const { id } = useParams<{ id: string }>()
  const queryClient = useQueryClient()

  const [formData, setFormData] = useState({
    name: '',
    is_active: true,
    expires_at: '',
  })

  const apiKeyId = Number(id)
  const validId = Number.isInteger(apiKeyId) && apiKeyId > 0
  // Same query as the detail page. The generated options throw the server's
  // Problem Details on a non-2xx response instead of resolving `undefined`.
  const apiKeyQuery = useQuery({
    ...getApiKeyOptions({ path: { id: apiKeyId } }),
    enabled: validId,
  })
  const { data: apiKey, isLoading, error: apiKeyError } = apiKeyQuery

  const [loadedApiKey, setLoadedApiKey] = useState(apiKey)
  if (apiKey !== loadedApiKey) {
    setLoadedApiKey(apiKey)
    if (apiKey) {
      setFormData({
        name: apiKey.name,
        is_active: apiKey.is_active,
        expires_at: expiryDateInput(apiKey.expires_at),
      })
    }
  }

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

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault()
    // The server keeps the stored expiry when none is sent, so an emptied
    // date would report success and change nothing.
    if (formData.expires_at === '' && loadedApiKey?.expires_at) {
      toast.error('The expiration date cannot be removed', {
        description:
          'Pick a new date, or create a new key that never expires and revoke this one.',
      })
      return
    }
    const data: UpdateApiKeyRequest = {
      name: formData.name,
      is_active: formData.is_active,
      // An untouched date keeps the stored expiry, time of day included.
      expires_at: expiryForUpdate(
        formData.expires_at,
        loadedApiKey?.expires_at
      ),
    }
    updateMutation.mutate(data)
  }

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
    formData.expires_at !== '' &&
    formData.expires_at !== expiryDateInput(apiKey.expires_at)
  const isExpired =
    apiKey.expires_at && new Date(apiKey.expires_at) < new Date()
  const hasStoredExpiry = Boolean(apiKey.expires_at)

  return (
    <div className="w-full min-w-0 space-y-6">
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
                <Input
                  id="name"
                  value={formData.name}
                  onChange={(e) =>
                    setFormData({ ...formData, name: e.target.value })
                  }
                  required
                />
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
                  <Switch
                    id="is_active"
                    checked={formData.is_active}
                    onCheckedChange={(checked) =>
                      setFormData({ ...formData, is_active: checked })
                    }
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
                  value={formData.expires_at}
                  onChange={(e) =>
                    setFormData({ ...formData, expires_at: e.target.value })
                  }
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
                    {formData.is_active ? (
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
