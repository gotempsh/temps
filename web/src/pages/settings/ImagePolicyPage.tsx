// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useEffect } from 'react'
import { toast } from 'sonner'
import { Callout, PageHeader, SettingsGroup } from '@temps-sdk/ds'
import {
  getServerImagePolicyOptions,
  getServerImagePolicyQueryKey,
  updateServerImagePolicyMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { SettingToggleRow } from '@/components/settings/SettingToggleRow'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { usePageTitle } from '@/hooks/usePageTitle'
import { getErrorMessage } from '@/utils/errorHandling'

/** Which images every project on this server may deploy. */
export function ImagePolicyPage() {
  const { setBreadcrumbs } = useBreadcrumbs()
  const queryClient = useQueryClient()
  const isAdmin = useIsInstanceAdmin()
  const policy = useQuery({
    ...getServerImagePolicyOptions({}),
    meta: { errorTitle: 'Could not load the image policy' },
  })

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Image policy' },
    ])
  }, [setBreadcrumbs])
  usePageTitle('Image policy')

  const save = useMutation({
    ...updateServerImagePolicyMutation(),
    onSuccess: (saved) => {
      queryClient.setQueryData(getServerImagePolicyQueryKey({}), saved)
      toast.success(
        saved.require_digest ? 'Digests required' : 'Digests no longer required'
      )
    },
    onError: (error) => {
      toast.error('Failed to change the image policy', {
        description: getErrorMessage(error, 'The policy was left as it was.'),
      })
      // Someone else may have changed it: show what is stored now.
      void queryClient.invalidateQueries({
        queryKey: getServerImagePolicyQueryKey({}),
      })
    },
  })

  return (
    <div className="space-y-6">
      <PageHeader title="Image policy" />
      {policy.isPending ? (
        <Skeleton className="h-28 w-full" />
      ) : policy.isError ? (
        <ReadFailure
          resource="the image policy"
          error={policy.error}
          onRetry={() => void policy.refetch()}
        />
      ) : (
        <>
          <SettingsGroup title="Digests">
            <SettingToggleRow
              id="require-image-digest"
              label="Require image digests"
              description={
                <>
                  Refuse a registry image without a digest, in every
                  environment:{' '}
                  <code className="[overflow-wrap:anywhere]">
                    registry.example.com/team/app@sha256:…
                  </code>{' '}
                  deploys, <code>app:latest</code> does not. Rollbacks and
                  Compose stacks included. Off, each environment decides.
                </>
              }
              checked={policy.data.require_digest}
              disabled={!isAdmin || save.isPending}
              onCheckedChange={(next) =>
                save.mutate({
                  body: {
                    require_digest: next,
                    expected_revision: policy.data.revision,
                  },
                })
              }
            />
          </SettingsGroup>
          {!isAdmin && (
            <Callout tone="info">
              Only an instance administrator can change this.
            </Callout>
          )}
        </>
      )}
    </div>
  )
}
