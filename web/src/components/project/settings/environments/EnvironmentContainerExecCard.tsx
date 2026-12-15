// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  updateEnvironmentSettings,
  type EnvironmentResponse,
} from '@/api/client'
import { SettingsSection } from '@/components/ui/settings-section'
import { Switch } from '@/components/ui/switch'
import { getErrorMessage } from '@/utils/errorHandling'
import { useMutation } from '@tanstack/react-query'
import { SquareTerminal } from 'lucide-react'
import { toast } from 'sonner'

/**
 * Whether commands and terminal sessions may run inside this environment's
 * containers. Off by default; turning it on takes the `containers:exec`
 * permission, and the server refuses it (with that reason, shown here) to
 * anyone without it.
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
      toast.success(
        now ? 'Container exec allowed' : 'Container exec turned off'
      )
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
          {enabled
            ? 'Allowed: anyone with containers:exec on this project can open a shell in its containers'
            : 'Off: exec and terminal requests are refused'}
        </label>
        <Switch
          id="container-exec-switch"
          aria-label="Allow container exec"
          checked={enabled}
          disabled={save.isPending}
          onCheckedChange={(next) => save.mutate(next)}
        />
      </div>
    </SettingsSection>
  )
}
