// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  updateEnvironmentSettings,
  type EnvironmentResponse,
} from '@/api/client'
import { getContainerExecAvailabilityOptions } from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { SettingsSection } from '@/components/ui/settings-section'
import { Switch } from '@/components/ui/switch'
import { containerExecLabel } from '@/lib/container-exec'
import { getErrorMessage } from '@/utils/errorHandling'
import { useMutation, useQuery } from '@tanstack/react-query'
import { ShieldAlert, SquareTerminal } from 'lucide-react'
import { toast } from 'sonner'

/** Said when the server gives no reason of its own. */
const REFUSED_BY_HOST_POLICY =
  'The host policy file on this server denies container exec.'

/**
 * Whether commands and terminal sessions may run inside this environment's
 * containers. Off by default; turning it on takes the `containers:exec`
 * permission, and the server refuses it (with that reason, shown here) to
 * anyone without it.
 *
 * A server whose host policy file denies container exec refuses every
 * session whatever this says (ADR-135). The setting is kept, so the card
 * says that it has no effect and why, and still lets it be changed: turning
 * it off must always be possible.
 */
export function EnvironmentContainerExecCard({
  projectId,
  environment,
  onUpdate,
}: {
  projectId: number
  environment: EnvironmentResponse
  /** Receives the environment the server saved, so the caller can store it. */
  onUpdate: (updated: EnvironmentResponse) => void
}) {
  const enabled = environment.deployment_config?.containerExecEnabled ?? false
  // A read that fails claims nothing: the setting is shown as saved.
  const availability = useQuery(
    getContainerExecAvailabilityOptions({
      path: { project_id: projectId, environment_id: environment.id },
    })
  )
  const refused = availability.data?.denied_by_host_policy === true
  const reason = availability.data?.reason ?? REFUSED_BY_HOST_POLICY

  const save = useMutation({
    mutationFn: async (next: boolean) =>
      (
        await updateEnvironmentSettings({
          path: { project_id: projectId, env_id: environment.id },
          body: { container_exec_enabled: next },
          throwOnError: true,
        })
      ).data,
    onSuccess: (updated) => {
      const now = updated.deployment_config?.containerExecEnabled ?? false
      if (now && refused) {
        toast.warning('Saved as allowed, but this server refuses it', {
          description: reason,
        })
      } else {
        toast.success(
          now ? 'Container exec allowed' : 'Container exec turned off'
        )
      }
      onUpdate(updated)
    },
    onError: (error) => {
      toast.error('Failed to change container exec', {
        description: getErrorMessage(error, 'The setting was left as it was.'),
      })
    },
  })

  return (
    <SettingsSection
      id="setting-environment-container-exec"
      title="Container exec"
      icon={SquareTerminal}
      description="Run commands and open terminal sessions in this environment's containers. Requires the containers:exec permission."
    >
      <div className="flex items-start justify-between gap-3">
        <label
          htmlFor="container-exec-switch"
          className="text-sm [overflow-wrap:anywhere]"
        >
          {containerExecLabel(enabled, refused)}
        </label>
        <Switch
          id="container-exec-switch"
          aria-label="Allow container exec"
          checked={enabled}
          disabled={save.isPending}
          onCheckedChange={(next) => save.mutate(next)}
        />
      </div>
      {refused && (
        <Alert variant="warning" className="mt-3">
          <ShieldAlert className="h-4 w-4" />
          <AlertTitle>
            This server&apos;s host policy refuses container exec
          </AlertTitle>
          <AlertDescription className="[overflow-wrap:anywhere]">
            {reason} The setting above is kept and applies again once the denial
            is lifted.
          </AlertDescription>
        </Alert>
      )}
    </SettingsSection>
  )
}
