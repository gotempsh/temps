// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import { SegmentedControl } from '@/components/ui/segmented-control'
import { Skeleton } from '@/components/ui/skeleton'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useSettings, useUpdateSettings } from '@/hooks/useSettings'
import {
  buildMcpConnectPrompt,
  connectsDirectly,
  type McpAccess,
  type McpRoute,
} from '@/lib/agent-mcp-connect'
import { canCreateApiKeys, canGrantProjectWrites } from '@/lib/instance-admin'
import { TEMPS_CLI_VERSION } from '@/lib/ai-onboarding'
import { Info, Loader2 } from 'lucide-react'
import { useContext, useId, useState, type ReactNode } from 'react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { resolveHandoffOrigin } from './handoff-origin'

const ACCESS = [
  { value: 'read', label: 'Read only' },
  { value: 'write', label: 'Read and write' },
] as const

const ROUTES = [
  { value: 'temps', label: 'Through Temps' },
  { value: 'plugin', label: 'Plugin endpoint' },
] as const

/** What the choices above lead to, in one line. */
function routeLine(route: McpRoute, access: McpAccess): string {
  if (route === 'plugin')
    return access === 'write'
      ? "The plugin's tools appear by name and change things at once. Only plugins that serve MCP themselves have this, and Codex cannot use it."
      : "The plugin's tools appear by name. Only plugins that serve MCP themselves have this, and Codex cannot use it."
  return access === 'write'
    ? 'Every change is proposed first and runs after you confirm it.'
    : 'The agent can look, and change nothing.'
}

/**
 * A prompt that connects the agent it is pasted into: to Temps's MCP server,
 * or to one plugin's tools. Needs no configuration of its own; what is
 * missing on the instance is said here, with the action that fixes it.
 */
export function ConnectAgentPanel({
  plugin,
  aiAccessOff,
  aiAccessUnread,
}: {
  plugin?: string
  /** Shown when the plugin's tools are not allowed yet: how to allow them. */
  aiAccessOff?: ReactNode
  /** Shown when that could not be read: not known is not allowed. */
  aiAccessUnread?: ReactNode
}) {
  const promptId = useId()
  const isAdmin = useIsInstanceAdmin()
  const role = useContext(AuthContext)?.user?.role
  const canCreate = canCreateApiKeys(role)
  const settings = useSettings()
  const updateSettings = useUpdateSettings()
  const [access, setAccess] = useState<McpAccess>('read')
  const [chosenRoute, setRoute] = useState<McpRoute>('temps')
  const direct = plugin !== undefined && connectsDirectly(plugin)
  const route = direct ? chosenRoute : 'temps'
  const allowed =
    canCreate && (access === 'read' || canGrantProjectWrites(role))

  const resolved = resolveHandoffOrigin({
    externalUrl: settings.data?.external_url,
    settled: !isAdmin || settings.isSuccess || settings.isError,
    browserOrigin: window.location.origin,
  })
  const prompt = resolved
    ? buildMcpConnectPrompt({
        origin: resolved.origin,
        cliVersion: TEMPS_CLI_VERSION,
        access,
        plugin: plugin ? { name: plugin, route } : undefined,
      })
    : null
  // Only administrators can read it; for anyone else the prompt itself
  // checks and says who turns it on.
  const mcpOff =
    route === 'temps' &&
    settings.data !== undefined &&
    !settings.data.mcp_server?.enabled

  return (
    <div className="min-w-0 space-y-4">
      <div className="space-y-2">
        <div className="flex flex-wrap gap-2">
          {direct && (
            <SegmentedControl
              label="Connection"
              value={route}
              onValueChange={setRoute}
              options={ROUTES}
            />
          )}
          <SegmentedControl
            label="Access"
            value={access}
            onValueChange={setAccess}
            options={ACCESS}
          />
        </div>
        <p className="text-sm text-muted-foreground">
          {routeLine(route, access)}
          {plugin !== undefined &&
            !direct &&
            ` A plugin named ${plugin} has no connection of its own: apps use that name for Temps.`}
        </p>
      </div>

      {canCreate && !allowed && (
        <Alert>
          <Info className="size-4" />
          <AlertTitle>Your role cannot change projects</AlertTitle>
          <AlertDescription>
            A key you create cannot either. Choose Read only, or ask an
            administrator for the User role.
          </AlertDescription>
        </Alert>
      )}
      {!canCreate && (
        <Alert>
          <Info className="size-4" />
          <AlertTitle>Your role cannot create API keys</AlertTitle>
          <AlertDescription>
            Connecting an agent creates one for it, read only or not. Ask an
            administrator for the User role.
          </AlertDescription>
        </Alert>
      )}
      {mcpOff && (
        <Alert>
          <Info className="size-4" />
          <AlertTitle>The MCP server is off</AlertTitle>
          <AlertDescription>
            <p>Agents cannot connect to this instance until it is on.</p>
            <Button
              variant="outline"
              size="sm"
              className="mt-2"
              disabled={updateSettings.isPending}
              onClick={() =>
                updateSettings.mutate(
                  { mcp_server: { enabled: true } },
                  { onSuccess: () => toast.success('MCP server enabled') }
                )
              }
            >
              {updateSettings.isPending && (
                <Loader2 className="mr-2 size-4 animate-spin" />
              )}
              Turn on
            </Button>
          </AlertDescription>
        </Alert>
      )}
      {route === 'temps' && aiAccessUnread}
      {route === 'temps' && aiAccessOff && (
        <Alert>
          <Info className="size-4" />
          <AlertTitle>AI access is off for this plugin</AlertTitle>
          <AlertDescription>{aiAccessOff}</AlertDescription>
        </Alert>
      )}

      <div className="space-y-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <p id={promptId} className="text-sm font-medium">
            Paste this prompt into your agent
          </p>
          <CopyButton
            value={prompt ?? ''}
            disabled={!prompt || !allowed}
            label="Copy prompt"
            className="h-9 rounded-md bg-primary px-4 text-primary-foreground hover:bg-primary/90 hover:text-primary-foreground"
          >
            Copy prompt
          </CopyButton>
        </div>
        {prompt ? (
          <pre
            role="region"
            aria-labelledby={promptId}
            tabIndex={0}
            data-testid="connect-agent-prompt"
            className="max-h-48 overflow-y-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-3 font-mono text-xs [overflow-wrap:anywhere] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            {prompt}
          </pre>
        ) : (
          <Skeleton className="h-48 w-full" />
        )}
      </div>

      <p className="text-xs text-muted-foreground">
        You sign the Temps CLI in yourself, with a command the agent gives you
        for your own terminal. That login has your whole role for 90 days;
        revoke it, or the key it creates, under{' '}
        <Link to="/settings/keys" className="underline">
          API keys
        </Link>
        .
      </p>
    </div>
  )
}
