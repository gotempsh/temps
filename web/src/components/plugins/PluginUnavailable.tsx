// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PluginUpdatePanel } from '@/components/plugins/PluginUpdates'
import { Button } from '@/components/ui/button'
import { EmptyState } from '@/components/ui/empty-state'
import { useAuth } from '@/contexts/AuthContext'
import { usePluginServices } from '@/hooks/usePlugins'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { pluginUnavailable, type PluginFrameProblem } from '@/lib/plugin-frame'
import { canManageExternalPlugins } from '@/lib/plugin-registry'
import { Puzzle, RefreshCw } from 'lucide-react'
import { useNavigate } from 'react-router'
import { toast } from 'sonner'

/**
 * Shown in place of a plugin's page when Temps answered for the plugin: it
 * is disabled, waits for an update to be approved or cannot be reached.
 *
 * An administrator reviews and approves a waiting update right here, without
 * leaving the page the plugin belongs on. Anyone else is told who can fix it.
 */
export function PluginUnavailable({
  name,
  problem,
  onRetry,
}: {
  name: string
  problem: PluginFrameProblem
  /** Load the plugin's page again. */
  onRetry: () => void
}) {
  const navigate = useNavigate()
  const { user } = useAuth()
  const canManage = canManageExternalPlugins(user?.role)
  // By name: the list comes a page at a time.
  const services = usePluginServices(canManage, name)
  const service = services.data?.plugins.find((plugin) => plugin.name === name)
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const notice = pluginUnavailable(problem, service, canManage)

  const retry = (
    <Button variant="outline" onClick={onRetry}>
      <RefreshCw className="mr-2 size-4" />
      Retry
    </Button>
  )

  return (
    <div className="flex flex-1 items-center justify-center p-4">
      {notice.action === 'review' ? (
        <PluginUpdatePanel
          plugin={service}
          onSensitiveError={handleSensitiveActionError}
          onApproved={(_name, asksForMore) => {
            // What an update newly asks for is off until it is chosen.
            if (asksForMore) {
              toast.info(
                'The update asks for more access. Allow it in Settings > Plugins.'
              )
            }
            onRetry()
          }}
          secondary={retry}
        />
      ) : (
        <EmptyState
          icon={Puzzle}
          size="compact"
          title={notice.title}
          description={notice.detail}
          action={
            <div className="flex flex-col gap-2 sm:flex-row">
              {notice.action === 'manage' && (
                <Button onClick={() => navigate('/settings/plugins')}>
                  Manage plugins
                </Button>
              )}
              {retry}
            </div>
          }
        />
      )}
      {canManage && verificationDialog}
    </div>
  )
}
