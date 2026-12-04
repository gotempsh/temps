// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PluginAdminOnly } from '@/components/plugins/PluginAdminOnly'
import { PluginUpdatePanel } from '@/components/plugins/PluginUpdates'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { useAuth } from '@/contexts/AuthContext'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { usePluginServices } from '@/hooks/usePlugins'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import {
  pluginPermissionsUrl,
  RUNNING_PLUGINS_URL,
} from '@/lib/add-plugin-navigation'
import { canManageExternalPlugins } from '@/lib/plugin-registry'
import { PageHeader } from '@temps-sdk/ds'
import { useEffect } from 'react'
import { Link, useNavigate, useParams } from 'react-router'

/**
 * Review the update a plugin waits for and approve it. Nothing is approved
 * without this review: leaving the page leaves the plugin on its approved
 * build, disconnected until that build runs again.
 */
export function PluginUpdatePage() {
  const { name = '' } = useParams()
  usePageTitle(`Update for ${name}`)
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Plugins', href: RUNNING_PLUGINS_URL },
      { label: name },
      { label: 'Update' },
    ])
  }, [setBreadcrumbs, name])
  const { user } = useAuth()
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader title={`Update for ${name}`} />
      {canManageExternalPlugins(user?.role) ? (
        // Keyed by plugin: an approval still running for one plugin does
        // not move a reader who opened another plugin's update meanwhile.
        <PluginUpdateReviewed key={name} name={name} />
      ) : (
        <PluginAdminOnly title="Only an administrator can approve a plugin's update" />
      )}
    </div>
  )
}

function PluginUpdateReviewed({ name }: { name: string }) {
  const navigate = useNavigate()
  // By name: the list comes a page at a time.
  const services = usePluginServices(true, name)
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  if (services.isError)
    return (
      <ReadFailure
        resource="the update of this plugin"
        error={services.error}
        onRetry={() => void services.refetch()}
      />
    )
  if (services.isPending)
    return (
      <div role="status" aria-label="Loading plugin update">
        <Skeleton className="h-64 w-full" />
      </div>
    )
  return (
    <>
      {verificationDialog}
      <PluginUpdatePanel
        plugin={services.data.plugins.find((plugin) => plugin.name === name)}
        onSensitiveError={handleSensitiveActionError}
        // What an update newly asks for is off until it is chosen.
        onApproved={(approved, asksForMore) =>
          navigate(
            asksForMore ? pluginPermissionsUrl(approved) : RUNNING_PLUGINS_URL
          )
        }
        secondary={
          <Button asChild variant="outline">
            <Link to={RUNNING_PLUGINS_URL}>Not now</Link>
          </Button>
        }
      />
    </>
  )
}
