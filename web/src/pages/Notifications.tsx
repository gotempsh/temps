// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageHeader } from '@/components/layout/PageContainer'

import { NotificationRoutesManagement } from '@/components/monitoring/NotificationRoutesManagement'
import { ProvidersManagement } from '@/components/monitoring/ProvidersManagement'
import { SecurityNotificationsManagement } from '@/components/monitoring/SecurityNotificationsManagement'
import { Button } from '@/components/ui/button'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { Route, ShieldAlert, Webhook } from 'lucide-react'
import { useEffect } from 'react'
import { useNavigate, useSearchParams } from 'react-router'
import { returnNavigation, safeReturnTo } from '@/lib/safe-return-to'
import { ALERTS_URL } from '@/lib/server-navigation'

/** The tab a `?tab=` value opens; anything unknown opens Providers. */
export function channelsTab(
  tab: string | null
): 'providers' | 'routes' | 'security' {
  return tab === 'routes' || tab === 'security' ? tab : 'providers'
}

export function Notifications() {
  const { setBreadcrumbs } = useBreadcrumbs()
  const navigate = useNavigate()
  const [searchParams, setSearchParams] = useSearchParams()
  const activeTab = channelsTab(searchParams.get('tab'))
  // Set when a task (an alert rule form) sent the user here to fix delivery.
  const returnTo = safeReturnTo(searchParams.get('returnTo'))

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Alerts', href: ALERTS_URL },
      { label: 'Channels' },
    ])
  }, [setBreadcrumbs])

  usePageTitle('Alert channels')

  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        title="Channels"
        description="Providers and routes apply to all projects on this instance. Alert rules are set per project and deliver through these routes."
        actions={
          returnTo ? (
            <Button onClick={() => navigate(returnTo, returnNavigation())}>
              Return to your task
            </Button>
          ) : undefined
        }
      />
      <div className="w-full">
        <Tabs
          value={activeTab}
          onValueChange={(tab) =>
            setSearchParams({
              ...(tab === 'providers' ? {} : { tab }),
              ...(returnTo ? { returnTo } : {}),
            })
          }
        >
          <TabsList className="mb-6">
            <TabsTrigger value="providers" icon={Webhook}>
              Providers
            </TabsTrigger>
            <TabsTrigger value="routes" icon={Route}>
              Routes
            </TabsTrigger>
            <TabsTrigger value="security" icon={ShieldAlert}>
              Security events
            </TabsTrigger>
          </TabsList>
          <TabsContent value="providers">
            <ProvidersManagement returnTo={returnTo} />
          </TabsContent>
          <TabsContent value="routes">
            <NotificationRoutesManagement returnTo={returnTo} />
          </TabsContent>
          <TabsContent value="security">
            <SecurityNotificationsManagement returnTo={returnTo} />
          </TabsContent>
        </Tabs>
      </div>
    </div>
  )
}
