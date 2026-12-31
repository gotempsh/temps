// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { ChoiceList, type Choice } from '@/components/ui/choice-list'
import { CopyButton } from '@/components/ui/copy-button'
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
import { cn } from '@/lib/utils'
import { Eye, Info, KeyRound, Loader2, ShieldCheck, Zap } from 'lucide-react'
import { useContext, useId, useState, type ReactNode } from 'react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { resolveHandoffOrigin } from './handoff-origin'

/**
 * What the agent may do, which is the one thing asked. How it connects
 * follows from the answer: the endpoint a plugin serves itself, where
 * nothing asks first, or Temps, which leaves out what an answer excludes.
 */
export type ConnectWay = 'direct' | 'approve' | 'look' | 'own'
type Way = ConnectWay

const WAYS: Record<Way, { route: McpRoute; access: McpAccess }> = {
  direct: { route: 'plugin', access: 'write' },
  approve: { route: 'temps', access: 'write' },
  look: { route: 'temps', access: 'read' },
  // The plugin's tools with a key that cannot change projects: the way to
  // them for a role that cannot give more, and for tools Temps does not list.
  own: { route: 'plugin', access: 'read' },
}

/** How many of a plugin's tools only read, and how many change something. */
export interface PluginToolCounts {
  read: number
  write: number
}

/** What looking only leaves of a plugin's tools, when that is known. */
function lookLine(tools: PluginToolCounts | undefined): string {
  const through = 'Works through Temps and changes nothing'
  if (!tools) return `${through}.`
  if (tools.read === 0)
    return `${through}. This plugin has no tool that only reads.`
  if (tools.write === 0)
    return `${through}. Every tool of this plugin only reads.`
  return `${through}: ${tools.read} of its ${tools.read + tools.write} tools.`
}

function choices(
  plugin: string | undefined,
  direct: boolean,
  tools: PluginToolCounts | undefined
): Choice<Way>[] {
  const approve: Choice<Way> = {
    value: 'approve',
    label: 'Ask before each change',
    description: plugin
      ? 'Works through Temps: it proposes a change, which runs after you confirm it.'
      : 'It proposes a change, which runs after you confirm it.',
    icon: ShieldCheck,
  }
  const look: Choice<Way> = {
    value: 'look',
    label: 'Look only',
    description: plugin ? lookLine(tools) : 'It reads, and changes nothing.',
    icon: Eye,
  }
  if (!direct) return [approve, look]
  return [
    {
      value: 'direct',
      label: 'Act on its own',
      description:
        "Gets this plugin's tools by name and runs them at once, changes included. Not in Codex.",
      icon: Zap,
    },
    approve,
    look,
    {
      value: 'own',
      label: 'Read with its tools',
      description:
        "Gets this plugin's tools by name, with a key that cannot change projects. What that key may do is the plugin's to decide. Not in Codex.",
      icon: KeyRound,
    },
  ]
}

/**
 * The choice a reader starts on. Temps as a whole starts on looking. A
 * plugin that serves its own tools starts on them, which is what its page
 * was opened for, unless the role cannot change anything or the plugin is
 * known to have nothing that does.
 */
function startingWay(
  direct: boolean,
  role: string | null | undefined,
  tools: PluginToolCounts | undefined
): Way {
  if (!direct || !canGrantProjectWrites(role) || tools?.write === 0)
    return 'look'
  return 'direct'
}

/**
 * A prompt that connects the agent it is pasted into: to Temps's MCP server,
 * or to one plugin's tools. Needs no configuration of its own; what is
 * missing on the instance is said here, with the action that fixes it.
 */
export function ConnectAgentPanel({
  plugin,
  servesMcp = false,
  tools,
  whole = false,
  aiAccessOff,
  chosen: kept,
  onChoose,
}: {
  plugin?: string
  /**
   * Whether the plugin answered that it serves MCP itself. An agent acts on
   * its own only there, so that choice is offered for no other plugin.
   */
  servesMcp?: boolean
  /** The plugin's tools by what they do, when the reader may know. */
  tools?: PluginToolCounts
  /** The prompt at its whole length, for a page of its own. */
  whole?: boolean
  /** Shown when the plugin's tools are not allowed yet: how to allow them. */
  aiAccessOff?: ReactNode
  /**
   * What the reader chose, for a page that keeps it itself so that it
   * outlasts this panel, with `onChoose`. Left out, the panel keeps it.
   */
  chosen?: ConnectWay | null
  onChoose?: (way: ConnectWay) => void
}) {
  const promptId = useId()
  const isAdmin = useIsInstanceAdmin()
  const role = useContext(AuthContext)?.user?.role
  const canCreate = canCreateApiKeys(role)
  const settings = useSettings()
  const updateSettings = useUpdateSettings()
  const named = plugin !== undefined && connectsDirectly(plugin)
  const direct = named && servesMcp
  // What the reader chose stays, whatever is read or asked again later.
  // Until they choose, the start follows what is known, so the choice shown
  // and what is said about the plugin never disagree.
  const [own, setOwn] = useState<Way | null>(null)
  const chosen = onChoose ? (kept ?? null) : own
  const setChosen = onChoose ?? setOwn
  const offered = choices(plugin, direct, tools)
  const way =
    chosen !== null && offered.some((choice) => choice.value === chosen)
      ? chosen
      : startingWay(direct, role, tools)
  const { route, access } = WAYS[way]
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
        <p className="text-sm font-medium">What the agent may do</p>
        {/* Pressing the row that is selected already is choosing it too, and
            the list tells of a change only: without this, what is read later
            could move a reader off the row they pressed. */}
        <div onClickCapture={() => setChosen(way)}>
          <ChoiceList
            label="What the agent may do"
            value={way}
            onValueChange={setChosen}
            choices={offered}
          />
        </div>
        {plugin !== undefined && !named && (
          <p className="text-sm text-muted-foreground">
            A plugin named {plugin} has no connection of its own: apps use that
            name for Temps.
          </p>
        )}
      </div>

      {canCreate && !allowed && (
        <Alert>
          <Info className="size-4" />
          <AlertTitle>Your role cannot change projects</AlertTitle>
          <AlertDescription>
            A key you create cannot either. Choose one that only reads, or ask
            an administrator for the User role.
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
            // Reached with the keyboard only where it scrolls.
            tabIndex={whole ? undefined : 0}
            data-testid="connect-agent-prompt"
            className={cn(
              'whitespace-pre-wrap rounded-md border bg-muted/40 p-3 font-mono text-xs [overflow-wrap:anywhere] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
              !whole && 'max-h-48 overflow-y-auto'
            )}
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
