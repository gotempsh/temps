// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PluginImageForm } from '@/components/plugins/PluginImageForm'
import { DeployedServiceForm } from '@/components/plugins/ServicePlugins'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { SegmentedControl } from '@/components/ui/segmented-control'
import { useAuth } from '@/contexts/AuthContext'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import {
  useAddPluginFromImage,
  useAddServicePlugin,
  usePluginServicesCapability,
} from '@/hooks/usePlugins'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import {
  ADDED_PLUGIN_URL,
  PLUGINS_URL,
  addedPluginState,
  offeredImage,
} from '@/lib/add-plugin-navigation'
import { canManageExternalPlugins } from '@/lib/plugin-registry'
import { ReadFailure } from '@/components/ui/read-failure'
import { PageHeader, SettingsGroup, useUrlState } from '@temps-sdk/ds'
import { Info } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { Link, useLocation, useNavigate } from 'react-router'

const PLUGIN_SOURCES = [
  { value: 'image', label: 'From an image' },
  { value: 'service', label: 'From a service' },
] as const

/**
 * Add a plugin: from its image, which creates the service, deploys the image
 * and adds it in one go, or from a service that is already deployed. On a
 * server that cannot run plugins as services it says what is missing instead
 * of hiding the form.
 */
export function AddPluginPage() {
  usePageTitle('Add plugin')
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Plugins', href: PLUGINS_URL },
      { label: 'Add plugin' },
    ])
  }, [setBreadcrumbs])
  const { user } = useAuth()
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        title="Add plugin"
        description="A new plugin starts with no permissions."
      />
      {canManageExternalPlugins(user?.role) ? (
        <AddPluginForms />
      ) : (
        <Alert>
          <Info className="size-4" />
          <AlertTitle>Only an administrator can add a plugin</AlertTitle>
          <AlertDescription>
            <Button asChild variant="outline" size="sm" className="mt-2">
              <Link to={PLUGINS_URL}>All plugins</Link>
            </Button>
          </AlertDescription>
        </Alert>
      )}
    </div>
  )
}

function AddPluginForms() {
  const navigate = useNavigate()
  const location = useLocation()
  // Read once: choosing a source changes the address, not the image offered.
  const [image] = useState(() => offeredImage(location.state))
  const { get } = useUrlState<'from'>()
  const source = get('from') === 'service' ? 'service' : 'image'
  const capability = usePluginServicesCapability()
  const services = capability.data
  // Adding starts by creating a project, so only once the server said it can.
  const configured = services?.configured === true
  const add = useAddServicePlugin()
  const fromImage = useAddPluginFromImage()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()

  // Adding goes on after leaving this page. Its end must not bring back
  // someone who has moved on.
  const shown = useRef(false)
  useEffect(() => {
    shown.current = true
    return () => {
      shown.current = false
    }
  }, [])
  const added = (name: string) => {
    if (shown.current)
      navigate(ADDED_PLUGIN_URL, { state: addedPluginState(name) })
  }
  const cancel = () => navigate(PLUGINS_URL)

  return (
    <div className="space-y-8">
      {verificationDialog}
      {capability.isError && (
        <ReadFailure
          resource="plugin services"
          error={capability.error}
          onRetry={() => void capability.refetch()}
        />
      )}
      {services && !configured && (
        <Alert>
          <Info className="size-4" />
          <AlertTitle>This server cannot run plugins as services</AlertTitle>
          <AlertDescription className="break-words">
            {services?.reason ??
              'This Temps process deploys no services, so it has none to run a plugin as.'}
          </AlertDescription>
        </Alert>
      )}
      <SettingsGroup title="Source">
        <fieldset
          disabled={add.isPending || fromImage.isPending}
          className="min-w-0"
        >
          <SegmentedControl
            label="Where the plugin comes from"
            value={source}
            onValueChange={(value) =>
              // With the state, so a reload still has the image offered.
              navigate(
                { search: value === 'service' ? '?from=service' : '' },
                { replace: true, state: location.state }
              )
            }
            options={PLUGIN_SOURCES}
          />
        </fieldset>
      </SettingsGroup>
      {/* Both stay mounted, so switching keeps what was entered. */}
      <div hidden={source !== 'image'}>
        <PluginImageForm
          configured={configured}
          initial={image}
          flow={fromImage}
          onSensitiveError={handleSensitiveActionError}
          onAdded={added}
          onCancel={cancel}
        />
      </div>
      <div hidden={source !== 'service'}>
        <DeployedServiceForm
          active={source === 'service'}
          configured={configured}
          add={add}
          onSensitiveError={handleSensitiveActionError}
          onAdded={added}
          onCancel={cancel}
        />
      </div>
    </div>
  )
}
