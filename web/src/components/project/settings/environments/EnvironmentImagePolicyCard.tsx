// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Fingerprint } from 'lucide-react'
import { toast } from 'sonner'
import {
  getEnvironmentImagePolicyOptions,
  getEnvironmentImagePolicyQueryKey,
  updateEnvironmentImagePolicyMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { ReadFailure } from '@/components/ui/read-failure'
import { SettingsSection } from '@/components/ui/settings-section'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { getErrorMessage } from '@/utils/errorHandling'

/**
 * Whether this environment refuses registry images without a digest. It can
 * add the rule to the server's, never lift it.
 */
export function EnvironmentImagePolicyCard({
  projectId,
  environmentId,
}: {
  projectId: number
  environmentId: number
}) {
  const queryClient = useQueryClient()
  const path = { project_id: projectId, environment_id: environmentId }
  const policy = useQuery({
    ...getEnvironmentImagePolicyOptions({ path }),
    meta: { errorTitle: 'Could not load the image policy' },
  })
  const save = useMutation({
    ...updateEnvironmentImagePolicyMutation(),
    onSuccess: (saved) => {
      queryClient.setQueryData(
        getEnvironmentImagePolicyQueryKey({ path }),
        saved
      )
      toast.success(
        saved.require_digest ? 'Digests required' : 'Digests no longer required'
      )
    },
    onError: (error) => {
      toast.error('Failed to change the image policy', {
        description: getErrorMessage(error, 'The policy was left as it was.'),
      })
      void queryClient.invalidateQueries({
        queryKey: getEnvironmentImagePolicyQueryKey({ path }),
      })
    },
  })

  return (
    <SettingsSection
      id="setting-environment-image-policy"
      title="Image policy"
      icon={Fingerprint}
      description="Refuse registry images that are not pinned by digest, such as app:latest."
    >
      {policy.isPending ? (
        <Skeleton className="h-6 w-full" />
      ) : policy.isError ? (
        <ReadFailure
          resource="the image policy"
          error={policy.error}
          onRetry={() => void policy.refetch()}
        />
      ) : (
        <div className="flex items-start justify-between gap-3">
          <label
            htmlFor="environment-require-digest"
            className="text-sm [overflow-wrap:anywhere]"
          >
            {policy.data.server_require_digest
              ? 'Required by this server for every environment'
              : policy.data.require_digest
                ? 'Required: an image deploys only as name@sha256:…'
                : 'Off: a tag may be deployed, and its digest is recorded'}
          </label>
          <Switch
            id="environment-require-digest"
            aria-label="Require image digests"
            checked={policy.data.effective_require_digest}
            disabled={policy.data.server_require_digest || save.isPending}
            onCheckedChange={(next) =>
              save.mutate({
                path,
                body: {
                  require_digest: next,
                  expected_revision: policy.data.revision,
                },
              })
            }
          />
        </div>
      )}
    </SettingsSection>
  )
}
