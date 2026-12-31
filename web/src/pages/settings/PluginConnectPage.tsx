// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  ConnectAgentPanel,
  type PluginToolCounts,
} from '@/components/agent-handoff/ConnectAgentPanel'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePluginsContext } from '@/contexts/PluginsContext-shared'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { usePageTitle } from '@/hooks/usePageTitle'
import { pluginAiToolsOptions } from '@/hooks/usePluginAiTools'
import { pluginServesMcpOptions } from '@/hooks/usePluginServesMcp'
import { PLUGINS_URL, RUNNING_PLUGINS_URL } from '@/lib/add-plugin-navigation'
import { connectsDirectly } from '@/lib/agent-mcp-connect'
import {
  pluginAiToolSetting,
  projectSettingUrl,
} from '@/lib/project-settings-index'
import { PageHeader } from '@temps-sdk/ds'
import { useQuery } from '@tanstack/react-query'
import { Puzzle } from 'lucide-react'
import { useEffect } from 'react'
import { Link, useParams } from 'react-router'

/**
 * A browser that reports no connection holds a read back until it reports
 * one, and the page would wait with it. The instance is often on the same
 * machine or network and answers regardless, so the reads are sent: one
 * that cannot arrive fails, and is said with a retry like any other.
 */
const READ_WHATEVER_THE_BROWSER_SAYS = 'always'

/**
 * Give a coding agent one plugin's tools: what the agent may do, what is
 * missing on this instance for that, and the prompt that connects it.
 */
export function PluginConnectPage() {
  const { name = '' } = useParams()
  const { getPlugin, isLoading } = usePluginsContext()
  const plugin = getPlugin(name)
  const displayName = plugin?.display_name ?? name
  const title = `Connect an agent to ${displayName}`
  usePageTitle(title)
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Plugins', href: RUNNING_PLUGINS_URL },
      { label: displayName, href: `/plugins/${encodeURIComponent(name)}` },
      { label: 'Connect agent' },
    ])
    // The plugin's own page sets none: left here, this trail would name it.
    return () => setBreadcrumbs([])
  }, [setBreadcrumbs, name, displayName])
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader title={title} />
      {isLoading ? (
        <div role="status" aria-label="Loading plugin">
          <Skeleton className="h-64 w-full" />
        </div>
      ) : plugin ? (
        // Keyed by plugin: a choice made for one is not carried to another.
        <PluginConnect key={name} name={name} />
      ) : (
        <Alert>
          <Puzzle className="size-4" />
          <AlertTitle>Plugin isn&apos;t loaded</AlertTitle>
          <AlertDescription>
            <p>No plugin named {name} is added, or its service is not up.</p>
            <Button asChild variant="outline" size="sm" className="mt-2">
              <Link to={PLUGINS_URL}>Manage plugins</Link>
            </Button>
          </AlertDescription>
        </Alert>
      )}
    </div>
  )
}

function PluginConnect({ name }: { name: string }) {
  const isAdmin = useIsInstanceAdmin()
  // Administrators only: nobody else is told what the plugin's tools are,
  // and for them the prompt itself says what an administrator has to allow.
  const tools = useQuery({
    ...pluginAiToolsOptions(name),
    enabled: isAdmin,
    // Read for this visit even when the plugin's header read it a moment
    // ago: the page waits for a read of its own before it offers a choice.
    refetchOnMount: 'always',
    // While the page is open, only a retry the reader presses reads again.
    refetchOnReconnect: false,
    networkMode: READ_WHATEVER_THE_BROWSER_SAYS,
  })
  // Only a plugin that serves MCP itself gives an agent its tools directly.
  const named = connectsDirectly(name)
  const serves = useQuery({
    ...pluginServesMcpOptions(name),
    enabled: named,
    networkMode: READ_WHATEVER_THE_BROWSER_SAYS,
  })
  // The choice starts from what the plugin has, so it is not offered before
  // both answered for this visit: the header of the plugin's page shares the
  // tools read, and what it left, a failure or an older list, is not that.
  if (
    (isAdmin && !tools.isFetchedAfterMount) ||
    (named && !serves.isFetchedAfterMount)
  )
    return (
      <div role="status" aria-label="Loading the plugin's tools">
        <Skeleton className="h-64 w-full" />
      </div>
    )
  // An administrator's answer, kept from before the reader signed in, is
  // not the reader's to see. Nor is a list kept from before a read that
  // failed: it may be another build's, so the tools are not known, and the
  // failure is said whatever is chosen, since the start depends on them.
  const unread = isAdmin && tools.isError
  const known = isAdmin && !tools.isError ? tools.data : undefined
  const off = known !== undefined && !known.enabled
  // Past the wait above, a read with nothing to show is one the reader
  // asked for again. Its failure is no longer the latest word, and the
  // answer is not in yet: that is said where the failure was.
  const askingAgain = named && serves.isPending
  const readingAgain = isAdmin && tools.isPending
  return (
    <>
      {serves.isError && (
        <ReadFailure
          resource="This plugin's own tools"
          error={serves.error}
          onRetry={() => void serves.refetch()}
          retrying={serves.isFetching}
        />
      )}
      {askingAgain && <Again label="Asking the plugin again" />}
      {unread && (
        <ReadFailure
          resource="This plugin's AI access"
          error={tools.error}
          onRetry={() => void tools.refetch()}
          retrying={tools.isFetching}
        />
      )}
      {readingAgain && <Again label="Reading the plugin's AI access again" />}
      <ConnectAgentPanel
        plugin={name}
        servesMcp={serves.data === true}
        whole
        tools={toolCounts(known?.tools)}
        aiAccessOff={
          off ? (
            <>
              <p>
                Agents see its tools marked disabled, and cannot run them until
                it is allowed.
              </p>
              <Button asChild variant="outline" size="sm" className="mt-2">
                <Link to={projectSettingUrl(pluginAiToolSetting(name))}>
                  AI access
                </Link>
              </Button>
            </>
          ) : undefined
        }
      />
    </>
  )
}

/** In place of a failure while what failed is asked again. */
function Again({ label }: { label: string }) {
  return (
    <div role="status" aria-label={label}>
      <Skeleton className="h-24 w-full" />
    </div>
  )
}

/**
 * The tools by what they do. Undefined when none are declared: the plugin
 * may still serve tools of its own, which are not listed here.
 */
function toolCounts(
  tools: readonly { access: string }[] | undefined
): PluginToolCounts | undefined {
  if (!tools || tools.length === 0) return undefined
  const read = tools.filter((tool) => tool.access === 'read').length
  return { read, write: tools.length - read }
}
